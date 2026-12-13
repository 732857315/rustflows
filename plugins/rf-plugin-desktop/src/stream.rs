//! 被控端推流：采集显示器画面，按双方能力选择编码发送。
//!
//! - 观看端在会话开始时告知能解码的格式（[`encode_caps`]）。双方都支持 H.264 时用 H.264（硬件编码，
//!   适合视频与互联网），否则用图块编码（无损，适合局域网与桌面内容）；
//! - 在独立线程中运行，会话结束（[`DesktopStream`] 被丢弃）或连接关闭时停止；
//! - 图块编码：连接拥塞时被拒绝的图块留到下一帧补发；H.264：发送队列积压时不编码新画面（已编码的
//!   帧不能丢弃），万一发送失败则下一帧强制关键帧；
//! - 控制端可以切换显示器（[`encode_select`]）或在解码出错时请求关键帧（[`encode_keyframe_request`]）。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_codec::tiles::{BgraRef, TileEncoder};
use rf_link::{ChannelKind, Link, PathKind};
use rf_platform::{PlatformError, ScreenFrame, ScreenStream, VideoDecoder, VideoEncoder};
use rf_session::{Screen, ViewStream};

/// 采集一块显示器：显示器编号与最大宽度。
pub(crate) type Capture =
    Arc<dyn Fn(u32, u32) -> Result<Box<dyn ScreenStream>, PlatformError> + Send + Sync>;
/// 创建 H.264 编码器：宽、高、帧率、码率。
pub(crate) type EncoderFactory =
    Arc<dyn Fn(u32, u32, u32, u32) -> Result<Box<dyn VideoEncoder>, PlatformError> + Send + Sync>;
/// 创建 H.264 解码器。
pub(crate) type DecoderFactory =
    Arc<dyn Fn() -> Result<Box<dyn VideoDecoder>, PlatformError> + Send + Sync>;

/// 本机的采集与编解码能力。
#[derive(Clone)]
pub(crate) struct Media {
    pub(crate) capture: Capture,
    pub(crate) encoder: Option<EncoderFactory>,
    pub(crate) decoder: Option<DecoderFactory>,
}

/// 画面最大宽度（逻辑像素）。
const MAX_WIDTH: u32 = 1920;
/// Git 密文兜底通道下的画面最大宽度（减小单帧体积，提升可用性）。
const GIT_MAX_WIDTH: u32 = 960;
/// Git 密文兜底通道下两帧之间的最小发送间隔。
const GIT_FRAME_INTERVAL: Duration = Duration::from_millis(1200);
/// 每个图块包的目标大小。
const PACKET: usize = 256 * 1024;
/// 两次检查新画面之间的间隔（约 60 次每秒；实际帧率由采集决定）。
const POLL: Duration = Duration::from_millis(16);
/// 发送队列中等待的视频包达到这个数量时，H.264 暂不编码新画面。
const MAX_BACKLOG: usize = 2;
const FPS: u32 = 30;

/// 观看端能解码图块编码（所有版本都支持）。
pub(crate) const CAP_TILES: u32 = 1;
/// 观看端能解码 H.264。
pub(crate) const CAP_H264: u32 = 1 << 1;

const SELECT_MAGIC: &[u8; 6] = b"RFDSEL";
const CAPS_MAGIC: &[u8; 6] = b"RFDCAP";
const KEY_MAGIC: &[u8; 6] = b"RFDKEY";
/// H.264 视频包：`"RFH1"`、宽 u32、高 u32、标志 u8（位 0 为关键帧），然后是 Annex B 字节流。
pub(crate) const H264_MAGIC: &[u8; 4] = b"RFH1";

/// 控制端请求切换到某块显示器。
pub(crate) fn encode_select(display: u32) -> Vec<u8> {
    let mut out = SELECT_MAGIC.to_vec();
    out.extend_from_slice(&display.to_be_bytes());
    out
}

fn decode_u32(bytes: &[u8], magic: &[u8; 6]) -> Option<u32> {
    let rest = bytes.strip_prefix(magic.as_slice())?;
    let b: [u8; 4] = rest.try_into().ok()?;
    Some(u32::from_be_bytes(b))
}

pub(crate) fn decode_select(bytes: &[u8]) -> Option<u32> {
    decode_u32(bytes, SELECT_MAGIC)
}

/// 观看端能解码的格式（位标志）。
pub(crate) fn encode_caps(caps: u32) -> Vec<u8> {
    let mut out = CAPS_MAGIC.to_vec();
    out.extend_from_slice(&caps.to_be_bytes());
    out
}

/// 观看端请求关键帧（例如解码出错后）。
pub(crate) fn encode_keyframe_request() -> Vec<u8> {
    KEY_MAGIC.to_vec()
}

/// H.264 视频包。
pub(crate) fn encode_h264(width: u32, height: u32, keyframe: bool, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(13 + data.len());
    out.extend_from_slice(H264_MAGIC);
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.push(u8::from(keyframe));
    out.extend_from_slice(data);
    out
}

/// 解析 H.264 视频包：(宽, 高, 是否关键帧, Annex B)。
pub(crate) fn decode_h264(packet: &[u8]) -> Option<(u32, u32, bool, &[u8])> {
    let rest = packet.strip_prefix(H264_MAGIC.as_slice())?;
    if rest.len() < 9 {
        return None;
    }
    let w = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
    let h = u32::from_be_bytes([rest[4], rest[5], rest[6], rest[7]]);
    Some((w, h, rest[8] & 1 == 1, &rest[9..]))
}

/// 推流线程与会话之间共享的控制。
#[derive(Default)]
struct Controls {
    stop: AtomicBool,
    selected: AtomicU32,
    caps: AtomicU32,
    keyframe: AtomicBool,
}

/// 正在推送的画面。
pub(crate) struct DesktopStream {
    controls: Arc<Controls>,
    displays: Vec<u32>,
    thread: Option<JoinHandle<()>>,
}

impl ViewStream for DesktopStream {
    fn on_data(&mut self, payload: &[u8]) {
        if let Some(d) = decode_select(payload) {
            // 只接受本机真实存在的显示器。
            if self.displays.contains(&d) {
                self.controls.selected.store(d, Ordering::SeqCst);
            }
        } else if let Some(caps) = decode_u32(payload, CAPS_MAGIC) {
            self.controls.caps.store(caps, Ordering::SeqCst);
        } else if payload == KEY_MAGIC.as_slice() {
            self.controls.keyframe.store(true, Ordering::SeqCst);
        }
    }
}

impl Drop for DesktopStream {
    fn drop(&mut self) {
        self.controls.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 开始推送：默认主显示器；在收到观看端能力之前使用图块编码。
pub(crate) fn start(
    link: Arc<Link>,
    displays: &[Screen],
    media: Media,
) -> Result<Box<dyn ViewStream>, String> {
    let first = displays
        .iter()
        .find(|s| s.primary)
        .or_else(|| displays.first())
        .map(|s| s.id)
        .ok_or("没有可共享的显示器")?;
    let controls = Arc::new(Controls {
        selected: AtomicU32::new(first),
        caps: AtomicU32::new(CAP_TILES),
        ..Controls::default()
    });
    let c = controls.clone();
    let thread = thread::Builder::new()
        .name("rf-desktop-stream".to_owned())
        .spawn(move || run(&link, &c, &media))
        .map_err(|e| e.to_string())?;
    Ok(Box::new(DesktopStream {
        controls,
        displays: displays.iter().map(|s| s.id).collect(),
        thread: Some(thread),
    }))
}

/// 按画面大小估算码率：每像素每帧约 0.1 bit，限制在 1–20 Mbit/s。
fn bitrate(width: u32, height: u32) -> u32 {
    (u64::from(width) * u64::from(height) * u64::from(FPS) / 10).clamp(1_000_000, 20_000_000) as u32
}

struct H264State {
    encoder: Box<dyn VideoEncoder>,
    size: (u32, u32),
}

fn run(link: &Link, controls: &Controls, media: &Media) {
    let git_mode = link.path_kind() == PathKind::Git;
    let max_width = if git_mode { GIT_MAX_WIDTH } else { MAX_WIDTH };
    let mut tiles = TileEncoder::new();
    let mut h264: Option<H264State> = None;
    let mut h264_failed = false;
    let mut current: Option<(u32, Box<dyn ScreenStream>)> = None;
    let mut last_frame: Option<ScreenFrame> = None;
    let mut last_git_send = Instant::now()
        .checked_sub(GIT_FRAME_INTERVAL)
        .unwrap_or_else(Instant::now);
    let mut retry_at = Instant::now();
    // 有新画面，或上一帧没有完整送达时才编码；静止画面不做任何工作。
    let mut pending = false;
    let mut need_key = true;
    while !controls.stop.load(Ordering::SeqCst) && !link.is_closed() {
        let want = controls.selected.load(Ordering::SeqCst);
        if current.as_ref().is_none_or(|(d, _)| *d != want) && Instant::now() >= retry_at {
            current = None;
            last_frame = None;
            match (media.capture)(want, max_width) {
                Ok(s) => {
                    current = Some((want, s));
                    tiles.reset();
                    need_key = true;
                }
                // 权限或显示器暂时不可用：稍后重试，不结束会话。
                Err(_) => retry_at = Instant::now() + Duration::from_secs(1),
            }
        }
        if let Some((_, s)) = &mut current
            && let Some(f) = s.latest()
        {
            last_frame = Some(f);
            pending = true;
        }
        if controls.keyframe.swap(false, Ordering::SeqCst) {
            need_key = true;
            pending = last_frame.is_some();
            tiles.reset();
        }
        let want_h264 = !git_mode
            && controls.caps.load(Ordering::SeqCst) & CAP_H264 != 0
            && media.encoder.is_some()
            && !h264_failed;
        if pending && let Some(f) = &last_frame {
            if git_mode && (link.bulk_backlog() > 0 || last_git_send.elapsed() < GIT_FRAME_INTERVAL)
            {
                thread::sleep(POLL * 4);
                continue;
            }
            if want_h264 {
                if link.bulk_backlog() >= MAX_BACKLOG {
                    // 发送队列积压：等它消化，稍后编码最新的画面。
                    thread::sleep(POLL);
                    continue;
                }
                if h264.as_ref().is_none_or(|s| s.size != (f.width, f.height)) {
                    h264 = None;
                    if let Some(make) = &media.encoder {
                        match make(f.width, f.height, FPS, bitrate(f.width, f.height)) {
                            Ok(encoder) => {
                                h264 = Some(H264State {
                                    encoder,
                                    size: (f.width, f.height),
                                });
                                need_key = true;
                            }
                            Err(_) => h264_failed = true,
                        }
                    }
                }
                if let Some(state) = &mut h264 {
                    match state.encoder.encode(f, need_key) {
                        Ok(Some(e)) => {
                            let packet = encode_h264(f.width, f.height, e.keyframe, &e.data);
                            if link.send(ChannelKind::Video, packet).is_ok() {
                                if e.keyframe {
                                    need_key = false;
                                }
                            } else {
                                // 已编码的帧没有送出：对方的参考链断了，下一帧从关键帧开始。
                                need_key = true;
                            }
                        }
                        Ok(None) => {}
                        Err(_) => {
                            h264 = None;
                            h264_failed = true;
                            tiles.reset();
                        }
                    }
                    pending = false;
                }
            } else {
                h264 = None;
                let packet_limit = if git_mode { 36 * 1024 } else { PACKET };
                let stats = tiles.encode(
                    BgraRef {
                        width: f.width,
                        height: f.height,
                        stride: f.stride,
                        data: &f.data,
                    },
                    packet_limit,
                    |p| link.send(ChannelKind::Video, p).is_ok(),
                );
                if git_mode {
                    last_git_send = Instant::now();
                }
                pending = stats.backlogged;
            }
        }
        thread::sleep(if pending { POLL * 2 } else { POLL });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_messages_roundtrip() {
        assert_eq!(decode_select(&encode_select(69_734_406)), Some(69_734_406));
        assert_eq!(decode_select(b"RFDSEL\x00"), None);
        assert_eq!(decode_select(b"nope"), None);
        assert_eq!(
            decode_u32(&encode_caps(CAP_TILES | CAP_H264), CAPS_MAGIC),
            Some(3)
        );
        let p = encode_h264(1280, 800, true, &[0, 0, 0, 1, 0x65]);
        assert_eq!(
            decode_h264(&p),
            Some((1280, 800, true, &[0, 0, 0, 1, 0x65][..]))
        );
        assert_eq!(decode_h264(b"RFH1\x00"), None);
        assert_eq!(bitrate(1920, 1080), 6_220_800);
        assert_eq!(bitrate(100, 100), 1_000_000);
    }
}
