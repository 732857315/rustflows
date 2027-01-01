//! 共享屏幕推流引擎：供远程桌面插件与软件 KVM「远程无缝切屏模式」共用。
//!
//! - 观看端在会话开始时告知能解码的格式（[`encode_caps`]）。双方都支持 H.264 时用硬件 H.264（60 FPS）；
//! - 图块编码支持 `RFT2` 智能混合模式（文字/少量变动无损 LZ4 + 大面积运动快速 JPEG + 静止自动无损锐化），
//!   并完全向后兼容仅支持 `RFT1` 的旧版客户端；
//! - 支持按需暂停与恢复（[`encode_pause`]）：
//!   - 初始处于暂停状态（`start_paused = true`）时不打开屏幕采集，零 CPU / 零带宽，且不触发系统录屏权限弹窗；
//!   - 切回本机暂停后立刻停止编码与发包，但对已打开的采集流保留 15 秒热保活，再次越边时首帧毫秒级恢复，
//!     静置超过 15 秒自动关闭采集省电。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_codec::rft3::{FrameContentProfile, Rft3Encoder, TileContentClass, classify_tile_content};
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
/// Git 密文兜底通道下的基础与上限帧发送间隔（无积压且延迟可控时不再硬锁 1 FPS，拥塞时自动退避）。
const GIT_FRAME_INTERVAL_MIN: Duration = Duration::from_millis(250);
const GIT_FRAME_INTERVAL_MID: Duration = Duration::from_millis(500);
const GIT_FRAME_INTERVAL_MAX: Duration = Duration::from_millis(1000);
/// 尚未收到观看端实测 RTT 反馈时的默认估计值（毫秒）。
const DEFAULT_UNMEASURED_RTT_MS: u32 = 40;

/// 根据实测 RTT 与发送队列积压计算 Git 兜底通道的自适应帧间隔（避免硬锁 1 FPS 又防止评论风暴）。
pub(crate) fn git_frame_interval(rtt_ms: u32, backlog: usize) -> Duration {
    if backlog > 0 || rtt_ms >= 900 {
        GIT_FRAME_INTERVAL_MAX
    } else if rtt_ms >= 350 {
        GIT_FRAME_INTERVAL_MID
    } else {
        GIT_FRAME_INTERVAL_MIN
    }
}

/// 同一待发送帧的拥塞去重记账器：
/// 避免单帧等待发送队列腾空时每 2ms 循环重复累计 `congested_frames` 导致误判 99% 丢包、码率骤降到底。
#[derive(Debug, Default)]
pub(crate) struct CongestionAccounting {
    sent_frames: u32,
    congested_frames: u32,
    pending_congested_counted: bool,
}

impl CongestionAccounting {
    /// 新采集帧到达：若覆盖了尚未发出的旧帧且旧帧尚未计入拥塞，仅计 1 次；随后重置新帧标记。
    pub(crate) fn on_new_capture(&mut self, replaced_unsent_pending: bool) {
        if replaced_unsent_pending && !self.pending_congested_counted {
            self.congested_frames = self.congested_frames.saturating_add(1);
        }
        self.pending_congested_counted = false;
    }

    /// 发送队列达到 `MAX_BACKLOG` 时调用：同一待发帧无论等待多少轮 2ms 轮询，最多只记 1 次拥塞。
    pub(crate) fn on_backlog_wait(&mut self) {
        if !self.pending_congested_counted {
            self.congested_frames = self.congested_frames.saturating_add(1);
            self.pending_congested_counted = true;
        }
    }

    /// 一帧发送成功。
    pub(crate) fn on_sent(&mut self) {
        self.sent_frames = self.sent_frames.saturating_add(1);
        self.pending_congested_counted = false;
    }

    /// 底层发送返回失败。
    pub(crate) fn on_send_failed(&mut self) {
        if !self.pending_congested_counted {
            self.congested_frames = self.congested_frames.saturating_add(1);
            self.pending_congested_counted = true;
        }
    }

    /// 结算本窗口丢包/拥塞率（ppm）并清零窗口计数（保留当前待发帧的去重状态）。
    pub(crate) fn finish_window_loss_ppm(&mut self) -> Option<u32> {
        let total = self.sent_frames.saturating_add(self.congested_frames);
        let out = if total > 0 {
            Some((u64::from(self.congested_frames) * 1_000_000 / u64::from(total)) as u32)
        } else {
            None
        };
        self.sent_frames = 0;
        self.congested_frames = 0;
        out
    }
}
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
/// 观看端能解码 `RFT3` 新一代差值/CopyRect/内容哈希缓存/稀疏脏区交错编码。
pub const CAP_TILES_V3: u32 = 1 << 3;

/// 内容自适应混合流选择结果（`RFT3` 图块无损优先 vs 低延迟硬件 `H.264`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamCodecChoice {
    /// 走 `RFT3` / `RFT2` 分块路径（IDE/终端/文档文字严格无损、滚动 CopyRect、切窗哈希缓存复用）。
    RftTiles,
    /// 走低延迟硬件 H.264 视频流（持续大面积视频/游戏高动态画面）。
    H264,
}

/// 迟滞阻尼的自动混合编码控制器：
/// - `QualityMode::Lossless`：始终分块无损；
/// - `QualityMode::Fast`：可用时优先 H.264；
/// - `QualityMode::Smart`（自动模式，仅在支持 `RFT3` 时启用混合自适应）：
///   绝不全程 H.264 绕开分块；仅在连续多帧出现大面积高熵视频/游戏动态（且非文字滚动）时切入 H.264，
///   画面回归静态/文字/IDE/滚动并满足驻留冷却期后切回 `RFT3` 无损锐利画面，杜绝反复抖动切换。
#[derive(Debug)]
pub struct HybridStreamController {
    active: StreamCodecChoice,
    enter_h264_streak: u32,
    exit_h264_streak: u32,
    switched_at: Option<Instant>,
}

impl Default for HybridStreamController {
    fn default() -> Self {
        Self::new()
    }
}

impl HybridStreamController {
    pub const ENTER_H264_FRAMES: u32 = 6;
    pub const EXIT_H264_FRAMES: u32 = 12;
    pub const MIN_H264_DWELL: Duration = Duration::from_millis(1_500);

    pub fn new() -> Self {
        Self {
            active: StreamCodecChoice::RftTiles,
            enter_h264_streak: 0,
            exit_h264_streak: 0,
            switched_at: None,
        }
    }

    pub fn active(&self) -> StreamCodecChoice {
        self.active
    }

    pub fn decide(
        &mut self,
        quality: QualityMode,
        h264_available: bool,
        supports_v3: bool,
        git_mode: bool,
        profile: FrameContentProfile,
        now: Instant,
    ) -> StreamCodecChoice {
        if git_mode || !h264_available || quality == QualityMode::Lossless {
            self.active = StreamCodecChoice::RftTiles;
            self.enter_h264_streak = 0;
            self.exit_h264_streak = 0;
            return self.active;
        }
        // 兼容旧端（不支持 RFT3）或用户显式选择极速模式：沿用硬件 H.264 优先策略。
        if !supports_v3 || quality == QualityMode::Fast {
            self.active = StreamCodecChoice::H264;
            return self.active;
        }

        let is_video_game_motion = !profile.scroll_detected
            && profile.changed_ratio >= 0.35
            && profile.photo_ratio >= 0.55;
        let is_text_or_calm =
            profile.scroll_detected || profile.changed_ratio < 0.15 || profile.text_ratio >= 0.60;

        match self.active {
            StreamCodecChoice::RftTiles => {
                if is_video_game_motion {
                    self.enter_h264_streak = self.enter_h264_streak.saturating_add(1);
                    if self.enter_h264_streak >= Self::ENTER_H264_FRAMES {
                        self.active = StreamCodecChoice::H264;
                        self.enter_h264_streak = 0;
                        self.exit_h264_streak = 0;
                        self.switched_at = Some(now);
                    }
                } else {
                    self.enter_h264_streak = 0;
                }
            }
            StreamCodecChoice::H264 => {
                if is_text_or_calm {
                    self.exit_h264_streak = self.exit_h264_streak.saturating_add(1);
                    let dwelled = self
                        .switched_at
                        .is_none_or(|t| now.saturating_duration_since(t) >= Self::MIN_H264_DWELL);
                    if self.exit_h264_streak >= Self::EXIT_H264_FRAMES && dwelled {
                        self.active = StreamCodecChoice::RftTiles;
                        self.enter_h264_streak = 0;
                        self.exit_h264_streak = 0;
                        self.switched_at = Some(now);
                    }
                } else {
                    self.exit_h264_streak = 0;
                }
            }
        }
        self.active
    }
}

/// 在 H.264 期间低开销抽样评估帧变化与内容类型（仅抽样 8×6 网格，1080p 下 <0.15ms，不读取窗口标题），
/// 以便视频停止或切回代码/终端/文档时自动切回 `RFT3` 无损图块。
fn quick_sample_profile(prev: Option<&ScreenFrame>, curr: &ScreenFrame) -> FrameContentProfile {
    let w = curr.width as usize;
    let h = curr.height as usize;
    if w < 64 || h < 64 {
        return FrameContentProfile::default();
    }
    let gx = 8usize;
    let gy = 6usize;
    let mut changed = 0u32;
    let mut photo = 0u32;
    let mut text = 0u32;
    let mut total = 0u32;
    let mut scratch = Vec::with_capacity(64 * 64 * 4);
    for iy in 0..gy {
        let y0 = ((iy * (h - 64)) / (gy - 1).max(1)).min(h - 64);
        for ix in 0..gx {
            let x0 = ((ix * (w - 64)) / (gx - 1).max(1)).min(w - 64);
            total += 1;
            let mut diff = true;
            if let Some(p) = prev
                && p.width == curr.width
                && p.height == curr.height
            {
                diff = false;
                for r in (0..64).step_by(4) {
                    let cs = (y0 + r) * curr.stride + x0 * 4;
                    let ps = (y0 + r) * p.stride + x0 * 4;
                    if curr.data[cs..cs + 64 * 4] != p.data[ps..ps + 64 * 4] {
                        diff = true;
                        break;
                    }
                }
            }
            if diff {
                changed += 1;
                scratch.clear();
                for r in 0..64 {
                    let cs = (y0 + r) * curr.stride + x0 * 4;
                    scratch.extend_from_slice(&curr.data[cs..cs + 64 * 4]);
                }
                match classify_tile_content(&scratch, 64, 64) {
                    TileContentClass::Photographic => photo += 1,
                    TileContentClass::Solid(_) | TileContentClass::TextUi => text += 1,
                }
            }
        }
    }
    let cls_total = (photo + text).max(1) as f32;
    FrameContentProfile {
        changed_ratio: (changed as f32) / (total.max(1) as f32),
        photo_ratio: (photo as f32) / cls_total,
        text_ratio: (text as f32) / cls_total,
        scroll_detected: false,
    }
}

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
const RTT_MAGIC: &[u8; 6] = b"RFDRTT";
const TILE_ACK_MAGIC: &[u8; 6] = b"RFDTAC";
const TILE_MISS_MAGIC: &[u8; 6] = b"RFDMRQ";
const FOCUS_HINT_MAGIC: &[u8; 6] = b"RFDFOC";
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

/// 观看端将实测 RTT（毫秒）反馈给推流端，替代固定写死的 40ms 用于码率自适应与 Git 节流。
pub fn encode_rtt_report(rtt_ms: u32) -> Vec<u8> {
    let mut out = RTT_MAGIC.to_vec();
    out.extend_from_slice(&rtt_ms.to_be_bytes());
    out
}

/// 解析观看端回传的实测 RTT（毫秒）。
pub fn decode_rtt_report(bytes: &[u8]) -> Option<u32> {
    decode_u32(bytes, RTT_MAGIC)
}

/// 观看端确认已收到并应用 `(cache_epoch, frame_seq)` 的 `RFT3` 缓存写入。
pub fn encode_tile_ack(epoch: u16, frame_seq: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    out.extend_from_slice(TILE_ACK_MAGIC);
    out.extend_from_slice(&epoch.to_be_bytes());
    out.extend_from_slice(&frame_seq.to_be_bytes());
    out
}

/// 解析观看端的 `RFT3` 缓存确认 `(cache_epoch, frame_seq)`。
pub fn decode_tile_ack(bytes: &[u8]) -> Option<(u16, u32)> {
    let rest = bytes.strip_prefix(TILE_ACK_MAGIC.as_slice())?;
    if rest.len() != 6 {
        return None;
    }
    let epoch = u16::from_be_bytes([rest[0], rest[1]]);
    let seq = u32::from_be_bytes([rest[2], rest[3], rest[4], rest[5]]);
    Some((epoch, seq))
}

/// 观看端上报 `RFT3` 局部缓存未命中或基准错位的图块坐标列表（最多 32 块，触发局部无损补发）。
pub fn encode_tile_miss(epoch: u16, coords: &[(u16, u16)]) -> Vec<u8> {
    let n = coords.len().min(32);
    let mut out = Vec::with_capacity(10 + n * 4);
    out.extend_from_slice(TILE_MISS_MAGIC);
    out.extend_from_slice(&epoch.to_be_bytes());
    out.extend_from_slice(&(n as u16).to_be_bytes());
    for &(tx, ty) in coords.iter().take(n) {
        out.extend_from_slice(&tx.to_be_bytes());
        out.extend_from_slice(&ty.to_be_bytes());
    }
    out
}

/// 解析观看端上报的 `RFT3` 局部未命中坐标 `(cache_epoch, coords)`。
pub fn decode_tile_miss(bytes: &[u8]) -> Option<(u16, Vec<(u16, u16)>)> {
    let rest = bytes.strip_prefix(TILE_MISS_MAGIC.as_slice())?;
    if rest.len() < 4 {
        return None;
    }
    let epoch = u16::from_be_bytes([rest[0], rest[1]]);
    let n = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
    if n > 64 || rest.len() != 4 + n * 4 {
        return None;
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let o = 4 + i * 4;
        let tx = u16::from_be_bytes([rest[o], rest[o + 1]]);
        let ty = u16::from_be_bytes([rest[o + 2], rest[o + 3]]);
        out.push((tx, ty));
    }
    Some((epoch, out))
}

/// 观看端向发送端同步当前光标/输入焦点归一化位置（`0..=65535`），用于优先刷新焦点邻域图块。
pub fn encode_focus_hint(nx: u16, ny: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(10);
    out.extend_from_slice(FOCUS_HINT_MAGIC);
    out.extend_from_slice(&nx.to_be_bytes());
    out.extend_from_slice(&ny.to_be_bytes());
    out
}

/// 解析观看端发来的输入焦点/光标归一化位置 `(nx, ny)`。
pub fn decode_focus_hint(bytes: &[u8]) -> Option<(u16, u16)> {
    let rest = bytes.strip_prefix(FOCUS_HINT_MAGIC.as_slice())?;
    if rest.len() != 4 {
        return None;
    }
    Some((
        u16::from_be_bytes([rest[0], rest[1]]),
        u16::from_be_bytes([rest[2], rest[3]]),
    ))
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
    measured_rtt_ms: AtomicU32,
    keyframe: AtomicBool,
    tile_feedback: Mutex<TileControlInbox>,
    wake_mu: Mutex<()>,
    wake_cv: Condvar,
}

#[derive(Default)]
struct TileControlInbox {
    acks: VecDeque<(u16, u32)>,
    misses: VecDeque<(u16, Vec<(u16, u16)>)>,
    focus: Option<(u16, u16)>,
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
            self.controls.notify();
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
        } else if let Some(rtt) = decode_rtt_report(payload) {
            self.controls
                .measured_rtt_ms
                .store(rtt.clamp(1, 5_000), Ordering::Relaxed);
        } else if let Some((epoch, seq)) = decode_tile_ack(payload) {
            let mut fb = self
                .controls
                .tile_feedback
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if fb.acks.len() >= 32 {
                fb.acks.pop_front();
            }
            fb.acks.push_back((epoch, seq));
        } else if let Some((epoch, coords)) = decode_tile_miss(payload) {
            let mut fb = self
                .controls
                .tile_feedback
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some((last_ep, last_coords)) = fb.misses.back_mut()
                && *last_ep == epoch
            {
                for c in coords {
                    if last_coords.len() < 4_096 && !last_coords.contains(&c) {
                        last_coords.push(c);
                    }
                }
            } else {
                if fb.misses.len() >= 16 {
                    fb.misses.pop_front();
                }
                fb.misses.push_back((epoch, coords));
            }
            drop(fb);
            self.controls.notify();
        } else if let Some((nx, ny)) = decode_focus_hint(payload) {
            let mut fb = self
                .controls
                .tile_feedback
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            fb.focus = Some((nx, ny));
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
    congestion: CongestionAccounting,
    consecutive_empty: u32,
}

impl H264State {
    fn maybe_adapt_bitrate(&mut self, controls: &Controls) {
        if self.window_start.elapsed() < Duration::from_secs(1) {
            return;
        }
        if let Some(loss_ppm) = self.congestion.finish_window_loss_ppm() {
            let raw_rtt = controls.measured_rtt_ms.load(Ordering::Relaxed);
            let rtt_ms = if raw_rtt > 0 {
                raw_rtt
            } else {
                DEFAULT_UNMEASURED_RTT_MS
            };
            let upd = self
                .estimator
                .on_sample(CongestionSample::clamped(loss_ppm, rtt_ms));
            if upd.changed() {
                self.encoder.set_bitrate(upd.target_bps);
            }
        }
        self.window_start = Instant::now();
    }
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
    let mut rft3 = Rft3Encoder::new();
    rft3.set_high_bandwidth(path == PathKind::Direct);
    let mut hybrid = HybridStreamController::new();
    let mut h264: Option<H264State> = None;
    let mut h264_failed = false;
    let mut h264_prev_sample: Option<ScreenFrame> = None;
    let mut current: Option<(u32, u32, Box<dyn ScreenStream>)> = None;
    let mut last_frame: Option<ScreenFrame> = None;
    let mut last_frame_sent_at = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let mut paused_since: Option<Instant> = None;
    let mut last_git_send = Instant::now()
        .checked_sub(GIT_FRAME_INTERVAL_MAX)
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
                    rft3.release_memory();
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
            rft3.reset();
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
                    rft3.reset();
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
        // 同步观看端发回的 RFT3 缓存 ACK、局部未命中补发请求与焦点光标位置。
        let mut had_miss_req = false;
        {
            let mut fb = controls
                .tile_feedback
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            while let Some((epoch, seq)) = fb.acks.pop_front() {
                rft3.on_tile_ack(epoch, seq);
            }
            while let Some((epoch, coords)) = fb.misses.pop_front() {
                rft3.on_tile_miss(epoch, &coords);
                had_miss_req = true;
            }
            if let Some((nx, ny)) = fb.focus.take() {
                rft3.set_focus_normalized(f64::from(nx) / 65535.0, f64::from(ny) / 65535.0);
            }
        }
        if had_miss_req && last_frame.is_some() {
            pending = true;
        }
        if let Some((_, _, s)) = &mut current
            && let Some(f) = s.latest()
        {
            let replaced = pending;
            if hybrid.active() == StreamCodecChoice::H264 {
                h264_prev_sample = last_frame.take();
            }
            last_frame = Some(f);
            pending = true;
            if let Some(state) = &mut h264 {
                state.congestion.on_new_capture(replaced);
            }
        }
        if controls.keyframe.swap(false, Ordering::SeqCst) {
            need_key = true;
            pending = last_frame.is_some();
            tiles.reset();
            rft3.reset();
        }
        let caps = controls.caps.load(Ordering::SeqCst);
        let supports_v3 = caps & CAP_TILES_V3 != 0;
        let supports_v2 = caps & CAP_TILES_V2 != 0;
        let h264_available =
            !git_mode && (caps & CAP_H264 != 0) && media.encoder.is_some() && !h264_failed;
        // 真正执行帧率节拍控制（遵循 effective_fps，防止 120Hz 采集无节制撑爆队列）。
        let frame_interval = Duration::from_nanos(1_000_000_000 / u64::from(effective_fps.clamp(1, 120)));
        if pending && !need_key && !had_miss_req && !git_mode {
            let elapsed = last_frame_sent_at.elapsed();
            if elapsed < frame_interval {
                controls.wait_timeout((frame_interval - elapsed).min(POLL_IDLE));
                continue;
            }
        }
        let profile_for_decision = if hybrid.active() == StreamCodecChoice::H264 {
            last_frame
                .as_ref()
                .map(|f| quick_sample_profile(h264_prev_sample.as_ref(), f))
                .unwrap_or_default()
        } else {
            rft3.last_profile()
        };
        let prev_choice = hybrid.active();
        let choice = hybrid.decide(
            quality,
            h264_available,
            supports_v3,
            git_mode,
            profile_for_decision,
            Instant::now(),
        );
        if prev_choice != choice {
            if choice == StreamCodecChoice::RftTiles {
                h264 = None;
                h264_prev_sample = None;
                rft3.reset();
                tiles.reset();
            } else {
                rft3.release_memory();
                tiles.release_memory();
                need_key = true;
            }
        }
        let want_h264 = choice == StreamCodecChoice::H264;

        if pending && let Some(f) = &last_frame {
            if git_mode {
                let raw_rtt = controls.measured_rtt_ms.load(Ordering::Relaxed);
                let rtt_ms = if raw_rtt > 0 {
                    raw_rtt
                } else {
                    DEFAULT_UNMEASURED_RTT_MS
                };
                let backlog = link.bulk_backlog();
                let interval = git_frame_interval(rtt_ms, backlog);
                if backlog > 0 || last_git_send.elapsed() < interval {
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }
            }
            if want_h264 {
                if link.bulk_backlog() >= MAX_BACKLOG {
                    if let Some(state) = &mut h264 {
                        state.congestion.on_backlog_wait();
                        state.maybe_adapt_bitrate(controls);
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
                                    congestion: CongestionAccounting::default(),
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
                                state.congestion.on_sent();
                                if e.keyframe {
                                    need_key = false;
                                }
                            } else {
                                state.congestion.on_send_failed();
                                need_key = true;
                            }
                        }
                        Ok(None) => {
                            state.consecutive_empty = state.consecutive_empty.saturating_add(1);
                            if state.consecutive_empty >= 30 {
                                h264 = None;
                                h264_failed = true;
                                tiles.reset();
                                rft3.reset();
                                continue;
                            }
                        }
                        Err(_) => {
                            h264 = None;
                            h264_failed = true;
                            tiles.reset();
                            rft3.reset();
                            continue;
                        }
                    }
                    if let Some(state) = &mut h264 {
                        state.maybe_adapt_bitrate(controls);
                    }
                    last_frame_sent_at = Instant::now();
                    pending = false;
                }
            } else {
                h264 = None;
                let tile_mode = if !supports_v2 && !supports_v3 {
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
                if supports_v3 {
                    let stats = rft3.encode(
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
                    if stats.jpeg_tiles > 0 || stats.changed_tiles > 24 {
                        last_heavy_motion = Instant::now();
                    }
                    if git_mode && stats.bytes > 0 {
                        last_git_send = Instant::now();
                    }
                    if stats.bytes > 0 {
                        last_frame_sent_at = Instant::now();
                    }
                    pending = stats.backlogged;
                } else {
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
                    if stats.bytes > 0 {
                        last_frame_sent_at = Instant::now();
                    }
                    pending = stats.backlogged;
                }
            }
        }
        if !pending
            && !want_h264
            && !git_mode
            && quality == QualityMode::Smart
            && last_heavy_motion.elapsed() >= REFINE_AFTER
            && link.bulk_backlog() == 0
            && let Some(f) = &last_frame
        {
            if supports_v3 && rft3.has_lossy() {
                let _ = rft3.refine_lossy(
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
            } else if !supports_v3 && supports_v2 && tiles.has_lossy_tiles() {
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
        }
        let idle_sleep = if effective_fps > 60 {
            Duration::from_millis(2)
        } else if effective_fps <= 30 {
            Duration::from_millis(12)
        } else {
            POLL_IDLE
        };
        controls.wait_timeout(if pending { POLL_BACKLOG } else { idle_sleep });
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

    #[test]
    fn congestion_accounting_deduplicates_backlog_and_controls_roundtrip() {
        let mut acc = CongestionAccounting::default();
        // 同一待发帧连续 50 次在 2ms 轮询中遇队列积压，只应记为 1 次拥塞，而非 50 次虚假丢包。
        for _ in 0..50 {
            acc.on_backlog_wait();
        }
        acc.on_sent();
        acc.on_sent();
        acc.on_sent();
        let ppm = acc.finish_window_loss_ppm().unwrap();
        // 1 congested / (3 sent + 1 congested) = 250_000 ppm (25%)，而非 50/53 ≈ 94.3%
        assert_eq!(ppm, 250_000);

        // Git 自适应帧间隔随 RTT 和积压伸缩（不再硬编码 1fps）。
        assert_eq!(git_frame_interval(80, 0), Duration::from_millis(250));
        assert_eq!(git_frame_interval(400, 0), Duration::from_millis(500));
        assert_eq!(git_frame_interval(600, 1), Duration::from_millis(1_000));

        // 新控制消息往返校验：RFDRTT / RFDTAC / RFDMRQ / RFDFOC。
        assert_eq!(decode_rtt_report(&encode_rtt_report(42)), Some(42));
        assert_eq!(decode_tile_ack(&encode_tile_ack(7, 1234)), Some((7, 1234)));
        assert_eq!(
            decode_tile_miss(&encode_tile_miss(7, &[(1, 2), (29, 16)])),
            Some((7, vec![(1, 2), (29, 16)]))
        );
        assert_eq!(
            decode_focus_hint(&encode_focus_hint(16_384, 49_152)),
            Some((16_384, 49_152))
        );
    }

    #[test]
    fn hybrid_stream_controller_protects_text_promotes_sustained_video_and_suppresses_flip_flop() {
        let mut ctrl = HybridStreamController::new();
        let t0 = Instant::now();
        let ide_profile = FrameContentProfile {
            changed_ratio: 0.08,
            photo_ratio: 0.0,
            text_ratio: 1.0,
            scroll_detected: false,
        };
        let scroll_profile = FrameContentProfile {
            changed_ratio: 0.90,
            photo_ratio: 0.10,
            text_ratio: 0.90,
            scroll_detected: true,
        };
        let video_profile = FrameContentProfile {
            changed_ratio: 0.65,
            photo_ratio: 0.85,
            text_ratio: 0.15,
            scroll_detected: false,
        };

        // 1. IDE 打字 / 整屏代码滚动在 Smart+RFT3 下绝不被 H.264 绕开。
        for i in 0..20 {
            let p = if i % 2 == 0 { ide_profile } else { scroll_profile };
            assert_eq!(
                ctrl.decide(QualityMode::Smart, true, true, false, p, t0),
                StreamCodecChoice::RftTiles
            );
        }

        // 2. 短暂 3 帧照片尖峰不触发切换（抑制抖动）。
        for _ in 0..3 {
            assert_eq!(
                ctrl.decide(QualityMode::Smart, true, true, false, video_profile, t0),
                StreamCodecChoice::RftTiles
            );
        }
        assert_eq!(
            ctrl.decide(QualityMode::Smart, true, true, false, ide_profile, t0),
            StreamCodecChoice::RftTiles
        );

        // 3. 持续视频/游戏动态达到 6 帧，升档到低延迟硬件 H.264。
        for i in 0..HybridStreamController::ENTER_H264_FRAMES {
            let choice = ctrl.decide(QualityMode::Smart, true, true, false, video_profile, t0);
            if i + 1 < HybridStreamController::ENTER_H264_FRAMES {
                assert_eq!(choice, StreamCodecChoice::RftTiles);
            } else {
                assert_eq!(choice, StreamCodecChoice::H264);
            }
        }

        // 4. 切入后在驻留冷却期内即便回到静态文字也不立即反复来回切；满驻留期 + 12 帧后平稳切回 RFT3 无损。
        for _ in 0..HybridStreamController::EXIT_H264_FRAMES {
            assert_eq!(
                ctrl.decide(
                    QualityMode::Smart,
                    true,
                    true,
                    false,
                    ide_profile,
                    t0 + Duration::from_millis(500),
                ),
                StreamCodecChoice::H264
            );
        }
        assert_eq!(
            ctrl.decide(
                QualityMode::Smart,
                true,
                true,
                false,
                ide_profile,
                t0 + HybridStreamController::MIN_H264_DWELL + Duration::from_millis(50),
            ),
            StreamCodecChoice::RftTiles
        );

        // 5. 兼容旧端（!supports_v3）或显式 Fast 仍走 H.264；Lossless 与 Git 始终走分块。
        assert_eq!(
            ctrl.decide(QualityMode::Smart, true, false, false, ide_profile, t0),
            StreamCodecChoice::H264
        );
        assert_eq!(
            ctrl.decide(QualityMode::Lossless, true, true, false, video_profile, t0),
            StreamCodecChoice::RftTiles
        );
    }

    #[test]
    fn legacy_peer_without_cap_tiles_v3_receives_rft2_not_rft3() {
        use rf_link::{Identity, LinkEvent, Listener, connect};

        struct OneFrame(Option<ScreenFrame>);
        impl ScreenStream for OneFrame {
            fn latest(&mut self) -> Option<ScreenFrame> {
                self.0.take()
            }
        }
        let sid = Identity::generate().unwrap();
        let cid = Identity::generate().unwrap();
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), &sid).unwrap();
        let addr = listener.local_addr().unwrap();
        let exp = sid.fingerprint();
        let h = std::thread::spawn(move || listener.accept(None).unwrap());
        let client = connect(&addr.to_string(), &cid, Some(exp), None).unwrap();
        let server = Arc::new(h.join().unwrap());

        let frame = ScreenFrame {
            width: 64,
            height: 64,
            stride: 64 * 4,
            data: vec![0x42u8; 64 * 64 * 4],
        };
        let media = Media {
            capture: Arc::new(move |_, _| Ok(Box::new(OneFrame(Some(frame.clone()))))),
            encoder: None,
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
        // 旧端只宣告 CAP_TILES | CAP_TILES_V2，不含 CAP_TILES_V3。
        stream.on_data(&encode_caps(CAP_TILES | CAP_TILES_V2));

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_rft2 = false;
        while Instant::now() < deadline {
            if let Some(LinkEvent::Frame {
                kind: ChannelKind::Video,
                payload,
            }) = client.recv_timeout(Duration::from_millis(50))
            {
                assert!(
                    !payload.starts_with(b"RFT3"),
                    "未声明 CAP_TILES_V3 的旧端绝不能收到 RFT3 包"
                );
                if payload.starts_with(b"RFT2") || payload.starts_with(b"RFT1") {
                    saw_rft2 = true;
                    break;
                }
            }
        }
        drop(stream);
        assert!(saw_rft2, "旧端应正常收到 RFT1/RFT2 画面");
    }
}
