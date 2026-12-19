//! Linux VA-API H.264 硬件编解码钩子（经 `ffmpeg` 子进程管道）。
//!
//! 零 `unsafe`、无外部 crate、无 libva/FFmpeg C 库静态或动态链接依赖，
//! 在 `gnu` 与 `musl` 目标上均可编译；仅当 `/dev/dri/renderD128..=135` 存在且
//! `ffmpeg -encoders` 包含 `h264_vaapi` 时声明可用。
//!
//! - 编码：向 `ffmpeg` 写入 `bgr0` 原始帧，后台线程将 stdout Annex B 字节流按访问单元（AU）
//!   切分并写入有界 FIFO 队列（保持 H.264 帧间参考顺序，上限抑制延迟累积）。
//! - 解码：向 `ffmpeg` 写入 Annex B 字节流，通过 `-f image2pipe -vcodec ppm -pix_fmt rgb24`
//!   自定界输出每帧 `P6\n<w> <h>\n255\n` + RGB24，支持动态分辨率切换并转为紧凑 BGRA。

use std::collections::VecDeque;
use std::io::{BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};

use rf_platform_api::{EncodedVideo, PlatformError, ScreenFrame, VideoDecoder, VideoEncoder};

use crate::audio::find_cmd;

/// 编码输出有界队列上限（帧数）。
const MAX_ENCODED_QUEUE: usize = 8;
/// 单个 Annex B 访问单元或未定界缓冲上限（16 MiB）。
const MAX_ANNEX_B_BUF: usize = 16 * 1024 * 1024;
/// PPM 头最大长度（字节）。
const MAX_PPM_HEADER: usize = 256;
/// 解码单帧最大边长（像素）。
const MAX_DECODE_DIM: u32 = 16_384;
/// 读取 `ffmpeg` stdout 的单次块大小。
const READ_CHUNK: usize = 64 * 1024;
/// 最低目标码率（bit/s）。
const MIN_BITRATE: u32 = 100_000;

/// 返回首个存在的 DRM 渲染节点（`/dev/dri/renderD128` .. `/dev/dri/renderD135`），结果缓存。
pub(crate) fn render_device() -> Option<String> {
    static DEVICE: OnceLock<Option<String>> = OnceLock::new();
    DEVICE
        .get_or_init(|| {
            for idx in 128..=135 {
                let path = format!("/dev/dri/renderD{idx}");
                // 渲染节点为字符设备，需检查 metadata 存在性而非 is_file()。
                if std::fs::metadata(&path).is_ok() {
                    return Some(path);
                }
            }
            None
        })
        .clone()
}

/// 当前环境是否具备 VA-API H.264 硬件编解码能力（结果缓存）。
pub(crate) fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        if render_device().is_none() {
            return false;
        }
        let Some(ffmpeg) = find_cmd("ffmpeg") else {
            return false;
        };
        let Ok(out) = Command::new(ffmpeg)
            .args(["-hide_banner", "-encoders"])
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("h264_vaapi")
    })
}

/// 在 `data[from..]` 中查找下一个 Annex B 起始码（`00 00 01` 或 `00 00 00 01`），
/// 返回 `(起始码起始偏移, 起始码长度)`。
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let len = data.len();
    if from + 3 > len {
        return None;
    }
    let mut i = from;
    while i + 3 <= len {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                return Some((i, 3));
            }
            if i + 3 < len && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, 4));
            }
        }
        i += 1;
    }
    None
}

fn is_vcl_nal(nal_type: u8) -> bool {
    matches!(nal_type, 1..=5)
}

/// 判断一个 Annex B 访问单元是否包含关键帧 NAL（IDR = 5 或 SPS = 7）。
fn annex_b_is_keyframe(data: &[u8]) -> bool {
    let mut pos = 0;
    while let Some((start, sc_len)) = find_start_code(data, pos) {
        let hdr_idx = start + sc_len;
        if hdr_idx < data.len() {
            let nal_type = data[hdr_idx] & 0x1F;
            if nal_type == 5 || nal_type == 7 {
                return true;
            }
        }
        pos = hdr_idx;
    }
    false
}

/// 流式 Annex B 访问单元切分器。
struct AnnexBSplitter {
    raw: Vec<u8>,
    current_au: Vec<u8>,
    has_vcl: bool,
}

impl AnnexBSplitter {
    fn new() -> Self {
        Self {
            raw: Vec::new(),
            current_au: Vec::new(),
            has_vcl: false,
        }
    }

    fn push(&mut self, chunk: &[u8], out: &mut Vec<EncodedVideo>) {
        if chunk.is_empty() {
            return;
        }
        if self.raw.len().saturating_add(chunk.len()) > MAX_ANNEX_B_BUF {
            self.raw.clear();
            self.current_au.clear();
            self.has_vcl = false;
            return;
        }
        self.raw.extend_from_slice(chunk);

        let Some((first_start, first_sc)) = find_start_code(&self.raw, 0) else {
            // 丢弃首个起始码之前的垃圾前缀，仅保留末尾最多 3 字节以防截断起始码。
            if self.raw.len() > 3 {
                let drop_len = self.raw.len() - 3;
                self.raw.drain(..drop_len);
            }
            return;
        };
        if first_start > 0 {
            self.raw.drain(..first_start);
        }

        let mut sc_len = first_sc;
        let mut nal_start = 0usize;
        while let Some((next_start, next_sc)) = find_start_code(&self.raw, nal_start + sc_len) {
            self.accept_nal(nal_start, sc_len, next_start, out);
            nal_start = next_start;
            sc_len = next_sc;
        }
        if nal_start > 0 {
            self.raw.drain(..nal_start);
        }
    }

    fn finish(&mut self, out: &mut Vec<EncodedVideo>) {
        if let Some((start, sc_len)) = find_start_code(&self.raw, 0) {
            let end = self.raw.len();
            self.accept_nal(start, sc_len, end, out);
        }
        self.raw.clear();
        self.flush_au(out);
    }

    fn accept_nal(&mut self, start: usize, sc_len: usize, end: usize, out: &mut Vec<EncodedVideo>) {
        let hdr_idx = start + sc_len;
        if hdr_idx >= end {
            return;
        }
        let nal_type = self.raw[hdr_idx] & 0x1F;
        // 已有 VCL 切片时，遇到 AUD/SPS/PPS/SEI 或新的 IDR/非 IDR 切片即切分上一访问单元。
        if self.has_vcl && matches!(nal_type, 1 | 5 | 6 | 7 | 8 | 9) {
            self.flush_au(out);
        }
        if self
            .current_au
            .len()
            .saturating_add(end - start)
            > MAX_ANNEX_B_BUF
        {
            self.current_au.clear();
            self.has_vcl = false;
            return;
        }
        self.current_au.extend_from_slice(&self.raw[start..end]);
        if is_vcl_nal(nal_type) {
            self.has_vcl = true;
        }
    }

    fn flush_au(&mut self, out: &mut Vec<EncodedVideo>) {
        if self.current_au.is_empty() {
            return;
        }
        let data = std::mem::take(&mut self.current_au);
        self.has_vcl = false;
        let keyframe = annex_b_is_keyframe(&data);
        out.push(EncodedVideo { keyframe, data });
    }
}

/// VA-API H.264 硬件编码器。
pub(crate) struct VaapiH264Encoder {
    width: u32,
    height: u32,
    row_bytes: usize,
    frame_bytes: usize,
    scratch: Vec<u8>,
    stdin: Option<ChildStdin>,
    queue: Arc<Mutex<VecDeque<EncodedVideo>>>,
    stop: Arc<AtomicBool>,
    dead: Arc<AtomicBool>,
    child: Option<Child>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for VaapiH264Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaapiH264Encoder")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl VaapiH264Encoder {
    /// 启动 `ffmpeg` `h264_vaapi` 硬件编码子进程。
    pub(crate) fn new(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self, PlatformError> {
        if !available() {
            return Err(PlatformError::Unsupported);
        }
        let dev = render_device().ok_or(PlatformError::Unsupported)?;
        let ffmpeg = find_cmd("ffmpeg").ok_or(PlatformError::Unsupported)?;
        if width == 0 || height == 0 {
            return Err(PlatformError::Failed("编码器分辨率不能为 0".to_owned()));
        }
        let row_bytes = (width as usize)
            .checked_mul(4)
            .ok_or_else(|| PlatformError::Failed("编码器行宽溢出".to_owned()))?;
        let frame_bytes = row_bytes
            .checked_mul(height as usize)
            .ok_or_else(|| PlatformError::Failed("编码器帧大小溢出".to_owned()))?;

        let fps = fps.max(1);
        let bitrate = bitrate.max(MIN_BITRATE);
        let gop = fps.saturating_mul(4);
        let video_size = format!("{width}x{height}");
        let fps_str = fps.to_string();
        let bitrate_str = bitrate.to_string();
        let gop_str = gop.to_string();

        let mut child = Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-vaapi_device",
                &dev,
                "-f",
                "rawvideo",
                "-pixel_format",
                "bgr0",
                "-video_size",
                &video_size,
                "-framerate",
                &fps_str,
                "-i",
                "pipe:0",
                "-vf",
                "format=nv12,hwupload",
                "-c:v",
                "h264_vaapi",
                "-b:v",
                &bitrate_str,
                "-bf",
                "0",
                "-g",
                &gop_str,
                "-f",
                "h264",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| PlatformError::Failed(format!("无法启动 ffmpeg VA-API 编码器：{e}")))?;

        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PlatformError::Failed("无法获取 ffmpeg 标准输入管道".to_owned()));
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PlatformError::Failed("无法获取 ffmpeg 标准输出管道".to_owned()));
        };

        let queue = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_ENCODED_QUEUE)));
        let stop = Arc::new(AtomicBool::new(false));
        let dead = Arc::new(AtomicBool::new(false));
        let q_bg = Arc::clone(&queue);
        let stop_bg = Arc::clone(&stop);
        let dead_bg = Arc::clone(&dead);

        let thread = match thread::Builder::new()
            .name("rf-vaapi-enc".to_owned())
            .spawn(move || {
                let mut splitter = AnnexBSplitter::new();
                let mut buf = vec![0u8; READ_CHUNK];
                let mut produced = Vec::new();
                while !stop_bg.load(Ordering::Acquire) {
                    match stdout.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            produced.clear();
                            splitter.push(&buf[..n], &mut produced);
                            if !produced.is_empty() {
                                let mut q = q_bg.lock().unwrap_or_else(PoisonError::into_inner);
                                for pkt in produced.drain(..) {
                                    while q.len() >= MAX_ENCODED_QUEUE {
                                        q.pop_front();
                                    }
                                    q.push_back(pkt);
                                }
                            }
                        }
                    }
                }
                if !stop_bg.load(Ordering::Acquire) {
                    produced.clear();
                    splitter.finish(&mut produced);
                    if !produced.is_empty() {
                        let mut q = q_bg.lock().unwrap_or_else(PoisonError::into_inner);
                        for pkt in produced.drain(..) {
                            while q.len() >= MAX_ENCODED_QUEUE {
                                q.pop_front();
                            }
                            q.push_back(pkt);
                        }
                    }
                }
                dead_bg.store(true, Ordering::Release);
            }) {
            Ok(h) => h,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PlatformError::Failed(format!("无法创建 VA-API 编码读线程：{e}")));
            }
        };

        Ok(Self {
            width,
            height,
            row_bytes,
            frame_bytes,
            scratch: Vec::new(),
            stdin: Some(stdin),
            queue,
            stop,
            dead,
            child: Some(child),
            thread: Some(thread),
        })
    }
}

impl VideoEncoder for VaapiH264Encoder {
    fn encode(
        &mut self,
        frame: &ScreenFrame,
        _force_keyframe: bool,
    ) -> Result<Option<EncodedVideo>, PlatformError> {
        // 注：rawvideo 管道模式不支持逐帧带外强制 IDR，关键帧间隔由 `-g <fps*4>` 控制。
        if self.dead.load(Ordering::Acquire) {
            return Err(PlatformError::Failed("VA-API 编码进程已退出".to_owned()));
        }
        if frame.width != self.width || frame.height != self.height {
            return Err(PlatformError::Failed(format!(
                "输入帧尺寸 {}x{} 与编码器配置 {}x{} 不一致",
                frame.width, frame.height, self.width, self.height
            )));
        }
        if frame.stride < self.row_bytes {
            return Err(PlatformError::Failed("输入帧 stride 小于行宽".to_owned()));
        }
        let needed = frame
            .stride
            .checked_mul(self.height as usize - 1)
            .and_then(|v| v.checked_add(self.row_bytes))
            .ok_or_else(|| PlatformError::Failed("输入帧缓冲长度溢出".to_owned()))?;
        if frame.data.len() < needed {
            return Err(PlatformError::Failed("输入帧像素数据不完整".to_owned()));
        }

        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| PlatformError::Failed("VA-API 编码器输入管道已关闭".to_owned()))?;

        let write_res = if frame.stride == self.row_bytes {
            stdin.write_all(&frame.data[..self.frame_bytes])
        } else {
            self.scratch.clear();
            self.scratch.reserve(self.frame_bytes);
            for y in 0..self.height as usize {
                let start = y * frame.stride;
                self.scratch
                    .extend_from_slice(&frame.data[start..start + self.row_bytes]);
            }
            stdin.write_all(&self.scratch)
        };
        if let Err(e) = write_res {
            return Err(PlatformError::Failed(format!("写入 VA-API 编码器失败：{e}")));
        }

        // 按 FIFO 取出最早的未读访问单元，保证 H.264 帧间参考顺序不被破坏（队列有界以控延迟）。
        Ok(self
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front())
    }
}

impl Drop for VaapiH264Encoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        drop(self.stdin.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PpmHeaderState {
    Complete {
        width: u32,
        height: u32,
        header_len: usize,
    },
    Incomplete,
    Invalid,
}

fn is_ppm_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0B | 0x0C)
}

fn read_ppm_token<'a>(data: &'a [u8], pos: &mut usize) -> Result<Option<&'a [u8]>, ()> {
    loop {
        while *pos < data.len() && is_ppm_ws(data[*pos]) {
            *pos += 1;
        }
        if *pos >= data.len() {
            return Ok(None);
        }
        if data[*pos] == b'#' {
            *pos += 1;
            while *pos < data.len() && data[*pos] != b'\n' {
                *pos += 1;
            }
            if *pos >= data.len() {
                return Ok(None);
            }
            *pos += 1;
        } else {
            break;
        }
    }
    let start = *pos;
    while *pos < data.len() && !is_ppm_ws(data[*pos]) && data[*pos] != b'#' {
        *pos += 1;
    }
    if *pos >= data.len() {
        // 令牌末尾尚未出现分隔空白，继续等待更多字节。
        return Ok(None);
    }
    let token = &data[start..*pos];
    if token.is_empty() {
        Err(())
    } else {
        Ok(Some(token))
    }
}

fn parse_ascii_u32(bytes: &[u8]) -> Option<u32> {
    let s = std::str::from_utf8(bytes).ok()?;
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

/// 增量解析二进制 PPM（`P6`）帧头；成功后 `header_len` 紧接首个原始 RGB 像素字节。
fn parse_ppm_header(data: &[u8]) -> PpmHeaderState {
    let mut pos = 0;
    let Ok(Some(magic)) = read_ppm_token(data, &mut pos) else {
        return if data.len() >= 2 && &data[..2] != b"P6" && !is_ppm_ws(data[0]) && data[0] != b'#' {
            PpmHeaderState::Invalid
        } else {
            PpmHeaderState::Incomplete
        };
    };
    if magic != b"P6" {
        return PpmHeaderState::Invalid;
    }
    let Ok(Some(w_tok)) = read_ppm_token(data, &mut pos) else {
        return PpmHeaderState::Incomplete;
    };
    let Some(width) = parse_ascii_u32(w_tok).filter(|&v| (1..=MAX_DECODE_DIM).contains(&v)) else {
        return PpmHeaderState::Invalid;
    };
    let Ok(Some(h_tok)) = read_ppm_token(data, &mut pos) else {
        return PpmHeaderState::Incomplete;
    };
    let Some(height) = parse_ascii_u32(h_tok).filter(|&v| (1..=MAX_DECODE_DIM).contains(&v)) else {
        return PpmHeaderState::Invalid;
    };
    let Ok(Some(max_tok)) = read_ppm_token(data, &mut pos) else {
        return PpmHeaderState::Incomplete;
    };
    if parse_ascii_u32(max_tok) != Some(255) {
        return PpmHeaderState::Invalid;
    }
    // PPM 规范：`maxval` 后恰好跟一个空白字节，紧接着就是二进制 RGB 像素数据。
    if pos >= data.len() {
        return PpmHeaderState::Incomplete;
    }
    if !is_ppm_ws(data[pos]) {
        return PpmHeaderState::Invalid;
    }
    PpmHeaderState::Complete {
        width,
        height,
        header_len: pos + 1,
    }
}

fn read_ppm_frame<R: Read>(reader: &mut R, rgb_buf: &mut Vec<u8>) -> Option<ScreenFrame> {
    let mut header = Vec::with_capacity(32);
    let mut byte = [0u8; 1];
    let (width, height) = loop {
        if header.len() >= MAX_PPM_HEADER {
            return None;
        }
        if reader.read_exact(&mut byte).is_err() {
            return None;
        }
        header.push(byte[0]);
        match parse_ppm_header(&header) {
            PpmHeaderState::Complete { width, height, .. } => break (width, height),
            PpmHeaderState::Incomplete => {}
            PpmHeaderState::Invalid => return None,
        }
    };

    let pixels = (width as usize).checked_mul(height as usize)?;
    let rgb_len = pixels.checked_mul(3)?;
    let stride = (width as usize).checked_mul(4)?;
    let bgra_len = pixels.checked_mul(4)?;

    rgb_buf.resize(rgb_len, 0);
    if reader.read_exact(rgb_buf).is_err() {
        return None;
    }
    let mut data = Vec::with_capacity(bgra_len);
    for px in rgb_buf.chunks_exact(3) {
        data.push(px[2]); // B
        data.push(px[1]); // G
        data.push(px[0]); // R
        data.push(0xFF); // A
    }
    Some(ScreenFrame {
        width,
        height,
        stride,
        data,
    })
}

/// VA-API H.264 硬件解码器（支持动态分辨率切换）。
pub(crate) struct VaapiH264Decoder {
    stdin: Option<ChildStdin>,
    latest: Arc<Mutex<Option<ScreenFrame>>>,
    stop: Arc<AtomicBool>,
    dead: Arc<AtomicBool>,
    child: Option<Child>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for VaapiH264Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaapiH264Decoder").finish_non_exhaustive()
    }
}

impl VaapiH264Decoder {
    /// 启动 `ffmpeg` VA-API H.264 硬件解码子进程。
    pub(crate) fn new() -> Result<Self, PlatformError> {
        if !available() {
            return Err(PlatformError::Unsupported);
        }
        let dev = render_device().ok_or(PlatformError::Unsupported)?;
        let ffmpeg = find_cmd("ffmpeg").ok_or(PlatformError::Unsupported)?;

        let mut child = Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-hwaccel",
                "vaapi",
                "-hwaccel_device",
                &dev,
                "-f",
                "h264",
                "-i",
                "pipe:0",
                "-f",
                "image2pipe",
                "-vcodec",
                "ppm",
                "-pix_fmt",
                "rgb24",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| PlatformError::Failed(format!("无法启动 ffmpeg VA-API 解码器：{e}")))?;

        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PlatformError::Failed("无法获取 ffmpeg 标准输入管道".to_owned()));
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PlatformError::Failed("无法获取 ffmpeg 标准输出管道".to_owned()));
        };

        let latest = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let dead = Arc::new(AtomicBool::new(false));
        let latest_bg = Arc::clone(&latest);
        let stop_bg = Arc::clone(&stop);
        let dead_bg = Arc::clone(&dead);

        let thread = match thread::Builder::new()
            .name("rf-vaapi-dec".to_owned())
            .spawn(move || {
                let mut reader = BufReader::with_capacity(READ_CHUNK, stdout);
                let mut rgb_buf = Vec::new();
                while !stop_bg.load(Ordering::Acquire) {
                    let Some(frame) = read_ppm_frame(&mut reader, &mut rgb_buf) else {
                        break;
                    };
                    *latest_bg.lock().unwrap_or_else(PoisonError::into_inner) = Some(frame);
                }
                dead_bg.store(true, Ordering::Release);
            }) {
            Ok(h) => h,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PlatformError::Failed(format!("无法创建 VA-API 解码读线程：{e}")));
            }
        };

        Ok(Self {
            stdin: Some(stdin),
            latest,
            stop,
            dead,
            child: Some(child),
            thread: Some(thread),
        })
    }
}

impl VideoDecoder for VaapiH264Decoder {
    fn decode(&mut self, annex_b: &[u8]) -> Result<Option<ScreenFrame>, PlatformError> {
        if !annex_b.is_empty() {
            if self.dead.load(Ordering::Acquire) {
                return Err(PlatformError::Failed("VA-API 解码进程已退出".to_owned()));
            }
            let stdin = self
                .stdin
                .as_mut()
                .ok_or_else(|| PlatformError::Failed("VA-API 解码器输入管道已关闭".to_owned()))?;
            if let Err(e) = stdin.write_all(annex_b) {
                return Err(PlatformError::Failed(format!("写入 VA-API 解码器失败：{e}")));
            }
        }
        Ok(self
            .latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take())
    }
}

impl Drop for VaapiH264Decoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        drop(self.stdin.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_annex_b_keyframes_and_splits_access_units() {
        // SPS (7) + PPS (8) + IDR (5) -> 1 个关键帧 AU；随后 P 帧 (1) 与 AUD (9) + P 帧 (1)。
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E]); // SPS
        stream.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]); // PPS
        stream.extend_from_slice(&[0, 0, 1, 0x65, 0x88, 0xAA]); // IDR
        stream.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x11]); // non-IDR P-slice
        stream.extend_from_slice(&[0, 0, 0, 1, 0x09, 0x30]); // AUD
        stream.extend_from_slice(&[0, 0, 1, 0x41, 0x9B, 0x22]); // non-IDR P-slice

        let mut splitter = AnnexBSplitter::new();
        let mut out = Vec::new();
        // 按 3 字节碎块喂入，验证跨块起始码解析。
        for chunk in stream.chunks(3) {
            splitter.push(chunk, &mut out);
        }
        splitter.finish(&mut out);

        assert_eq!(out.len(), 3);
        assert!(out[0].keyframe);
        assert!(!out[1].keyframe);
        assert!(!out[2].keyframe);
        assert!(annex_b_is_keyframe(&out[0].data));
        assert!(!annex_b_is_keyframe(&out[1].data));
        assert!(annex_b_is_keyframe(&[0, 0, 1, 0x67, 0x01])); // SPS alone
        assert!(annex_b_is_keyframe(&[0, 0, 0, 1, 0x65, 0x88])); // IDR alone
    }

    #[test]
    fn parses_ppm_headers_and_expands_rgb_to_bgra() {
        assert_eq!(parse_ppm_header(b"P"), PpmHeaderState::Incomplete);
        assert_eq!(parse_ppm_header(b"P6\n1920 1080\n255"), PpmHeaderState::Incomplete);
        assert_eq!(
            parse_ppm_header(b"P6\n1920 1080\n255\n"),
            PpmHeaderState::Complete {
                width: 1920,
                height: 1080,
                header_len: 17,
            }
        );
        assert_eq!(
            parse_ppm_header(b"P6\n# note\n2 1\n255\n\x20\x01\x02"),
            PpmHeaderState::Complete {
                width: 2,
                height: 1,
                header_len: 18,
            }
        );
        assert_eq!(parse_ppm_header(b"P5\n2 1\n255\n"), PpmHeaderState::Invalid);
        assert_eq!(parse_ppm_header(b"P6\n2 1\n65535\n"), PpmHeaderState::Invalid);
        assert_eq!(parse_ppm_header(b"P6\n0 1\n255\n"), PpmHeaderState::Invalid);

        // 连续两帧（分辨率动态变化），且首像素字节为空白字符 0x20，确认不被吞掉。
        let mut pipe = Vec::new();
        pipe.extend_from_slice(b"P6\n2 1\n255\n");
        pipe.extend_from_slice(&[0x20, 0x40, 0x60, 0xAA, 0xBB, 0xCC]);
        pipe.extend_from_slice(b"P6\n1 1\n255\n");
        pipe.extend_from_slice(&[0x01, 0x02, 0x03]);

        let mut cursor: &[u8] = &pipe;
        let mut rgb_buf = Vec::new();
        let f1 = read_ppm_frame(&mut cursor, &mut rgb_buf);
        assert_eq!(
            f1,
            Some(ScreenFrame {
                width: 2,
                height: 1,
                stride: 8,
                data: vec![0x60, 0x40, 0x20, 0xFF, 0xCC, 0xBB, 0xAA, 0xFF],
            })
        );
        let f2 = read_ppm_frame(&mut cursor, &mut rgb_buf);
        assert_eq!(
            f2,
            Some(ScreenFrame {
                width: 1,
                height: 1,
                stride: 4,
                data: vec![0x03, 0x02, 0x01, 0xFF],
            })
        );
        assert_eq!(read_ppm_frame(&mut cursor, &mut rgb_buf), None);
    }
}
