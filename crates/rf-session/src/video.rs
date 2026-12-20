//! 共享屏幕推流引擎：供远程桌面插件与软件 KVM「远程无缝切屏模式」共用。
//!
//! - 观看端在会话开始时告知能解码的格式（[`encode_caps`]）。双方都支持 H.264 时用硬件 H.264（60 FPS）；
//! - 图块编码支持 `RFT2` 智能混合模式（文字/少量变动无损 LZ4 + 大面积运动快速 JPEG + 静止自动无损锐化），
//!   并完全向后兼容仅支持 `RFT1` 的旧版客户端；
//! - 支持按需暂停与恢复（[`encode_pause`]）：
//!   - 初始处于暂停状态（`start_paused = true`）时不打开屏幕采集，零 CPU / 零带宽，且不触发系统录屏权限弹窗；
//!   - 切回本机暂停后立刻停止编码与发包，但对已打开的采集流保留 15 秒热保活，再次越边时首帧毫秒级恢复，
//!     静置超过 15 秒自动关闭采集省电。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_codec::tiles::{BgraRef, TileEncoder, TileMode};
use rf_link::{ChannelKind, Link, PathKind};
use rf_platform::{
    Permission, PlatformBackend, PlatformError, ScreenFrame, ScreenStream, VideoDecoder,
    VideoEncoder,
};

use crate::bitrate::{BitrateConfig, BitrateEstimator, CongestionSample};
use crate::{Screen, ViewStream};

/// 采集一块显示器：显示器编号与最大宽度。
pub type Capture =
    Arc<dyn Fn(u32, u32) -> Result<Box<dyn ScreenStream>, PlatformError> + Send + Sync>;
/// 创建 H.264 编码器：宽、高、帧率、码率。
pub type EncoderFactory =
    Arc<dyn Fn(u32, u32, u32, u32) -> Result<Box<dyn VideoEncoder>, PlatformError> + Send + Sync>;
/// 创建 H.264 解码器。
pub type DecoderFactory =
    Arc<dyn Fn() -> Result<Box<dyn VideoDecoder>, PlatformError> + Send + Sync>;

/// 本机的采集与编解码能力。
#[derive(Clone)]
pub struct Media {
    /// 显示器采集回调。
    pub capture: Capture,
    /// 可选硬件 H.264 编码器工厂。
    pub encoder: Option<EncoderFactory>,
    /// 可选硬件 H.264 解码器工厂。
    pub decoder: Option<DecoderFactory>,
}

impl std::fmt::Debug for Media {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Media")
            .field("has_encoder", &self.encoder.is_some())
            .field("has_decoder", &self.decoder.is_some())
            .finish_non_exhaustive()
    }
}

/// 根据当前平台后端构造默认屏幕采集与硬件编解码能力。
pub fn local_media() -> Media {
    let caps = rf_platform::platform_backend().info().capabilities;
    let capture: Capture = Arc::new(|display, max_width| {
        rf_platform::platform_backend().screen_stream(display, max_width)
    });
    let encoder: Option<EncoderFactory> = caps.hardware_encode.then(|| {
        Arc::new(|w, h, fps, br| rf_platform::platform_backend().h264_encoder(w, h, fps, br))
            as EncoderFactory
    });
    let decoder: Option<DecoderFactory> = caps.hardware_decode.then(|| {
        Arc::new(|| rf_platform::platform_backend().h264_decoder()) as DecoderFactory
    });
    Media {
        capture,
        encoder,
        decoder,
    }
}

/// 局域网 / P2P 直连画面最大宽度（支持 2K 2560×1440 原生 1:1 与 Retina 高清锐利文字）。
const MAX_WIDTH_LAN: u32 = 2560;
/// 公网中继通道画面最大宽度（兼顾清晰度与中继带宽）。
const MAX_WIDTH_RELAY: u32 = 1920;
/// Git 密文兜底通道下的画面最大宽度（减小单帧体积，提升可用性）。
const GIT_MAX_WIDTH: u32 = 960;
/// Git 密文兜底通道下两帧之间的最小发送间隔。
const GIT_FRAME_INTERVAL: Duration = Duration::from_millis(1000);
/// 局域网 / P2P 单包目标大小（1 MiB，使 2K 混合帧尽量一包送达、杜绝横条撕裂）。
const PACKET_LAN: usize = 1024 * 1024;
/// 中继单包目标大小。
const PACKET_RELAY: usize = 256 * 1024;
/// 正常检查新画面的短间隔（4ms，低延迟跟进 60Hz 采集）。
const POLL_IDLE: Duration = Duration::from_millis(4);
/// 冷暂停时定期复核连接存活的极低频间隔（实际恢复通过 Condvar 亚毫秒级即时唤醒）。
const POLL_COLD_PAUSED: Duration = Duration::from_secs(2);
/// 暂停后保留采集流热备的时长：越边来回切换时首帧零重建延迟，超时自动释放省电。
const PAUSE_WARM_TTL: Duration = Duration::from_secs(60);
/// 发送队列短暂积压时的让出间隔。
const POLL_BACKLOG: Duration = Duration::from_millis(2);
/// 大面积运动停止超过此时间后即渐进补发无损图块恢复像素级清晰度（小面积鼠标移动不打断锐化）。
const REFINE_AFTER: Duration = Duration::from_millis(90);
/// 每次静止锐化最多补发的图块数（2K 屏幕在 ~250ms 内完全还原为 100% 原画无损文字）。
const REFINE_BATCH: usize = 64;
/// 发送队列中等待的视频包达到这个数量时，H.264 暂不编码新画面。
const MAX_BACKLOG: usize = 3;
const FPS: u32 = 60;

/// 观看端能解码 `RFT1` 无损图块编码（所有版本都支持）。
pub const CAP_TILES: u32 = 1;
/// 观看端能解码 H.264。
pub const CAP_H264: u32 = 1 << 1;
/// 观看端能解码 `RFT2` 智能混合（LZ4 + JPEG）图块编码。
pub const CAP_TILES_V2: u32 = 1 << 2;

/// 画面质量档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QualityMode {
    /// 智能混合：文字无损、运动快速 JPEG、静止无损锐化（默认推荐）。
    #[default]
    Smart = 0,
    /// 纯无损原画（适合审图与阅读小字）。
    Lossless = 1,
    /// 极速省流（弱网/跨公网优先流畅度）。
    Fast = 2,
}

impl QualityMode {
    /// 从线上协议编码解析画质档位。
    pub fn from_wire(v: u32) -> Self {
        match v {
            1 => Self::Lossless,
            2 => Self::Fast,
            _ => Self::Smart,
        }
    }

    /// 轮换下一档画质。
    pub fn next(self) -> Self {
        match self {
            Self::Smart => Self::Lossless,
            Self::Lossless => Self::Fast,
            Self::Fast => Self::Smart,
        }
    }

    /// 界面显示标签。
    pub fn label(self) -> &'static str {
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
const PAUSE_MAGIC: &[u8; 6] = b"RFDPSE";
const PRIVACY_SET_MAGIC: &[u8; 6] = b"RFDPRV";
const PRIVACY_STATE_MAGIC: &[u8; 6] = b"RFDPVS";
const SLEEP_END_SET_MAGIC: &[u8; 6] = b"RFDSLP";
const SLEEP_END_STATE_MAGIC: &[u8; 6] = b"RFDSLS";
const CAPTURE_ERR_MAGIC: &[u8; 6] = b"RFDERR";
/// 流参数配置：`"RFDCFG"` + max_width(u32 BE, 0=自动) + target_fps(u32 BE, 0=自动60) + max_bitrate_kbps(u32 BE, 0=自动)。
const STREAM_CFG_MAGIC: &[u8; 6] = b"RFDCFG";
/// H.264 视频包：`"RFH1"`、宽 u32、高 u32、标志 u8（位 0 为关键帧），然后是 Annex B 字节流。
pub const H264_MAGIC: &[u8; 4] = b"RFH1";

/// 控制端请求切换到某块显示器。
pub fn encode_select(display: u32) -> Vec<u8> {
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

/// 解析显示器切换请求。
pub fn decode_select(bytes: &[u8]) -> Option<u32> {
    decode_u32(bytes, SELECT_MAGIC)
}

/// 观看端能解码的格式（位标志）。
pub fn encode_caps(caps: u32) -> Vec<u8> {
    let mut out = CAPS_MAGIC.to_vec();
    out.extend_from_slice(&caps.to_be_bytes());
    out
}

/// 观看端切换画质模式。
pub fn encode_quality(mode: QualityMode) -> Vec<u8> {
    let mut out = QUALITY_MAGIC.to_vec();
    out.extend_from_slice(&(mode as u32).to_be_bytes());
    out
}

/// 观看端动态调整推流参数（分辨率上限、目标帧率、码率上限 kbps；0 表示由发送端按链路自动决策，向后兼容旧版被控端）。
pub fn encode_stream_config(max_width: u32, target_fps: u32, max_bitrate_kbps: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(18);
    out.extend_from_slice(STREAM_CFG_MAGIC);
    out.extend_from_slice(&max_width.to_be_bytes());
    out.extend_from_slice(&target_fps.to_be_bytes());
    out.extend_from_slice(&max_bitrate_kbps.to_be_bytes());
    out
}

/// 解析观看端发来的流参数配置 `(max_width, target_fps, max_bitrate_kbps)`。
pub fn decode_stream_config(bytes: &[u8]) -> Option<(u32, u32, u32)> {
    let rest = bytes.strip_prefix(STREAM_CFG_MAGIC.as_slice())?;
    if rest.len() != 12 {
        return None;
    }
    let mw = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
    let fps = u32::from_be_bytes([rest[4], rest[5], rest[6], rest[7]]);
    let kbps = u32::from_be_bytes([rest[8], rest[9], rest[10], rest[11]]);
    Some((mw, fps, kbps))
}

/// 观看端按需暂停或恢复画面推流（用于 KVM 远程无缝切屏：本机时暂停省流，越边时瞬间恢复）。
pub fn encode_pause(paused: bool) -> Vec<u8> {
    let mut out = PAUSE_MAGIC.to_vec();
    out.push(u8::from(paused));
    out
}

/// 解析暂停/恢复推流请求。
pub fn decode_pause(bytes: &[u8]) -> Option<bool> {
    let [flag] = bytes.strip_prefix(PAUSE_MAGIC.as_slice())? else {
        return None;
    };
    Some(*flag != 0)
}

/// 远端「隐私黑屏防窥」控制指令模式（严格向后兼容旧版 `0`/`1` 字节编码）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivacyRequest {
    /// 关闭隐私黑屏防窥（显式解除）。
    Off,
    /// 为当前控制会话开启隐私黑屏防窥（会话断开且无其他会话持有时自动还原）。
    SessionOn,
    /// 手动/CLI 持久开启隐私黑屏防窥（短连接断开后继续保持，直至显式关闭或本机紧急热键解除）。
    PersistentOn,
}

/// 控制端请求开启或关闭被控端「隐私黑屏防窥」。
pub fn encode_privacy_set(enabled: bool) -> Vec<u8> {
    let mut out = PRIVACY_SET_MAGIC.to_vec();
    out.push(u8::from(enabled));
    out
}

/// CLI / 自动化请求持久开启或关闭被控端「隐私黑屏防窥」（兼容旧版被控端，旧版按非零识别为开启）。
pub fn encode_privacy_set_persistent(enabled: bool) -> Vec<u8> {
    let mut out = PRIVACY_SET_MAGIC.to_vec();
    out.push(if enabled { 2 } else { 0 });
    out
}

/// 解析「隐私黑屏防窥」切换请求（区分会话态开启与持久开启）。
pub fn decode_privacy_set_request(bytes: &[u8]) -> Option<PrivacyRequest> {
    let [flag] = bytes.strip_prefix(PRIVACY_SET_MAGIC.as_slice())? else {
        return None;
    };
    Some(match *flag {
        0 => PrivacyRequest::Off,
        2 => PrivacyRequest::PersistentOn,
        _ => PrivacyRequest::SessionOn,
    })
}

/// 解析「隐私黑屏防窥」切换请求。
pub fn decode_privacy_set(bytes: &[u8]) -> Option<bool> {
    decode_privacy_set_request(bytes).map(|req| req != PrivacyRequest::Off)
}

/// 被控端向控制端同步隐私黑屏能力与当前实时状态 `(supported, active)`。
pub fn encode_privacy_state(supported: bool, active: bool) -> Vec<u8> {
    let mut out = PRIVACY_STATE_MAGIC.to_vec();
    out.push(u8::from(supported));
    out.push(u8::from(active));
    out
}

/// 解析被控端回传的隐私黑屏状态 `(supported, active)`。
pub fn decode_privacy_state(bytes: &[u8]) -> Option<(bool, bool)> {
    let [supported, active] = bytes.strip_prefix(PRIVACY_STATE_MAGIC.as_slice())? else {
        return None;
    };
    Some((*supported != 0, *active != 0))
}

/// 控制端请求设置当前会话「解除控制后自动熄灭被控端屏幕」。
pub fn encode_sleep_on_disconnect_set(enabled: bool) -> Vec<u8> {
    let mut out = SLEEP_END_SET_MAGIC.to_vec();
    out.push(u8::from(enabled));
    out
}

/// 解析「解除控制后自动熄屏」设置请求。
pub fn decode_sleep_on_disconnect_set(bytes: &[u8]) -> Option<bool> {
    let [flag] = bytes.strip_prefix(SLEEP_END_SET_MAGIC.as_slice())? else {
        return None;
    };
    Some(*flag != 0)
}

/// 被控端向控制端同步当前会话「解除控制后自动熄屏」状态。
pub fn encode_sleep_on_disconnect_state(enabled: bool) -> Vec<u8> {
    let mut out = SLEEP_END_STATE_MAGIC.to_vec();
    out.push(u8::from(enabled));
    out
}

/// 解析被控端回传的「解除控制后自动熄屏」状态。
pub fn decode_sleep_on_disconnect_state(bytes: &[u8]) -> Option<bool> {
    let [flag] = bytes.strip_prefix(SLEEP_END_STATE_MAGIC.as_slice())? else {
        return None;
    };
    Some(*flag != 0)
}

/// 被控端向控制端同步采集状态错误（空字符串表示采集恢复正常）。
pub fn encode_capture_error(message: &str) -> Vec<u8> {
    let mut out = CAPTURE_ERR_MAGIC.to_vec();
    let trimmed: String = message.chars().take(240).collect();
    out.extend_from_slice(trimmed.as_bytes());
    out
}

/// 解析被控端回传的屏幕采集错误（空字符串表示清除错误）。
pub fn decode_capture_error(bytes: &[u8]) -> Option<String> {
    let rest = bytes.strip_prefix(CAPTURE_ERR_MAGIC.as_slice())?;
    std::str::from_utf8(rest).ok().map(str::to_owned)
}

/// 轻量延迟探测请求。
pub fn encode_ping(ts_ms: u64) -> Vec<u8> {
    let mut out = PING_MAGIC.to_vec();
    out.extend_from_slice(&ts_ms.to_be_bytes());
    out
}

/// 轻量延迟探测回复。
pub fn encode_pong(ts_ms: u64) -> Vec<u8> {
    let mut out = PONG_MAGIC.to_vec();
    out.extend_from_slice(&ts_ms.to_be_bytes());
    out
}

/// 解析延迟探测回复。
pub fn decode_pong(bytes: &[u8]) -> Option<u64> {
    decode_u64(bytes, PONG_MAGIC)
}

/// 观看端请求关键帧（例如解码出错或切入远程画面时）。
pub fn encode_keyframe_request() -> Vec<u8> {
    KEY_MAGIC.to_vec()
}

/// H.264 视频包。
pub fn encode_h264(width: u32, height: u32, keyframe: bool, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(13 + data.len());
    out.extend_from_slice(H264_MAGIC);
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.push(u8::from(keyframe));
    out.extend_from_slice(data);
    out
}

/// 解析 H.264 视频包：(宽, 高, 是否关键帧, Annex B)。
pub fn decode_h264(packet: &[u8]) -> Option<(u32, u32, bool, &[u8])> {
    let rest = packet.strip_prefix(H264_MAGIC.as_slice())?;
    if rest.len() < 9 {
        return None;
    }
    let w = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
    let h = u32::from_be_bytes([rest[4], rest[5], rest[6], rest[7]]);
    Some((w, h, rest[8] & 1 == 1, &rest[9..]))
}

#[derive(Default)]
struct Controls {
    stop: AtomicBool,
    paused: AtomicBool,
    selected: AtomicU32,
    caps: AtomicU32,
    quality: AtomicU32,
    max_width: AtomicU32,
    target_fps: AtomicU32,
    max_bitrate_kbps: AtomicU32,
    keyframe: AtomicBool,
    wake_mu: Mutex<()>,
    wake_cv: Condvar,
}

impl Controls {
    fn notify(&self) {
        let _guard = self.wake_mu.lock().unwrap_or_else(PoisonError::into_inner);
        self.wake_cv.notify_all();
    }

    fn wait_timeout(&self, dur: Duration) {
        let guard = self.wake_mu.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = self.wake_cv.wait_timeout(guard, dur);
    }
}

/// 正在推送的画面流。丢弃即停止采集与编码线程。
pub struct ScreenVideoStream {
    link: Arc<Link>,
    controls: Arc<Controls>,
    displays: Vec<u32>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for ScreenVideoStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenVideoStream")
            .field("displays", &self.displays)
            .field("paused", &self.controls.paused.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl ViewStream for ScreenVideoStream {
    fn on_data(&mut self, payload: &[u8]) {
        if let Some(d) = decode_select(payload) {
            if self.displays.contains(&d) {
                self.controls.selected.store(d, Ordering::SeqCst);
                self.controls.notify();
            }
        } else if let Some(paused) = decode_pause(payload) {
            let was = self.controls.paused.swap(paused, Ordering::SeqCst);
            if was && !paused {
                self.controls.keyframe.store(true, Ordering::SeqCst);
                self.controls.notify();
            }
        } else if let Some(caps) = decode_u32(payload, CAPS_MAGIC) {
            self.controls.caps.store(caps, Ordering::SeqCst);
        } else if let Some(q) = decode_u32(payload, QUALITY_MAGIC) {
            self.controls.quality.store(q, Ordering::SeqCst);
        } else if let Some((mw, fps, kbps)) = decode_stream_config(payload) {
            self.controls.max_width.store(mw, Ordering::SeqCst);
            self.controls.target_fps.store(fps, Ordering::SeqCst);
            self.controls.max_bitrate_kbps.store(kbps, Ordering::SeqCst);
            self.controls.keyframe.store(true, Ordering::SeqCst);
            self.controls.notify();
        } else if let Some(ts) = decode_u64(payload, PING_MAGIC) {
            let _ = self.link.send(ChannelKind::Data, encode_pong(ts));
        } else if payload == KEY_MAGIC.as_slice() {
            self.controls.keyframe.store(true, Ordering::SeqCst);
            self.controls.notify();
        }
    }
}

impl Drop for ScreenVideoStream {
    fn drop(&mut self) {
        self.controls.stop.store(true, Ordering::SeqCst);
        self.controls.notify();
        if let Some(t) = self.thread.take() {
            crate::agent::join_bounded(t, Duration::from_millis(300));
        }
    }
}

/// 启动屏幕推流；`start_paused = true` 用于软件 KVM 按需推流，在收到 `encode_pause(false)` 前零资源占用。
pub fn start_stream(
    link: Arc<Link>,
    displays: &[Screen],
    media: Media,
    start_paused: bool,
) -> Result<Box<dyn ViewStream>, String> {
    let first = displays
        .iter()
        .find(|s| s.primary)
        .or_else(|| displays.first())
        .map(|s| s.id)
        .ok_or("没有可共享的显示器")?;
    let controls = Arc::new(Controls {
        paused: AtomicBool::new(start_paused),
        selected: AtomicU32::new(first),
        caps: AtomicU32::new(CAP_TILES),
        quality: AtomicU32::new(QualityMode::Smart as u32),
        ..Controls::default()
    });
    let c = controls.clone();
    let link_for_thread = link.clone();
    let thread = thread::Builder::new()
        .name(if start_paused {
            "rf-kvm-video".to_owned()
        } else {
            "rf-desktop-stream".to_owned()
        })
        .spawn(move || run(&link_for_thread, &c, &media))
        .map_err(|e| e.to_string())?;
    Ok(Box::new(ScreenVideoStream {
        link,
        controls,
        displays: displays.iter().map(|s| s.id).collect(),
        thread: Some(thread),
    }))
}

/// 桌面场景高清 H.264 目标码率：1080p60 约 10.4 Mbps、2560×1600@60 约 20.5 Mbps，确保代码与细小文字锐利。
fn bitrate(width: u32, height: u32) -> u32 {
    (u64::from(width) * u64::from(height) * u64::from(FPS) / 12).clamp(2_000_000, 24_000_000) as u32
}

struct H264State {
    encoder: Box<dyn VideoEncoder>,
    size: (u32, u32),
    quality: QualityMode,
    fps: u32,
    rate_cap: u32,
    estimator: BitrateEstimator,
    window_start: Instant,
    sent_frames: u32,
    congested_frames: u32,
    consecutive_empty: u32,
}

fn run(link: &Link, controls: &Controls, media: &Media) {
    let path = link.path_kind();
    let git_mode = path == PathKind::Git;
    let relay_mode = path == PathKind::Relay;
    let max_width = match path {
        PathKind::Git => GIT_MAX_WIDTH,
        PathKind::Relay => MAX_WIDTH_RELAY,
        PathKind::Direct | PathKind::P2p => MAX_WIDTH_LAN,
    };
    let packet_limit = match path {
        PathKind::Git => 36 * 1024,
        PathKind::Relay => PACKET_RELAY,
        PathKind::Direct | PathKind::P2p => PACKET_LAN,
    };
    let mut tiles = TileEncoder::new();
    let mut h264: Option<H264State> = None;
    let mut h264_failed = false;
    let mut current: Option<(u32, u32, Box<dyn ScreenStream>)> = None;
    let mut last_frame: Option<ScreenFrame> = None;
    let mut paused_since: Option<Instant> = None;
    let mut last_git_send = Instant::now()
        .checked_sub(GIT_FRAME_INTERVAL)
        .unwrap_or_else(Instant::now);
    let mut last_heavy_motion = Instant::now();
    let mut retry_at = Instant::now();
    let mut last_capture_err: Option<String> = None;
    #[cfg(target_os = "android")]
    let mut auto_prompted_capture = false;
    let mut pending = false;
    let mut need_key = true;
    while !controls.stop.load(Ordering::SeqCst) && !link.is_closed() {
        if controls.paused.load(Ordering::SeqCst) {
            let since = *paused_since.get_or_insert_with(Instant::now);
            // 暂停期间立刻停止发包；若此前已开启采集，保留热备窗口以实现越边切屏 0ms 瞬出画面，超时释放内存。
            if current.is_some() {
                if since.elapsed() >= PAUSE_WARM_TTL {
                    current = None;
                    last_frame = None;
                    h264 = None;
                    tiles.release_memory();
                } else {
                    let remain = PAUSE_WARM_TTL.saturating_sub(since.elapsed());
                    controls.wait_timeout(remain.min(POLL_COLD_PAUSED));
                }
            } else {
                // 冷暂停（例如 KVM 本地直控模式）：依赖 Condvar 亚毫秒级即时唤醒，平时近零 CPU 唤醒。
                controls.wait_timeout(POLL_COLD_PAUSED);
            }
            continue;
        }
        if paused_since.take().is_some() {
            // 从暂停恢复：强制发送完整关键帧/首帧，保证切屏瞬间立即可见。
            need_key = true;
            tiles.reset();
            pending = last_frame.is_some();
        }
        let want = controls.selected.load(Ordering::SeqCst);
        let quality = QualityMode::from_wire(controls.quality.load(Ordering::SeqCst));
        let req_width = controls.max_width.load(Ordering::SeqCst);
        let req_fps = controls.target_fps.load(Ordering::SeqCst);
        let req_kbps = controls.max_bitrate_kbps.load(Ordering::SeqCst);
        let effective_fps = if req_fps == 0 {
            FPS
        } else {
            req_fps.clamp(15, 120)
        };
        let want_width = if req_width > 0 && !git_mode {
            req_width.clamp(640, 3840)
        } else if quality == QualityMode::Fast {
            max_width.min(MAX_WIDTH_RELAY)
        } else {
            max_width
        };
        if current
            .as_ref()
            .is_none_or(|(d, w, _)| *d != want || *w != want_width)
            && Instant::now() >= retry_at
        {
            current = None;
            last_frame = None;
            match (media.capture)(want, want_width) {
                Ok(s) => {
                    current = Some((want, want_width, s));
                    tiles.reset();
                    need_key = true;
                    #[cfg(target_os = "android")]
                    {
                        auto_prompted_capture = false;
                    }
                    if last_capture_err.take().is_some() {
                        let _ = link.send(ChannelKind::Data, encode_capture_error(""));
                    }
                }
                Err(e) => {
                    #[cfg(target_os = "android")]
                    let retry_delay = if matches!(
                        e,
                        PlatformError::PermissionDenied(Permission::ScreenCapture)
                    ) {
                        if !auto_prompted_capture {
                            auto_prompted_capture = true;
                            let _ = rf_platform::platform_backend()
                                .request_permission(Permission::ScreenCapture);
                        }
                        Duration::from_millis(500)
                    } else {
                        Duration::from_millis(800)
                    };
                    #[cfg(not(target_os = "android"))]
                    let retry_delay = Duration::from_secs(1);

                    let msg = match e {
                        PlatformError::PermissionDenied(Permission::ScreenCapture) => {
                            #[cfg(target_os = "android")]
                            {
                                "等待手机 / Quest 授权投屏：已在对方设备弹出确认框，请点击「立即开始」允许共享屏幕（或在对端「设置 → 常规」点击「授权屏幕共享」）"
                                    .to_owned()
                            }
                            #[cfg(target_os = "linux")]
                            {
                                "被控端缺少「屏幕共享」权限：请在 Linux 桌面弹出的系统屏幕共享授权框中允许 RustFlows"
                                    .to_owned()
                            }
                            #[cfg(not(any(target_os = "android", target_os = "linux")))]
                            {
                                "被控端缺少「屏幕录制」权限：请在被控端「系统设置 → 隐私与安全性 → 录屏与系统录音」中勾选 RustFlows 并重启"
                                    .to_owned()
                            }
                        }
                        other => format!("被控端屏幕采集失败：{other}"),
                    };
                    if last_capture_err.as_deref() != Some(msg.as_str()) {
                        let _ = link.send(ChannelKind::Data, encode_capture_error(&msg));
                        last_capture_err = Some(msg);
                    }
                    retry_at = Instant::now() + retry_delay;
                }
            }
        }
        if let Some((_, _, s)) = &mut current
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
        let caps = controls.caps.load(Ordering::SeqCst);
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
                    if let Some(state) = &mut h264 {
                        state.congested_frames = state.congested_frames.saturating_add(1);
                    }
                    thread::sleep(POLL_BACKLOG);
                    continue;
                }
                if h264.as_ref().is_none_or(|s| {
                    s.size != (f.width, f.height)
                        || s.quality != quality
                        || s.fps != effective_fps
                        || s.rate_cap != req_kbps
                }) {
                    h264 = None;
                    // 走硬件 H.264 时不再需要 8MB+ 的软件图块参考帧，立即归还内存。
                    tiles.release_memory();
                    if let Some(make) = &media.encoder {
                        let base_rate = if req_kbps > 0 {
                            req_kbps.saturating_mul(1_000).clamp(1_000_000, 50_000_000)
                        } else {
                            match path {
                                PathKind::Relay => (bitrate(f.width, f.height) / 2).max(1_500_000),
                                _ => bitrate(f.width, f.height),
                            }
                        };
                        let rate = match quality {
                            QualityMode::Fast if req_kbps == 0 => (base_rate / 2).max(1_000_000),
                            _ => base_rate,
                        };
                        match make(f.width, f.height, effective_fps, rate) {
                            Ok(encoder) => {
                                let est = BitrateEstimator::new(BitrateConfig {
                                    min_bps: (rate / 4).max(500_000),
                                    max_bps: rate,
                                    initial_bps: rate,
                                    increase_bps: (rate / 10).max(250_000),
                                    decrease_percent: 25,
                                    decrease_after: 1,
                                    loss_high_ppm: 60_000,
                                    loss_low_ppm: 10_000,
                                    target_rtt_ms: 120,
                                    good_samples_to_increase: 3,
                                });
                                h264 = Some(H264State {
                                    encoder,
                                    size: (f.width, f.height),
                                    quality,
                                    fps: effective_fps,
                                    rate_cap: req_kbps,
                                    estimator: est,
                                    window_start: Instant::now(),
                                    sent_frames: 0,
                                    congested_frames: 0,
                                    consecutive_empty: 0,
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
                            state.consecutive_empty = 0;
                            let packet = encode_h264(f.width, f.height, e.keyframe, &e.data);
                            if link.send(ChannelKind::Video, packet).is_ok() {
                                state.sent_frames = state.sent_frames.saturating_add(1);
                                if e.keyframe {
                                    need_key = false;
                                }
                            } else {
                                state.congested_frames = state.congested_frames.saturating_add(1);
                                need_key = true;
                            }
                        }
                        Ok(None) => {
                            state.consecutive_empty = state.consecutive_empty.saturating_add(1);
                            if state.consecutive_empty >= 30 {
                                h264 = None;
                                h264_failed = true;
                                tiles.reset();
                                continue;
                            }
                        }
                        Err(_) => {
                            h264 = None;
                            h264_failed = true;
                            tiles.reset();
                            continue;
                        }
                    }
                    if let Some(state) = &mut h264
                        && state.window_start.elapsed() >= Duration::from_secs(1)
                    {
                        let total = state.sent_frames.saturating_add(state.congested_frames);
                        if total > 0 {
                            let loss_ppm = (u64::from(state.congested_frames) * 1_000_000
                                / u64::from(total)) as u32;
                            let upd = state
                                .estimator
                                .on_sample(CongestionSample::clamped(loss_ppm, 40));
                            if upd.changed() {
                                state.encoder.set_bitrate(upd.target_bps);
                            }
                        }
                        state.window_start = Instant::now();
                        state.sent_frames = 0;
                        state.congested_frames = 0;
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
                        QualityMode::Smart => TileMode::Smart {
                            quality: if relay_mode { 84 } else { 90 },
                        },
                        QualityMode::Lossless => TileMode::Lossless,
                        QualityMode::Fast => TileMode::Fast {
                            quality: if relay_mode { 68 } else { 74 },
                        },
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
                // 只有大面积有损运动（如整屏滚动/切换）才推迟无损锐化；
                // 移动鼠标或打字等局部无损更新绝不阻断背景渐进无损锐化，确保文字在 ~250ms 内恢复 100% 原画。
                if stats.jpeg_sent > 0 || stats.changed > 24 {
                    last_heavy_motion = Instant::now();
                }
                if git_mode {
                    last_git_send = Instant::now();
                }
                pending = stats.backlogged;
            }
        }
        if !pending
            && !want_h264
            && !git_mode
            && supports_v2
            && quality == QualityMode::Smart
            && tiles.has_lossy_tiles()
            && last_heavy_motion.elapsed() >= REFINE_AFTER
            && link.bulk_backlog() == 0
            && let Some(f) = &last_frame
        {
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
        let idle_sleep = if effective_fps > 60 {
            Duration::from_millis(2)
        } else if effective_fps <= 30 {
            Duration::from_millis(12)
        } else {
            POLL_IDLE
        };
        thread::sleep(if pending { POLL_BACKLOG } else { idle_sleep });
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
        assert_eq!(decode_pause(&encode_pause(true)), Some(true));
        assert_eq!(decode_pause(&encode_pause(false)), Some(false));
        assert_eq!(decode_pause(b"RFDPSE"), None);
        assert_eq!(decode_privacy_set(&encode_privacy_set(true)), Some(true));
        assert_eq!(decode_privacy_set(&encode_privacy_set(false)), Some(false));
        assert_eq!(
            decode_privacy_set_request(&encode_privacy_set(true)),
            Some(PrivacyRequest::SessionOn)
        );
        assert_eq!(
            decode_privacy_set_request(&encode_privacy_set(false)),
            Some(PrivacyRequest::Off)
        );
        assert_eq!(
            decode_privacy_set_request(&encode_privacy_set_persistent(true)),
            Some(PrivacyRequest::PersistentOn)
        );
        assert_eq!(
            decode_privacy_set_request(&encode_privacy_set_persistent(false)),
            Some(PrivacyRequest::Off)
        );
        // 旧版客户端按非零解码持久开启帧时仍识别为 true，保证前后兼容。
        assert_eq!(
            decode_privacy_set(&encode_privacy_set_persistent(true)),
            Some(true)
        );
        assert_eq!(
            decode_privacy_state(&encode_privacy_state(true, true)),
            Some((true, true))
        );
        assert_eq!(
            decode_privacy_state(&encode_privacy_state(false, false)),
            Some((false, false))
        );
        assert_eq!(
            decode_sleep_on_disconnect_set(&encode_sleep_on_disconnect_set(true)),
            Some(true)
        );
        assert_eq!(
            decode_sleep_on_disconnect_state(&encode_sleep_on_disconnect_state(true)),
            Some(true)
        );
        assert_eq!(
            decode_u32(&encode_caps(CAP_TILES | CAP_H264 | CAP_TILES_V2), CAPS_MAGIC),
            Some(7)
        );
        assert_eq!(
            decode_u32(&encode_quality(QualityMode::Fast), QUALITY_MAGIC),
            Some(2)
        );
        assert_eq!(
            decode_stream_config(&encode_stream_config(2560, 90, 24_000)),
            Some((2560, 90, 24_000))
        );
        assert_eq!(decode_stream_config(b"RFDCFG\x00"), None);
        assert_eq!(decode_pong(&encode_pong(123_456)), Some(123_456));
        let p = encode_h264(1280, 800, true, &[0, 0, 0, 1, 0x65]);
        assert_eq!(
            decode_h264(&p),
            Some((1280, 800, true, &[0, 0, 0, 1, 0x65][..]))
        );
        assert_eq!(decode_h264(b"RFH1\x00"), None);
        assert_eq!(bitrate(1920, 1080), 10_368_000);
        assert_eq!(bitrate(2560, 1600), 20_480_000);
        assert_eq!(bitrate(100, 100), 2_000_000);
    }

    #[test]
    fn stalled_h264_encoder_falls_back_to_tiles() {
        use rf_link::{Identity, LinkEvent, Listener, connect};
        use rf_platform::EncodedVideo;

        struct ConstStream(u32);
        impl ScreenStream for ConstStream {
            fn latest(&mut self) -> Option<ScreenFrame> {
                self.0 = self.0.wrapping_add(1);
                let mut data = vec![0x80u8; 64 * 64 * 4];
                data[0] = (self.0 & 0xFF) as u8;
                Some(ScreenFrame {
                    width: 64,
                    height: 64,
                    stride: 64 * 4,
                    data,
                })
            }
        }

        #[derive(Debug)]
        struct StalledEncoder;
        impl VideoEncoder for StalledEncoder {
            fn encode(
                &mut self,
                _frame: &ScreenFrame,
                _force_keyframe: bool,
            ) -> Result<Option<EncodedVideo>, PlatformError> {
                Ok(None)
            }
            fn set_bitrate(&mut self, _bitrate: u32) {}
        }

        let sid = Identity::generate().unwrap();
        let cid = Identity::generate().unwrap();
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), &sid).unwrap();
        let addr = listener.local_addr().unwrap();
        let exp = sid.fingerprint();
        let h = std::thread::spawn(move || listener.accept(None).unwrap());
        let client = connect(&addr.to_string(), &cid, Some(exp), None).unwrap();
        let server = Arc::new(h.join().unwrap());

        let media = Media {
            capture: Arc::new(|_, _| Ok(Box::new(ConstStream(0)))),
            encoder: Some(Arc::new(|_, _, _, _| Ok(Box::new(StalledEncoder)))),
            decoder: None,
        };
        let screens = vec![Screen {
            id: 1,
            x: 0.0,
            y: 0.0,
            w: 64.0,
            h: 64.0,
            primary: true,
        }];
        let mut stream = start_stream(server, &screens, media, false).unwrap();
        stream.on_data(&encode_caps(CAP_TILES | CAP_TILES_V2 | CAP_H264));

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got_tiles = false;
        while Instant::now() < deadline {
            if let Some(LinkEvent::Frame {
                kind: ChannelKind::Video,
                payload,
            }) = client.recv_timeout(Duration::from_millis(50))
                && (payload.starts_with(b"RFT1") || payload.starts_with(b"RFT2"))
            {
                got_tiles = true;
                break;
            }
        }
        drop(stream);
        assert!(
            got_tiles,
            "stalled H.264 encoder returning Ok(None) must fall back to RFT1/RFT2 tiles"
        );
    }
}
