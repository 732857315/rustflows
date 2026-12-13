//! 被控端推流：采集显示器画面，按双方能力选择编码发送。
//!
//! - 观看端在会话开始时告知能解码的格式（[`encode_caps`]）。双方都支持 H.264 时用硬件 H.264（60 FPS）；
//! - 图块编码支持 `RFT2` 智能混合模式（文字/少量变动无损 LZ4 + 大面积运动快速 JPEG + 静止自动无损锐化），
//!   并完全向后兼容仅支持 `RFT1` 的旧版客户端；
//! - 响应观看端画质切换（智能 / 无损 / 极速）与轻量 RTT 延迟探测（PING/PONG）；
//! - 去除发送拥塞时的长休眠阻塞，在局域网下保持低延迟、无撕裂 60 FPS 流畅推送。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_codec::tiles::{BgraRef, TileEncoder, TileMode};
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

/// 画面最大宽度（逻辑/物理像素上限）。
const MAX_WIDTH: u32 = 1920;
/// Git 密文兜底通道下的画面最大宽度（减小单帧体积，提升可用性）。
const GIT_MAX_WIDTH: u32 = 960;
/// Git 密文兜底通道下两帧之间的最小发送间隔。
const GIT_FRAME_INTERVAL: Duration = Duration::from_millis(1000);
/// 局域网 / P2P 单包目标大小（512 KB，使整幅混合帧尽量一包送达、杜绝横条撕裂）。
const PACKET_LAN: usize = 512 * 1024;
/// 中继单包目标大小。
const PACKET_RELAY: usize = 256 * 1024;
/// 正常检查新画面的短间隔（4ms，低延迟跟进 60Hz 采集）。
const POLL_IDLE: Duration = Duration::from_millis(4);
/// 发送队列短暂积压时的让出间隔（2ms，不再人为停顿 32ms 拖垮帧率）。
const POLL_BACKLOG: Duration = Duration::from_millis(2);
/// 画面静止超过此时间后渐进补发无损图块恢复像素级清晰度。
const REFINE_AFTER: Duration = Duration::from_millis(220);
/// 每次静止锐化最多补发的图块数（避免阻塞下一瞬间的突发操作）。
const REFINE_BATCH: usize = 28;
/// 发送队列中等待的视频包达到这个数量时，H.264 暂不编码新画面。
const MAX_BACKLOG: usize = 3;
const FPS: u32 = 60;

/// 观看端能解码 `RFT1` 无损图块编码（所有版本都支持）。
pub(crate) const CAP_TILES: u32 = 1;
/// 观看端能解码 H.264。
pub(crate) const CAP_H264: u32 = 1 << 1;
/// 观看端能解码 `RFT2` 智能混合（LZ4 + JPEG）图块编码。
pub(crate) const CAP_TILES_V2: u32 = 1 << 2;

/// 画面质量档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum QualityMode {
    /// 智能混合：文字无损、运动快速 JPEG、静止无损锐化（默认推荐）。
    #[default]
    Smart = 0,
    /// 纯无损原画（适合审图与阅读小字）。
    Lossless = 1,
    /// 极速省流（弱网/跨公网优先流畅度）。
    Fast = 2,
}

impl QualityMode {
    pub(crate) fn from_wire(v: u32) -> Self {
        match v {
            1 => Self::Lossless,
            2 => Self::Fast,
            _ => Self::Smart,
        }
    }

    pub(crate) fn next(self) -> Self {
        match self {
            Self::Smart => Self::Lossless,
            Self::Lossless => Self::Fast,
            Self::Fast => Self::Smart,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Smart => "智能",
            Self::Lossless => "无损",
            Self::Fast => "流畅",
        }
    }
}

const SELECT_MAGIC: &[u8; 6] = b"RFDSEL";
const CAPS_MAGIC: &[u8; 6] = b"RFDCAP";
const KEY_MAGIC: &[u8; 6] = b"RFDKEY";
const QUALITY_MAGIC: &[u8; 6] = b"RFDQLT";
const PING_MAGIC: &[u8; 6] = b"RFDPNG";
const PONG_MAGIC: &[u8; 6] = b"RFDPON";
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

fn decode_u64(bytes: &[u8], magic: &[u8; 6]) -> Option<u64> {
    let rest = bytes.strip_prefix(magic.as_slice())?;
    let b: [u8; 8] = rest.try_into().ok()?;
    Some(u64::from_be_bytes(b))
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

/// 观看端切换画质模式。
pub(crate) fn encode_quality(mode: QualityMode) -> Vec<u8> {
    let mut out = QUALITY_MAGIC.to_vec();
    out.extend_from_slice(&(mode as u32).to_be_bytes());
    out
}

/// 轻量延迟探测请求。
pub(crate) fn encode_ping(ts_ms: u64) -> Vec<u8> {
    let mut out = PING_MAGIC.to_vec();
    out.extend_from_slice(&ts_ms.to_be_bytes());
    out
}

/// 轻量延迟探测回复。
pub(crate) fn encode_pong(ts_ms: u64) -> Vec<u8> {
    let mut out = PONG_MAGIC.to_vec();
    out.extend_from_slice(&ts_ms.to_be_bytes());
    out
}

pub(crate) fn decode_pong(bytes: &[u8]) -> Option<u64> {
    decode_u64(bytes, PONG_MAGIC)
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
    quality: AtomicU32,
    keyframe: AtomicBool,
}

/// 正在推送的画面。
pub(crate) struct DesktopStream {
    link: Arc<Link>,
    controls: Arc<Controls>,
    displays: Vec<u32>,
    thread: Option<JoinHandle<()>>,
}

impl ViewStream for DesktopStream {
    fn on_data(&mut self, payload: &[u8]) {
        if let Some(d) = decode_select(payload) {
            if self.displays.contains(&d) {
                self.controls.selected.store(d, Ordering::SeqCst);
            }
        } else if let Some(caps) = decode_u32(payload, CAPS_MAGIC) {
            self.controls.caps.store(caps, Ordering::SeqCst);
        } else if let Some(q) = decode_u32(payload, QUALITY_MAGIC) {
            self.controls.quality.store(q, Ordering::SeqCst);
        } else if let Some(ts) = decode_u64(payload, PING_MAGIC) {
            let _ = self.link.send(ChannelKind::Data, encode_pong(ts));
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

/// 开始推送：默认主显示器；在收到观看端能力之前使用兼容图块编码。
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
        quality: AtomicU32::new(QualityMode::Smart as u32),
        ..Controls::default()
    });
    let c = controls.clone();
    let link_for_thread = link.clone();
    let thread = thread::Builder::new()
        .name("rf-desktop-stream".to_owned())
        .spawn(move || run(&link_for_thread, &c, &media))
        .map_err(|e| e.to_string())?;
    Ok(Box::new(DesktopStream {
        link,
        controls,
        displays: displays.iter().map(|s| s.id).collect(),
        thread: Some(thread),
    }))
}

/// 按画面大小与 60fps 估算码率（限制在 2–25 Mbit/s，保证清晰锐利）。
fn bitrate(width: u32, height: u32) -> u32 {
    (u64::from(width) * u64::from(height) * u64::from(FPS) / 12).clamp(2_000_000, 25_000_000) as u32
}

struct H264State {
    encoder: Box<dyn VideoEncoder>,
    size: (u32, u32),
}

fn run(link: &Link, controls: &Controls, media: &Media) {
    let git_mode = link.path_kind() == PathKind::Git;
    let max_width = if git_mode { GIT_MAX_WIDTH } else { MAX_WIDTH };
    let packet_limit = match link.path_kind() {
        PathKind::Git => 36 * 1024,
        PathKind::Relay => PACKET_RELAY,
        PathKind::Direct | PathKind::P2p => PACKET_LAN,
    };
    let mut tiles = TileEncoder::new();
    let mut h264: Option<H264State> = None;
    let mut h264_failed = false;
    let mut current: Option<(u32, Box<dyn ScreenStream>)> = None;
    let mut last_frame: Option<ScreenFrame> = None;
    let mut last_git_send = Instant::now()
        .checked_sub(GIT_FRAME_INTERVAL)
        .unwrap_or_else(Instant::now);
    let mut last_motion = Instant::now();
    let mut retry_at = Instant::now();
    // 有新画面，或上一帧没有完整送达时才编码；静止画面仅做一次渐进无损锐化后完全空闲。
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
                Err(_) => retry_at = Instant::now() + Duration::from_secs(1),
            }
        }
        if let Some((_, s)) = &mut current
            && let Some(f) = s.latest()
        {
            last_frame = Some(f);
            pending = true;
            last_motion = Instant::now();
        }
        if controls.keyframe.swap(false, Ordering::SeqCst) {
            need_key = true;
            pending = last_frame.is_some();
            tiles.reset();
        }
        let caps = controls.caps.load(Ordering::SeqCst);
        let quality = QualityMode::from_wire(controls.quality.load(Ordering::SeqCst));
        let want_h264 = !git_mode
            && quality != QualityMode::Lossless
            && (caps & CAP_H264 != 0)
            && media.encoder.is_some()
            && !h264_failed;
        let supports_v2 = caps & CAP_TILES_V2 != 0;

        if pending && let Some(f) = &last_frame {
            if git_mode && (link.bulk_backlog() > 0 || last_git_send.elapsed() < GIT_FRAME_INTERVAL)
            {
                thread::sleep(Duration::from_millis(40));
                continue;
            }
            if want_h264 {
                if link.bulk_backlog() >= MAX_BACKLOG {
                    thread::sleep(POLL_BACKLOG);
                    continue;
                }
                if h264.as_ref().is_none_or(|s| s.size != (f.width, f.height)) {
                    h264 = None;
                    if let Some(make) = &media.encoder {
                        let rate = match quality {
                            QualityMode::Fast => bitrate(f.width, f.height) / 2,
                            QualityMode::Smart | QualityMode::Lossless => bitrate(f.width, f.height),
                        };
                        match make(f.width, f.height, FPS, rate) {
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
                let tile_mode = if !supports_v2 {
                    TileMode::Lossless
                } else if git_mode {
                    TileMode::Fast { quality: 62 }
                } else {
                    match quality {
                        QualityMode::Smart => TileMode::Smart { quality: 82 },
                        QualityMode::Lossless => TileMode::Lossless,
                        QualityMode::Fast => TileMode::Fast { quality: 68 },
                    }
                };
                let stats = tiles.encode_with_mode(
                    BgraRef {
                        width: f.width,
                        height: f.height,
                        stride: f.stride,
                        data: &f.data,
                    },
                    packet_limit,
                    tile_mode,
                    |p| link.send(ChannelKind::Video, p).is_ok(),
                );
                if git_mode {
                    last_git_send = Instant::now();
                }
                pending = stats.backlogged;
            }
        } else if !want_h264
            && !git_mode
            && supports_v2
            && quality == QualityMode::Smart
            && tiles.has_lossy_tiles()
            && last_motion.elapsed() >= REFINE_AFTER
            && link.bulk_backlog() == 0
            && let Some(f) = &last_frame
        {
            // 画面静止后渐进把有损 JPEG 图块升级为像素级无损 LZ4。
            let _ = tiles.refine_lossless(
                BgraRef {
                    width: f.width,
                    height: f.height,
                    stride: f.stride,
                    data: &f.data,
                },
                packet_limit,
                REFINE_BATCH,
                |p| link.send(ChannelKind::Video, p).is_ok(),
            );
        }
        thread::sleep(if pending { POLL_BACKLOG } else { POLL_IDLE });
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
            decode_u32(&encode_caps(CAP_TILES | CAP_H264 | CAP_TILES_V2), CAPS_MAGIC),
            Some(7)
        );
        assert_eq!(
            decode_u32(&encode_quality(QualityMode::Fast), QUALITY_MAGIC),
            Some(2)
        );
        assert_eq!(decode_pong(&encode_pong(123_456)), Some(123_456));
        let p = encode_h264(1280, 800, true, &[0, 0, 0, 1, 0x65]);
        assert_eq!(
            decode_h264(&p),
            Some((1280, 800, true, &[0, 0, 0, 1, 0x65][..]))
        );
        assert_eq!(decode_h264(b"RFH1\x00"), None);
        assert_eq!(bitrate(1920, 1080), 10_368_000);
        assert_eq!(bitrate(100, 100), 2_000_000);
    }
}
