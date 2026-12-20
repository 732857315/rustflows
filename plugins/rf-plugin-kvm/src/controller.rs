//! 控制端：全局捕获本机键鼠，按统一桌面拓扑判断越边，把输入经加密连接发给被控端。
//!
//! - 统一桌面由本机全部屏幕和对方全部屏幕组成，对方屏幕的位置由用户在排列视图中拖动决定；
//! - 光标在本机时，本机多屏之间的移动由系统完成，引擎只跟随真实光标；光标被推到没有本机
//!   邻居的边缘时补上被挡住的位移，越过与对方屏幕相邻的边即冻结本机光标并转发全部键鼠；
//! - 从对方屏幕移回、按退出热键或连接断开时，把本机光标放回对应位置并恢复本机输入；
//! - 切换和断开时，在对方按住的键和按钮全部释放（rf-input 路由器与 rf-core 账本保证）。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, TryLockError, mpsc};
use std::time::{Duration, Instant};

use rf_codec::tiles::TileDecoder;
use rf_core::{ControllerOutput, ControllerSession};
use rf_input::{EscapeHotkey, HidUsage, InputEvent, MouseButton};
use rf_kvm::{
    ActiveTarget, CrossingPolicy, DesktopTopology, DeviceId, DisplayId, DisplayInfo, DisplayScale,
    KvmEngine, KvmOutput, LocalAction, LogicalPoint, LogicalRect, Rotation,
};
use rf_link::{ChannelKind, Fingerprint, Link, LinkEvent};
use rf_platform::{CaptureVerdict, CapturedInput, PlatformBackend, VideoDecoder};
use rf_plugin::{ArrangeView, RemoteOverlay, VideoInput, VideoSurface, Waker};
use rf_proto::msg::{CloseReason, control_message::Body as Control};
use rf_proto::{Capability, CapabilitySet};

use rf_session::video::{
    CAP_H264, CAP_TILES, CAP_TILES_V2, DecoderFactory, QualityMode, decode_capture_error,
    decode_h264, decode_privacy_state, decode_sleep_on_disconnect_state, encode_caps,
    encode_keyframe_request, encode_pause, encode_privacy_set, encode_quality, encode_select,
    encode_sleep_on_disconnect_set, local_media,
};
use rf_session::{
    ClipboardSync, KeymapConfig, Outbox, PeerKeys, RemoteSettingsMsg, RemoteSettingsPatch,
    RemoteSettingsSnapshot, Screen, close_text, decode_remote_settings,
    encode_remote_settings_get, encode_remote_settings_update, is_clipboard_message, is_file_ack,
    is_remote_settings_message, wire,
};

use crate::layout::{Arrangement, SnapSide};

/// 拓扑中对方屏幕编号的起点；本机屏幕从 1 开始编号。
const REMOTE_BASE: u32 = 1 << 16;
/// 高频鼠标（如 1000Hz 游戏鼠标）移动合批发送最小间隔：约 166Hz，兼顾丝滑跟手与 6 倍网络减负。
const POINTER_COALESCE_INTERVAL: Duration = Duration::from_millis(6);
/// 切回本机暂停远端画面超过该时长后，释放控制端解码缓冲与视频表面内存（保留 2 分钟热备使高频越边切换零黑框零延迟）。
const VIDEO_RAM_RELEASE_TTL: Duration = Duration::from_secs(120);
/// 钩子回调因锁争用暂存远端输入时，指针移动与按键/点击队列上限（防 UI 卡顿时无限堆积）。
const PENDING_POINTER_CAP: usize = 256;
const PENDING_INPUT_CAP: usize = 1024;
/// `freeze_pointer(true)` 偶发失败后的重试冷却间隔。
const FREEZE_RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// 由公钥指纹派生设备标识（取前 16 字节）。
pub(crate) fn device_id(fp: Fingerprint) -> Option<DeviceId> {
    DeviceId::from_slice(&fp.as_bytes()[..16]).ok()
}

fn rect(s: &Screen) -> Option<LogicalRect> {
    LogicalRect::new(
        i32::try_from(s.x.round() as i64).ok()?,
        i32::try_from(s.y.round() as i64).ok()?,
        (s.w.round() as u32).max(1),
        (s.h.round() as u32).max(1),
    )
    .ok()
}

fn build_engine(
    local_dev: DeviceId,
    remote_dev: DeviceId,
    local: &[Screen],
    remote: &[Screen],
    dwell_ms: u64,
) -> Option<KvmEngine> {
    let mut displays = Vec::with_capacity(local.len() + remote.len());
    for (i, s) in local.iter().enumerate() {
        let id = DisplayId(u32::try_from(i).ok()? + 1);
        displays.push(DisplayInfo::new(
            id,
            local_dev,
            rect(s)?,
            DisplayScale::NORMAL,
            Rotation::None,
        ));
    }
    for (j, s) in remote.iter().enumerate() {
        let id = DisplayId(REMOTE_BASE + u32::try_from(j).ok()?);
        displays.push(DisplayInfo::new(
            id,
            remote_dev,
            rect(s)?,
            DisplayScale::NORMAL,
            Rotation::None,
        ));
    }
    let topology = DesktopTopology::with_displays(displays).ok()?;
    let escape = EscapeHotkey::new([HidUsage::LEFT_CTRL, HidUsage::LEFT_ALT], HidUsage::ESCAPE);
    let policy = if dwell_ms == 0 {
        CrossingPolicy::immediate()
    } else {
        CrossingPolicy::with_dwell(dwell_ms)
    };
    Some(KvmEngine::new(local_dev, topology, Some(escape), policy))
}

/// 独立于 `ControllerCore` 互斥锁的远端无缝切屏画面解码器（仅由界面线程独占访问）。
///
/// 绝不放在 `core.lock()` 内，确保 60 FPS 视频帧解码、8 MB 帧缓冲复制或显存释放永远不会阻塞 Windows/macOS 全局键鼠钩子。
pub(crate) struct KvmVideoDecoder {
    surface: VideoSurface,
    tiles: TileDecoder,
    h264_factory: Option<DecoderFactory>,
    h264: Option<Box<dyn VideoDecoder>>,
    key_requested: Option<Instant>,
    size: (u32, u32),
    seq: u64,
    reset_gen: u64,
}

impl KvmVideoDecoder {
    pub(crate) fn new() -> Self {
        Self {
            surface: VideoSurface::new(),
            tiles: TileDecoder::new(),
            h264_factory: local_media().decoder,
            h264: None,
            key_requested: None,
            size: (0, 0),
            seq: 0,
            reset_gen: 0,
        }
    }

    pub(crate) fn has_h264(&self) -> bool {
        self.h264_factory.is_some()
    }

    pub(crate) fn sync_reset(&mut self, reset_gen: u64) {
        if self.reset_gen != reset_gen {
            self.reset_gen = reset_gen;
            self.tiles = TileDecoder::new();
            self.h264 = None;
        }
    }

    pub(crate) fn release_memory(&mut self) {
        self.tiles.release_memory();
        self.h264 = None;
        self.surface.clear();
        self.size = (0, 0);
        self.seq = 0;
    }

    pub(crate) fn surface(&self) -> VideoSurface {
        self.surface.clone()
    }

    pub(crate) fn overlay(
        &self,
        banner: String,
        cursor_norm: Option<(f32, f32)>,
    ) -> RemoteOverlay {
        RemoteOverlay {
            surface: self.surface.clone(),
            seq: self.seq,
            width: self.size.0,
            height: self.size.1,
            banner,
            cursor_norm,
        }
    }

    pub(crate) fn on_video_frame(&mut self, payload: &[u8], link: &Link) {
        if let Some((w, h, _, annex_b)) = decode_h264(payload) {
            self.on_h264(w, h, annex_b, link);
        } else if self.tiles.apply(payload).is_ok() {
            self.present_tile_frame();
        }
    }

    fn present_tile_frame(&mut self) {
        let (w, h) = self.tiles.size();
        if w == 0 || h == 0 {
            return;
        }
        let dirty = self.tiles.take_dirty();
        let src = self.tiles.pixels();
        let mut buf = self.surface.lock();
        let full = (0, 0, w, h);
        let rect = if (buf.width, buf.height) != (w, h) {
            buf.width = w;
            buf.height = h;
            buf.pixels = vec![0; src.len()];
            full
        } else {
            match dirty {
                Some(d) => d,
                None => return,
            }
        };
        let (x, y, rw, rh) = rect;
        let row = w as usize * 4;
        for r in y as usize..(y + rh) as usize {
            let a = r * row + x as usize * 4;
            let b = a + rw as usize * 4;
            buf.pixels[a..b].copy_from_slice(&src[a..b]);
        }
        buf.dirty = Some(match buf.dirty {
            None => rect,
            Some((dx, dy, dw, dh)) => {
                let (x0, y0) = (dx.min(x), dy.min(y));
                let (x1, y1) = ((dx + dw).max(x + rw), (dy + dh).max(y + rh));
                (x0, y0, x1 - x0, y1 - y0)
            }
        });
        buf.seq += 1;
        self.size = (w, h);
        self.seq = buf.seq;
    }

    fn on_h264(&mut self, w: u32, h: u32, annex_b: &[u8], link: &Link) {
        if self.h264.is_none()
            && let Some(make) = &self.h264_factory
        {
            match make() {
                Ok(d) => self.h264 = Some(d),
                Err(_) => {
                    self.h264_factory = None;
                    let _ = link.send(ChannelKind::Data, encode_caps(CAP_TILES | CAP_TILES_V2));
                    return;
                }
            }
        }
        let Some(dec) = &mut self.h264 else {
            return;
        };
        match dec.decode(annex_b) {
            Ok(Some(frame)) => {
                let mut buf = self.surface.lock();
                buf.width = frame.width;
                buf.height = frame.height;
                let row = frame.width as usize * 4;
                let need = row * frame.height as usize;
                if buf.pixels.len() != need {
                    buf.pixels.resize(need, 0);
                }
                if frame.stride == row {
                    buf.pixels.copy_from_slice(&frame.data[..need]);
                } else {
                    for y in 0..frame.height as usize {
                        let src = &frame.data[y * frame.stride..][..row];
                        buf.pixels[y * row..][..row].copy_from_slice(src);
                    }
                }
                buf.seq += 1;
                buf.dirty = None;
                self.size = (frame.width, frame.height);
                self.seq = buf.seq;
            }
            Ok(None) => {
                let _ = (w, h);
            }
            Err(_) => {
                if self
                    .key_requested
                    .is_none_or(|t| t.elapsed() > Duration::from_secs(1))
                {
                    self.key_requested = Some(Instant::now());
                    let _ = link.send(ChannelKind::Data, encode_keyframe_request());
                }
            }
        }
    }
}

/// 供界面线程在 `core.lock()` 之外同步无缝切屏解码器的轻量状态快照。
#[derive(Debug, Clone, Copy)]
pub(crate) struct VideoDecodeDirective {
    pub(crate) want_video: bool,
    pub(crate) reset_gen: u64,
    pub(crate) release_memory: bool,
}

struct PendingInputRx {
    rx: mpsc::Receiver<CapturedInput>,
    queued: Arc<AtomicUsize>,
}

/// 供 OS 全局键鼠钩子（`CGEventTap` / `WH_MOUSE_LL` / `WH_KEYBOARD_LL`）使用的零阻塞分发器。
///
/// 绝不在系统钩子回调内调用阻塞式 `Mutex::lock()`：若 UI 线程短暂持有 `ControllerCore` 锁，
/// 立刻依据原子 `remote_active` 标志返回 `Swallow` 或 `Pass`；处于远端控制态时将事件入队并唤醒 UI 线程
/// 尽快冲刷（同时在下一次无争用的钩子回调中按 FIFO 顺序优先冲刷），杜绝触发 Windows 300ms /
/// macOS 1s 钩子超时导致事件泄漏到本机。
pub(crate) struct CaptureDispatch {
    core: Arc<Mutex<ControllerCore>>,
    remote_active: Arc<AtomicBool>,
    tx: mpsc::Sender<CapturedInput>,
    queued: Arc<AtomicUsize>,
    waker: Option<Waker>,
}

impl CaptureDispatch {
    pub(crate) fn new(core: Arc<Mutex<ControllerCore>>, waker: Option<Waker>) -> Self {
        let (tx, rx) = mpsc::channel();
        let queued = Arc::new(AtomicUsize::new(0));
        let remote_active = {
            let mut guard = core.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.pending_inputs = Some(PendingInputRx {
                rx,
                queued: queued.clone(),
            });
            guard.remote_active_flag.clone()
        };
        Self {
            core,
            remote_active,
            tx,
            queued,
            waker,
        }
    }

    pub(crate) fn handle(
        &mut self,
        input: CapturedInput,
        platform: &dyn PlatformBackend,
    ) -> CaptureVerdict {
        match self.core.try_lock() {
            Ok(mut c) => {
                c.drain_pending_inputs(platform);
                c.on_input(input, platform)
            }
            Err(TryLockError::WouldBlock) => {
                if self.remote_active.load(Ordering::Acquire) {
                    let depth = self.queued.load(Ordering::Relaxed);
                    let is_release = matches!(
                        input,
                        CapturedInput::Key { pressed: false, .. }
                            | CapturedInput::Button { pressed: false, .. }
                    );
                    let is_move = matches!(input, CapturedInput::PointerMove { .. });
                    let allow = is_release
                        || (is_move && depth < PENDING_POINTER_CAP)
                        || (!is_move && depth < PENDING_INPUT_CAP);
                    if allow {
                        self.queued.fetch_add(1, Ordering::AcqRel);
                        if self.tx.send(input).is_ok() {
                            if let Some(w) = &self.waker {
                                w();
                            }
                        } else {
                            self.queued.fetch_sub(1, Ordering::Relaxed);
                        }
                    }
                    CaptureVerdict::Swallow
                } else {
                    CaptureVerdict::Pass
                }
            }
            Err(TryLockError::Poisoned(_)) => {
                if self.remote_active.load(Ordering::Acquire) {
                    CaptureVerdict::Swallow
                } else {
                    CaptureVerdict::Pass
                }
            }
        }
    }
}

/// 控制端核心状态。被全局捕获线程和界面线程共享（在互斥锁内，所有操作均保持微秒级完成）。
pub(crate) struct ControllerCore {
    link: Arc<Link>,
    session: ControllerSession,
    engine: KvmEngine,
    local_dev: DeviceId,
    remote_dev: DeviceId,
    local: Vec<Screen>,
    /// 收到对方屏幕后才有排列。
    arrangement: Option<Arrangement>,
    /// 上次保存的对方位置，收到对方屏幕时使用。
    saved_offset: Option<(f64, f64)>,
    /// 控制对方期间排列发生了变化，回到本机后再重建拓扑。
    stale: bool,
    start: Instant,
    frozen: bool,
    freeze_attempted: bool,
    last_freeze_retry: Option<Instant>,
    /// 供全局钩子在 `try_lock()` 争用时零阻塞读取的远端激活标志。
    remote_active_flag: Arc<AtomicBool>,
    pending_inputs: Option<PendingInputRx>,
    /// 最近一次跨设备切换的时间，用于过滤系统 warp 后的合成尖峰位移并防止边缘回弹乒乓。
    last_switch: Option<Instant>,
    pub(crate) active: bool,
    /// 会话是否曾进入激活态（用于区分“已连接后因对端更新重启断开”与“握手未通过即关闭”）。
    pub(crate) ever_active: bool,
    pub(crate) awaiting_consent: bool,
    pub(crate) closed: Option<String>,
    pub(crate) forwarded: u64,
    pub(crate) layout_error: Option<String>,
    /// 承载断开的原因，用于提示。
    lost: Option<String>,
    /// 对方授予的能力。
    pub(crate) granted: CapabilitySet,
    /// 从对端收到、待在锁外应用到本机剪贴板的载荷队列（避免在 `core.lock()` 内调用慢速系统剪贴板 API 阻塞键盘钩子）。
    incoming_clipboard: Vec<Vec<u8>>,
    /// 发给对方的文件。
    pub(crate) outbox: Outbox,
    /// 对方系统与快捷键适配。
    keys_for_peer: PeerKeys,
    /// 统一键位配置（本机偏好，支持会话中热更新）。
    pub(crate) keymap: KeymapConfig,
    /// 越边防误触延时（毫秒；0 为即时，120/250 为防误触）。
    dwell_ms: u64,
    /// 远端鼠标速度倍率（0.5..=2.0，默认 1.0），适配不同 DPI 鼠标与跨系统屏幕尺寸。
    pointer_scale: f64,
    /// 应用速度倍率后的亚像素累加余数，确保低倍率移动丝滑无抖动。
    scale_rest: (f64, f64),
    /// 远端设置管理状态。
    pub(crate) remote_settings: Option<RemoteSettingsSnapshot>,
    pub(crate) remote_settings_relay: String,
    pub(crate) remote_settings_feedback: Option<(bool, String)>,
    /// 模式二「远程无缝切屏」：鼠标越边时自动在本机全屏弹出对方实时桌面，穿回边缘瞬间隐藏。
    pub(crate) remote_screen_mode: bool,
    /// 无线触控板/空间遥控模式（用于无系统全局键鼠钩子的 Android 手机与 Meta Quest）。
    direct_control_mode: bool,
    /// 触控板模式下已按下的物理键集合（用于失焦或断开时释放）。
    touchpad_keys: std::collections::BTreeSet<u16>,
    /// 触控板模式下已按下的鼠标按钮位掩码。
    touchpad_buttons: u8,
    /// 远端画面推流控制元数据（实际解码器在 `KvmVideoDecoder` 中，完全位于 `core.lock()` 之外）。
    has_h264_decoder: bool,
    video_display: Option<u32>,
    video_paused: bool,
    video_paused_since: Option<Instant>,
    video_reset_gen: u64,
    video_release_pending: bool,
    /// 上次发给远端的绝对指针位置，用于坐标去重（边缘钳位或亚像素不动时零发包）。
    last_sent_pointer: Option<(u32, u16, u16)>,
    /// 被 6ms 合批暂存的最新绝对指针位置，会在下个周期或任意按键/点击/切屏前立即冲刷。
    pending_pointer: Option<InputEvent>,
    last_pointer_sent_at: Option<Instant>,
    /// 远端隐私黑屏防窥与解除控制自动熄屏状态。
    pub(crate) peer_privacy_supported: bool,
    pub(crate) peer_privacy_active: bool,
    pub(crate) peer_privacy_pending: Option<(bool, Instant)>,
    pending_privacy_toast: Option<String>,
    pub(crate) peer_sleep_on_disconnect: bool,
    /// 被控端画面采集错误（例如 macOS 尚未授予「屏幕录制」权限）。
    pub(crate) peer_capture_error: Option<String>,
    pending_capture_toast: Option<String>,
    waker: Option<Waker>,
}

/// 远程无缝切屏叠加层元数据：`(对端指纹, 对端 IP, 边缘返回提示, 隐私防窥中, 触屏远端零延迟光标归一化坐标)`。
pub(crate) type RemoteOverlayMeta = (Fingerprint, String, &'static str, bool, Option<(f32, f32)>);

impl ControllerCore {
    #[cfg(test)]
    pub(crate) fn new(
        link: Arc<Link>,
        local: Vec<Screen>,
        local_fp: Fingerprint,
        saved_offset: Option<(f64, f64)>,
    ) -> Option<Self> {
        Self::with_h264_decoder(link, local, local_fp, saved_offset, local_media().decoder.is_some())
    }

    pub(crate) fn with_h264_decoder(
        link: Arc<Link>,
        local: Vec<Screen>,
        local_fp: Fingerprint,
        saved_offset: Option<(f64, f64)>,
        has_h264_decoder: bool,
    ) -> Option<Self> {
        let local_dev = device_id(local_fp)?;
        let remote_dev = device_id(link.peer_fingerprint())?;
        if local.is_empty() {
            return None;
        }
        let engine = build_engine(local_dev, remote_dev, &local, &[], 0)?;
        let session = ControllerSession::new(
            rf_session::controller_config_for(
                link.path_kind(),
                CapabilitySet::EMPTY
                    .with(Capability::Input)
                    .with(Capability::View)
                    .with(Capability::ClipboardIn)
                    .with(Capability::ClipboardOut)
                    .with(Capability::FileIn),
            ),
            0,
        );
        let mut core = Self {
            link,
            session,
            engine,
            local_dev,
            remote_dev,
            local,
            arrangement: None,
            saved_offset,
            stale: false,
            start: Instant::now(),
            frozen: false,
            freeze_attempted: false,
            last_freeze_retry: None,
            remote_active_flag: Arc::new(AtomicBool::new(false)),
            pending_inputs: None,
            last_switch: None,
            active: false,
            ever_active: false,
            awaiting_consent: false,
            closed: None,
            forwarded: 0,
            layout_error: None,
            lost: None,
            granted: CapabilitySet::EMPTY,
            incoming_clipboard: Vec::new(),
            outbox: Outbox::default(),
            keys_for_peer: PeerKeys::default(),
            keymap: KeymapConfig::default(),
            dwell_ms: 0,
            pointer_scale: 1.0,
            scale_rest: (0.0, 0.0),
            remote_settings: None,
            remote_settings_relay: String::new(),
            remote_settings_feedback: None,
            remote_screen_mode: false,
            direct_control_mode: false,
            touchpad_keys: std::collections::BTreeSet::new(),
            touchpad_buttons: 0,
            has_h264_decoder,
            video_display: None,
            video_paused: true,
            video_paused_since: None,
            video_reset_gen: 0,
            video_release_pending: false,
            last_sent_pointer: None,
            pending_pointer: None,
            last_pointer_sent_at: None,
            peer_privacy_supported: false,
            peer_privacy_active: false,
            peer_privacy_pending: None,
            pending_privacy_toast: None,
            peer_sleep_on_disconnect: false,
            peer_capture_error: None,
            pending_capture_toast: None,
            waker: None,
        };
        core.pump();
        Some(core)
    }

    fn now(&self) -> u64 {
        self.start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    /// 当前是否在控制对方（桌面端为光标越边进入远端，移动端/XR 无线触控板模式下未锁定时持续激活）。
    pub(crate) fn remote_active(&self) -> bool {
        !self.engine.target().is_local()
            || (self.direct_control_mode && self.active && !self.engine.is_locked())
    }

    /// 启用或关闭无线触控板直控模式（手机 / Meta Quest 无需桌面级全局钩子即可完整控制任意远端）。
    pub(crate) fn set_direct_control_mode(&mut self, on: bool) {
        self.direct_control_mode = on;
        self.sync_remote_flag();
        self.sync_video_stream();
    }

    pub(crate) fn peer_os(&self) -> Option<rf_platform::Os> {
        self.keys_for_peer.peer
    }

    fn sync_remote_flag(&self) {
        self.remote_active_flag
            .store(self.active && self.remote_active(), Ordering::Release);
    }

    /// 按 FIFO 顺序冲刷钩子回调因锁争用暂存的远端输入事件（无争用热路径零分配）。
    pub(crate) fn drain_pending_inputs(&mut self, platform: &dyn PlatformBackend) {
        let has_pending = self
            .pending_inputs
            .as_ref()
            .is_some_and(|p| p.queued.load(Ordering::Acquire) > 0);
        if !has_pending {
            return;
        }
        let mut drained = Vec::new();
        if let Some(pending) = &self.pending_inputs {
            while let Ok(ev) = pending.rx.try_recv() {
                pending.queued.fetch_sub(1, Ordering::Relaxed);
                drained.push(ev);
            }
        }
        for ev in drained {
            let _ = self.on_input(ev, platform);
        }
    }

    /// 是否已锁定在本机（暂停越边切换，防误触）。
    pub(crate) fn is_locked(&self) -> bool {
        self.engine.is_locked()
    }

    /// 锁定或解锁越边切换；锁定时若正在控制对方则立即安全回到本机。
    pub(crate) fn set_locked(&mut self, locked: bool, platform: &dyn PlatformBackend) {
        if locked && self.remote_active() {
            self.return_local(platform);
        }
        self.engine.set_locked(locked);
        self.sync_remote_flag();
        self.sync_video_stream();
    }

    /// 配置越边防误触延时（毫秒）。
    pub(crate) fn set_dwell_ms(&mut self, dwell_ms: u64) {
        self.dwell_ms = dwell_ms;
        self.rebuild();
    }

    /// 热更新统一键位配置（不断开会话，已按住的键按原映射释放）。
    pub(crate) fn set_keymap(&mut self, keymap: KeymapConfig) {
        self.keymap = keymap;
        self.keys_for_peer.set_config(keymap);
    }

    /// 配置远端鼠标灵敏度百分比（50..=200）。
    pub(crate) fn set_pointer_scale_pct(&mut self, pct: u16) {
        self.pointer_scale = f64::from(pct.clamp(50, 200)) / 100.0;
        self.scale_rest = (0.0, 0.0);
    }

    /// 绑定 UI 唤醒器，用于在越边切入/切出远程画面时毫秒级唤醒渲染线程。
    pub(crate) fn set_waker(&mut self, waker: Option<Waker>) {
        self.waker = waker;
    }

    /// 切换「本地直控 / 远程无缝切屏」模式，并即时同步远端推流的暂停/恢复状态。
    pub(crate) fn set_remote_screen_mode(&mut self, on: bool) {
        self.remote_screen_mode = on;
        if !on {
            self.video_release_pending = true;
            self.video_paused_since = None;
        }
        self.sync_video_stream();
        self.wake_ui();
    }

    /// 取出待在 `core.lock()` 之外由界面线程执行的视频解码指令。
    pub(crate) fn take_video_directive(&mut self) -> VideoDecodeDirective {
        let release_memory = std::mem::take(&mut self.video_release_pending);
        VideoDecodeDirective {
            want_video: self.active && self.remote_screen_mode && self.remote_active(),
            reset_gen: self.video_reset_gen,
            release_memory,
        }
    }

    /// 对方是否支持远程无缝切屏（已授予 `View` 画面能力）。
    pub(crate) fn supports_remote_screen(&self) -> bool {
        self.granted.contains(Capability::View)
    }

    fn wake_ui(&self) {
        if let Some(w) = &self.waker {
            w();
        }
    }

    /// 根据当前模式与光标所在设备，按需唤醒或暂停远端屏幕推流，并跟随切换远端多显示器。
    fn sync_video_stream(&mut self) {
        if !self.active || !self.granted.contains(Capability::View) {
            return;
        }
        let want_active = self.remote_screen_mode && self.remote_active();
        if want_active {
            let active_remote_id = self
                .engine
                .active_display()
                .and_then(|d| self.remote_display(d))
                .or_else(|| {
                    self.direct_control_mode
                        .then(|| self.primary_remote_display_id())
                });
            if let Some(remote_id) = active_remote_id
                && self.video_display != Some(remote_id)
            {
                self.video_display = Some(remote_id);
                self.video_reset_gen = self.video_reset_gen.wrapping_add(1);
                let _ = self.link.send(ChannelKind::Data, encode_select(remote_id));
                let _ = self
                    .link
                    .send(ChannelKind::Data, encode_keyframe_request());
            }
            if self.video_paused {
                self.video_paused = false;
                self.video_paused_since = None;
                let _ = self.link.send(ChannelKind::Data, encode_pause(false));
                let _ = self
                    .link
                    .send(ChannelKind::Data, encode_keyframe_request());
            }
        } else if !self.video_paused {
            self.video_paused = true;
            self.video_paused_since = Some(Instant::now());
            let _ = self.link.send(ChannelKind::Data, encode_pause(true));
        }
    }

    /// 按当前屏幕排列方位计算「返回本机」的方向文案（例如远端在上方时提示「移回下边缘」）。
    fn return_edge_hint(&self) -> &'static str {
        let Some(arr) = &self.arrangement else {
            return "移回本机边缘";
        };
        let center = |list: &[Screen]| -> Option<(f64, f64)> {
            if list.is_empty() {
                return None;
            }
            let (mut x0, mut y0, mut x1, mut y1) =
                (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
            for s in list {
                x0 = x0.min(s.x);
                y0 = y0.min(s.y);
                x1 = x1.max(s.x + s.w);
                y1 = y1.max(s.y + s.h);
            }
            Some(((x0 + x1) * 0.5, (y0 + y1) * 0.5))
        };
        let remote = arr.placed_remote();
        let (Some((lx, ly)), Some((rx, ry))) = (center(&arr.local), center(&remote)) else {
            return "移回本机边缘";
        };
        let dx = rx - lx;
        let dy = ry - ly;
        if dy.abs() >= dx.abs() {
            if dy < 0.0 {
                "移回下边缘"
            } else {
                "移回上边缘"
            }
        } else if dx < 0.0 {
            "移回右边缘"
        } else {
            "移回左边缘"
        }
    }

    /// 远程无缝切屏全屏叠加层元数据（仅桌面端启用模式二且当前控制远端且对方支持画面时返回 `Some`）。
    /// 返回 `(对端指纹, 对端 IP 字符串, 边缘返回提示, 隐私防窥中, 触屏远端零延迟光标归一化坐标)`。
    pub(crate) fn remote_overlay_meta(&self) -> Option<RemoteOverlayMeta> {
        if self.direct_control_mode
            || !self.active
            || !self.remote_screen_mode
            || !self.remote_active()
            || !self.granted.contains(Capability::View)
        {
            return None;
        }
        let cursor_norm = if matches!(
            self.keys_for_peer.peer,
            Some(rf_platform::Os::Android | rf_platform::Os::Ios)
        ) {
            self.current_remote_absolute().and_then(|ev| match ev {
                InputEvent::PointerAbsolute { x, y, .. } => {
                    Some((f32::from(x) / 65535.0, f32::from(y) / 65535.0))
                }
                _ => None,
            })
        } else {
            None
        };
        Some((
            self.link.peer_fingerprint(),
            self.link.remote_addr().ip().to_string(),
            self.return_edge_hint(),
            self.peer_privacy_active,
            cursor_norm,
        ))
    }

    /// 构造无缝切屏顶栏提示文案。
    pub(crate) fn format_overlay_banner(
        peer_name: &str,
        edge_hint: &str,
        privacy_active: bool,
    ) -> String {
        let escape_hint = if rf_platform::Os::current().is_apple() {
            "Control+Option+Esc"
        } else {
            "Ctrl+Alt+Esc"
        };
        if privacy_active {
            format!("无缝切屏 · 防窥中 · 正在控制 {peer_name} · {edge_hint}或按 {escape_hint} 返回本机")
        } else {
            format!("无缝切屏 · 正在控制 {peer_name} · {edge_hint}或按 {escape_hint} 返回本机")
        }
    }

    pub(crate) fn take_capture_error_toast(&mut self) -> Option<String> {
        self.pending_capture_toast.take()
    }

    pub(crate) fn take_privacy_toast(&mut self) -> Option<String> {
        self.pending_privacy_toast.take()
    }

    /// 切换远端「隐私黑屏防窥」（等待对端真实状态回传确认，避免按钮乐观翻转与乱跳）。
    pub(crate) fn set_peer_privacy(&mut self, enabled: bool) {
        if !self.active {
            return;
        }
        if let Some((want, at)) = self.peer_privacy_pending
            && want == enabled
            && at.elapsed() < Duration::from_secs(2)
        {
            return;
        }
        self.peer_privacy_pending = Some((enabled, Instant::now()));
        if let Err(e) = self.link.send(ChannelKind::Data, encode_privacy_set(enabled)) {
            self.peer_privacy_pending = None;
            self.pending_privacy_toast = Some(format!("发送黑屏防窥指令失败：{e}"));
        }
        self.wake_ui();
    }

    /// 切换当前会话「解除控制后自动熄灭远端屏幕」。
    pub(crate) fn set_peer_sleep_on_disconnect(&mut self, enabled: bool) {
        if self.active {
            self.peer_sleep_on_disconnect = enabled;
            let _ = self
                .link
                .send(ChannelKind::Data, encode_sleep_on_disconnect_set(enabled));
        }
    }

    /// 请求读取远端设备设置快照。
    pub(crate) fn request_remote_settings(&mut self) {
        if self.active {
            let _ = self
                .link
                .send(ChannelKind::Data, encode_remote_settings_get());
        }
    }

    /// 发送远端设备设置修改补丁。
    pub(crate) fn update_remote_settings(&mut self, patch: RemoteSettingsPatch) {
        if self.active {
            let _ = self
                .link
                .send(ChannelKind::Data, encode_remote_settings_update(&patch));
        }
    }

    fn pump(&mut self) {
        while let Some(out) = self.session.poll_output() {
            match out {
                ControllerOutput::SendControl(m) => wire::send_control(&self.link, &m),
                ControllerOutput::SendInput(m) => wire::send_input(&self.link, &m),
                ControllerOutput::AwaitingConsent => self.awaiting_consent = true,
                ControllerOutput::Activated {
                    granted,
                    negotiated,
                } => {
                    self.keys_for_peer =
                        PeerKeys::with_config(&negotiated.peer_platform, self.keymap);
                    self.awaiting_consent = false;
                    self.granted = granted;
                    self.active = granted.contains(Capability::Input);
                    if self.active {
                        self.ever_active = true;
                    }
                    if !self.active {
                        self.closed = Some("对方没有授予键鼠控制权限".to_owned());
                    } else if granted.contains(Capability::View) {
                        let caps = if self.has_h264_decoder {
                            CAP_TILES | CAP_TILES_V2 | CAP_H264
                        } else {
                            CAP_TILES | CAP_TILES_V2
                        };
                        let _ = self.link.send(ChannelKind::Data, encode_caps(caps));
                        let _ = self
                            .link
                            .send(ChannelKind::Data, encode_quality(QualityMode::Smart));
                        self.video_paused = true;
                        let _ = self.link.send(ChannelKind::Data, encode_pause(true));
                        if self.direct_control_mode {
                            self.sync_remote_flag();
                            self.sync_video_stream();
                        }
                    }
                }
                ControllerOutput::InputReset { .. } => {
                    // 被控端已释放所有按住按键：同步清理路由表，防止后续松键或状态摘要脱节。
                    self.engine.forget_remote(self.remote_dev);
                }
                ControllerOutput::Closed { reason } => {
                    self.active = false;
                    self.remote_active_flag.store(false, Ordering::Release);
                    self.awaiting_consent = false;
                    self.closed = Some(match &self.lost {
                        Some(detail) if reason == CloseReason::TransportLost => {
                            format!("连接中断：{detail}")
                        }
                        _ => close_text(reason),
                    });
                }
            }
        }
    }

    /// 按当前排列重建越边拓扑。控制对方期间推迟到回到本机。
    fn rebuild(&mut self) {
        if self.remote_active() {
            self.stale = true;
            return;
        }
        self.stale = false;
        let remote = self
            .arrangement
            .as_ref()
            .map(Arrangement::placed_remote)
            .unwrap_or_default();
        let locked = self.engine.is_locked();
        match build_engine(
            self.local_dev,
            self.remote_dev,
            &self.local,
            &remote,
            self.dwell_ms,
        ) {
            Some(mut engine) => {
                engine.set_locked(locked);
                self.engine = engine;
                self.layout_error = None;
                self.sync_remote_flag();
            }
            None => self.layout_error = Some("屏幕排列无效，请重新拖动对方屏幕".to_owned()),
        }
    }

    /// 对方屏幕的排列（收到对方屏幕信息之前为 None）。
    #[cfg(test)]
    pub(crate) fn arrangement(&self) -> Option<&Arrangement> {
        self.arrangement.as_ref()
    }

    /// 排列视图（包含当前鼠标所在屏幕高亮与实时光标位置）。
    pub(crate) fn arrange_view(&self) -> Option<ArrangeView> {
        let mut view = self.arrangement.as_ref().map(Arrangement::view)?;
        view.active_group = Some(if self.remote_active() { 1 } else { 0 });
        view.cursor = self.engine.pointer().map(|p| (p.x as f64, p.y as f64));
        Some(view)
    }

    /// 拖动对方屏幕组（不吸附，不改变越边拓扑）。
    pub(crate) fn drag(&mut self, dx: f64, dy: f64) {
        if let Some(a) = &mut self.arrangement {
            a.drag(dx, dy);
        }
    }

    /// 松手：吸附到最近的合法位置并应用。返回新的位置，供保存。
    pub(crate) fn drop_arrangement(&mut self) -> Option<(f64, f64)> {
        let offset = {
            let a = self.arrangement.as_mut()?;
            a.snap();
            a.offset
        };
        self.rebuild();
        Some(offset)
    }

    /// 一键贴边摆放对方屏幕（左 / 右 / 上 / 下），立即应用并返回新偏移供持久化。
    pub(crate) fn snap_side(&mut self, side: SnapSide) -> Option<(f64, f64)> {
        let offset = {
            let a = self.arrangement.as_mut()?;
            a.snap_to(side);
            a.offset
        };
        self.rebuild();
        Some(offset)
    }

    /// 本机屏幕变化（接入或移除显示器、调整排列）。
    pub(crate) fn set_local(&mut self, local: Vec<Screen>) {
        if local.is_empty() || local == self.local {
            return;
        }
        self.local = local.clone();
        if let Some(a) = &mut self.arrangement {
            a.local = local;
            a.snap();
        }
        self.rebuild();
    }

    fn set_remote(&mut self, remote: Vec<Screen>) {
        let offset = self
            .arrangement
            .as_ref()
            .map(|a| a.offset)
            .or(self.saved_offset);
        self.arrangement = Some(Arrangement::with_offset(self.local.clone(), remote, offset));
        self.rebuild();
    }

    /// 处理连接上的事件。
    pub(crate) fn on_link(&mut self, event: LinkEvent, platform: &dyn PlatformBackend) {
        let now = self.now();
        match event {
            LinkEvent::Frame {
                kind: ChannelKind::Control,
                payload,
            } => {
                if let Some(msg) = wire::decode_control(&payload) {
                    let is_close = matches!(msg.body, Some(Control::Close(_)));
                    self.session.handle_control(now, msg);
                    if is_close {
                        self.return_local(platform);
                    }
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Video,
                ..
            } => {
                // 视频帧已在 `core.lock()` 之外由 `KvmVideoDecoder` 独占解码，绝不在此阻塞全局键鼠钩子。
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if is_clipboard_message(&payload) => {
                if self.granted.contains(Capability::ClipboardOut) {
                    // 仅保留最新几条并移到锁外应用，绝不在全局键盘钩子共享锁内阻塞等待 OpenClipboard/NSPasteboard。
                    if self.incoming_clipboard.len() >= 32 {
                        self.incoming_clipboard.remove(0);
                    }
                    self.incoming_clipboard.push(payload);
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if is_file_ack(&payload) => {
                self.outbox.on_ack(&payload);
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if is_remote_settings_message(&payload) => {
                if let Some(msg) = decode_remote_settings(&payload) {
                    match msg {
                        RemoteSettingsMsg::StateResp(snap) => {
                            self.remote_settings_relay = snap.relay.clone();
                            self.remote_settings = Some(snap);
                        }
                        RemoteSettingsMsg::UpdateResp { ok, message, state } => {
                            if let Some(snap) = state {
                                self.remote_settings_relay = snap.relay.clone();
                                self.remote_settings = Some(snap);
                            }
                            self.remote_settings_feedback = Some((ok, message));
                        }
                        RemoteSettingsMsg::GetReq | RemoteSettingsMsg::UpdateReq(_) => {}
                    }
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if decode_privacy_state(&payload).is_some() => {
                if let Some((supported, active)) = decode_privacy_state(&payload) {
                    let prev_active = self.peer_privacy_active;
                    self.peer_privacy_supported = supported;
                    self.peer_privacy_active = active;
                    if let Some((want, _)) = self.peer_privacy_pending.take() {
                        if active == want {
                            self.pending_privacy_toast = Some(if active {
                                "已开启远端隐私黑屏防窥（物理屏幕变黑并隐藏光标、屏蔽旁人键鼠）"
                                    .to_owned()
                            } else {
                                "已解除远端隐私黑屏".to_owned()
                            });
                        } else if !supported {
                            self.pending_privacy_toast =
                                Some("对方设备暂不支持隐私黑屏防窥".to_owned());
                        } else {
                            self.pending_privacy_toast = Some(if want {
                                "开启远端隐私黑屏失败，请重试或检查对方系统权限".to_owned()
                            } else {
                                "解除远端隐私黑屏失败，请重试".to_owned()
                            });
                        }
                    } else if prev_active && !active {
                        self.pending_privacy_toast = Some("远端隐私黑屏已解除".to_owned());
                    }
                    self.wake_ui();
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if decode_sleep_on_disconnect_state(&payload).is_some() => {
                if let Some(enabled) = decode_sleep_on_disconnect_state(&payload) {
                    self.peer_sleep_on_disconnect = enabled;
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if decode_capture_error(&payload).is_some() => {
                if let Some(err) = decode_capture_error(&payload) {
                    if err.is_empty() {
                        self.peer_capture_error = None;
                        self.pending_capture_toast = None;
                    } else {
                        if self.peer_capture_error.as_deref() != Some(err.as_str()) {
                            self.pending_capture_toast = Some(err.clone());
                        }
                        self.peer_capture_error = Some(err);
                    }
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } => {
                if let Some(remote) = wire::decode_displays(&payload)
                    && self.arrangement.as_ref().is_none_or(|a| a.remote != remote)
                {
                    if self.remote_active() {
                        // 对方屏幕变化时先回到本机，避免指针落在已不存在的屏幕上。
                        self.return_local(platform);
                    }
                    self.set_remote(remote);
                }
            }
            LinkEvent::Frame { .. } => {}
            LinkEvent::Closed(reason) => {
                self.lost = Some(reason);
                self.return_local(platform);
                self.session.transport_lost();
            }
        }
        self.pump();
    }

    /// 定期驱动：心跳与超时、冲刷合批指针以及超时释放空闲视频内存（纯内存操作，微秒级完成，绝不阻塞键盘钩子锁）。
    pub(crate) fn tick(&mut self) {
        let now = self.now();
        self.flush_pending_pointer(now);
        if self.video_paused
            && self
                .video_paused_since
                .is_some_and(|t| t.elapsed() >= VIDEO_RAM_RELEASE_TTL)
        {
            self.video_paused_since = None;
            self.video_release_pending = true;
        }
        if self
            .peer_privacy_pending
            .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(4))
        {
            self.peer_privacy_pending = None;
            self.pending_privacy_toast =
                Some("等待对方响应黑屏防窥超时，请检查连接或升级对方版本".to_owned());
            self.wake_ui();
        }
        self.session.handle_timeout(now);
        self.pump();
    }

    fn flush_pending_pointer(&mut self, now: u64) {
        if let Some(ev) = self.pending_pointer.take() {
            if let InputEvent::PointerAbsolute { display, x, y } = ev {
                self.last_sent_pointer = Some((display.0, x, y));
            }
            self.last_pointer_sent_at = Some(Instant::now());
            if self.session.send_input(now, ev).is_ok() {
                self.forwarded += 1;
            }
        }
    }

    /// 取出待在 `core.lock()` 之外处理的剪贴板同步任务。
    pub(crate) fn take_clipboard_work(&mut self) -> Option<(Arc<Link>, CapabilitySet, Vec<Vec<u8>>)> {
        if !self.active {
            self.incoming_clipboard.clear();
            return None;
        }
        let has_clip = self.granted.contains(Capability::ClipboardIn)
            || self.granted.contains(Capability::ClipboardOut);
        if !has_clip {
            self.incoming_clipboard.clear();
            return None;
        }
        Some((
            self.link.clone(),
            self.granted,
            std::mem::take(&mut self.incoming_clipboard),
        ))
    }

    /// 对方是否允许接收文件。
    pub(crate) fn can_send_files(&self) -> bool {
        self.active && self.granted.contains(Capability::FileIn)
    }

    /// 把文件发给对方。
    pub(crate) fn send_file(&mut self, path: &std::path::Path) -> Result<(), String> {
        if !self.can_send_files() {
            return Err("对方没有允许接收文件".to_owned());
        }
        self.outbox
            .send(self.link.clone(), path)
            .map_err(|e| e.to_string())
    }

    fn on_local(&self, x: f64, y: f64) -> bool {
        self.local.iter().any(|s| s.contains(x, y))
    }

    /// 全局捕获回调。
    pub(crate) fn on_input(
        &mut self,
        input: CapturedInput,
        platform: &dyn PlatformBackend,
    ) -> CaptureVerdict {
        if !self.active {
            self.remote_active_flag.store(false, Ordering::Release);
            return CaptureVerdict::Pass;
        }
        let was_remote = self.remote_active();
        if was_remote
            && !self.frozen
            && self
                .last_freeze_retry
                .is_none_or(|t| t.elapsed() >= FREEZE_RETRY_INTERVAL)
        {
            self.last_freeze_retry = Some(Instant::now());
            self.freeze_attempted = true;
            self.frozen = platform.freeze_pointer(true).is_ok();
        }
        let now = self.now();
        // 即使本机窗口最小化/处于后台导致 UI 定时节流，输入回调中照常驱动心跳超时，避免误触被控端看门狗。
        if self
            .peer_privacy_pending
            .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(4))
        {
            self.peer_privacy_pending = None;
            self.pending_privacy_toast =
                Some("等待对方响应黑屏防窥超时，请检查连接或升级对方版本".to_owned());
            self.wake_ui();
        }
        self.session.handle_timeout(now);
        let out = match input {
            CapturedInput::PointerMove { x, y, dx, dy } => {
                // 跨设备切换/光标归位后的 100ms 内，丢弃单包超过 250 逻辑点的合成跳变尖峰（防瞬移）。
                let recently_switched = self
                    .last_switch
                    .is_some_and(|at| at.elapsed() < Duration::from_millis(100));
                if recently_switched && (dx.abs() > 250 || dy.abs() > 250) {
                    return if was_remote {
                        CaptureVerdict::Swallow
                    } else {
                        CaptureVerdict::Pass
                    };
                }
                if was_remote {
                    let mut fx = f64::from(dx) * self.pointer_scale + self.scale_rest.0;
                    let mut fy = f64::from(dy) * self.pointer_scale + self.scale_rest.1;
                    let sdx = fx.trunc() as i32;
                    let sdy = fy.trunc() as i32;
                    fx -= f64::from(sdx);
                    fy -= f64::from(sdy);
                    self.scale_rest = (fx, fy);
                    if sdx == 0 && sdy == 0 {
                        KvmOutput::default()
                    } else {
                        self.engine.pointer_input(sdx, sdy, now)
                    }
                } else {
                    // 跟随系统光标；当目标点 (x + dx, y) 或 (x, y + dy) 越出本机屏幕时，补上外推位移判断越边，
                    // 修复 macOS 快速甩边时系统坐标被提前钳位在距边缘 1–2px 处导致越边被吞的问题。
                    let point = LogicalPoint::new(x.floor() as i64, y.floor() as i64);
                    self.engine.sync_local_pointer(point);
                    // 刚回到本机的 120ms 内仅抑制 1~2px 微抖动造成的回弹越边，不阻挡用户主动外推。
                    let micro_jitter = self
                        .last_switch
                        .is_some_and(|at| at.elapsed() < Duration::from_millis(120))
                        && dx.abs() <= 2
                        && dy.abs() <= 2;
                    let bx = if !micro_jitter
                        && dx != 0
                        && (!self.on_local(x + f64::from(dx.signum()), y)
                            || !self.on_local(x + f64::from(dx), y))
                    {
                        dx
                    } else {
                        0
                    };
                    let by = if !micro_jitter
                        && dy != 0
                        && (!self.on_local(x, y + f64::from(dy.signum()))
                            || !self.on_local(x, y + f64::from(dy)))
                    {
                        dy
                    } else {
                        0
                    };
                    if bx != 0 || by != 0 {
                        self.engine.pointer_input(bx, by, now)
                    } else {
                        KvmOutput::default()
                    }
                }
            }
            CapturedInput::Button { button, pressed } => {
                match MouseButton::from_wire(u32::from(button)) {
                    Ok(b) => self.engine.button(b, pressed),
                    Err(_) => KvmOutput::default(),
                }
            }
            CapturedInput::Wheel { dx, dy } => self.engine.wheel(dx, dy),
            CapturedInput::Key { usage, pressed } => match HidUsage::new(usage) {
                Ok(u) => self.engine.key(u, pressed),
                Err(_) => KvmOutput::default(),
            },
        };
        self.apply(out, platform);
        if was_remote || self.remote_active() {
            CaptureVerdict::Swallow
        } else {
            CaptureVerdict::Pass
        }
    }

    fn primary_remote_display_id(&self) -> u32 {
        self.video_display
            .or_else(|| {
                self.arrangement
                    .as_ref()
                    .and_then(|a| a.remote.iter().find(|s| s.primary).or_else(|| a.remote.first()))
                    .map(|s| s.id)
            })
            .unwrap_or(0)
    }

    /// 手机 / 平板 / Meta Quest 无线键鼠触控板输入：无需桌面全局钩子，直接将触控板、手柄射线与软键盘事件转发到远端。
    pub(crate) fn on_touchpad_input(&mut self, input: VideoInput) {
        if !self.active || self.engine.is_locked() || !self.granted.contains(Capability::Input) {
            return;
        }
        let now = self.now();
        match input {
            VideoInput::PointerMove { x, y } => {
                let display = DisplayId(self.primary_remote_display_id());
                let nx = (x.clamp(0.0, 1.0) * f64::from(u16::MAX)).round() as u16;
                let ny = (y.clamp(0.0, 1.0) * f64::from(u16::MAX)).round() as u16;
                if self.last_sent_pointer == Some((display.0, nx, ny)) {
                    return;
                }
                let ev = InputEvent::PointerAbsolute {
                    display,
                    x: nx,
                    y: ny,
                };
                if self
                    .last_pointer_sent_at
                    .is_some_and(|t| t.elapsed() < POINTER_COALESCE_INTERVAL)
                {
                    self.pending_pointer = Some(ev);
                    return;
                }
                self.pending_pointer = None;
                self.last_sent_pointer = Some((display.0, nx, ny));
                self.last_pointer_sent_at = Some(Instant::now());
                if self.session.send_input(now, ev).is_ok() {
                    self.forwarded += 1;
                }
            }
            VideoInput::Button { button, pressed } => {
                self.flush_pending_pointer(now);
                let Ok(btn) = MouseButton::from_wire(u32::from(button)) else {
                    return;
                };
                let bit = 1u8 << button.saturating_sub(1).min(7);
                if pressed {
                    self.touchpad_buttons |= bit;
                } else {
                    self.touchpad_buttons &= !bit;
                }
                if self
                    .session
                    .send_input(
                        now,
                        InputEvent::Button {
                            button: btn,
                            pressed,
                        },
                    )
                    .is_ok()
                {
                    self.forwarded += 1;
                }
            }
            VideoInput::Wheel { dx, dy } => {
                self.flush_pending_pointer(now);
                let ev = self.keys_for_peer.map(InputEvent::Wheel { dx, dy });
                if self.session.send_input(now, ev).is_ok() {
                    self.forwarded += 1;
                }
            }
            VideoInput::Key { usage, pressed } => {
                self.flush_pending_pointer(now);
                let Ok(raw_u) = HidUsage::new(usage) else {
                    return;
                };
                let ev = self
                    .keys_for_peer
                    .map(InputEvent::Key { usage: raw_u, pressed });
                let mapped = match ev {
                    InputEvent::Key { usage, .. } => usage.get(),
                    _ => usage,
                };
                if pressed {
                    self.touchpad_keys.insert(mapped);
                } else {
                    self.touchpad_keys.remove(&mapped);
                }
                if self.session.send_input(now, ev).is_ok() {
                    self.forwarded += 1;
                }
            }
            VideoInput::Text(text) => {
                self.flush_pending_pointer(now);
                self.send_touchpad_text(&text);
            }
            VideoInput::FocusLost => {
                self.flush_pending_pointer(now);
                let keys: Vec<u16> = std::mem::take(&mut self.touchpad_keys).into_iter().collect();
                for u in keys {
                    if let Ok(hid) = HidUsage::new(u) {
                        let _ = self.session.send_input(
                            now,
                            InputEvent::Key {
                                usage: hid,
                                pressed: false,
                            },
                        );
                    }
                }
                let btns = std::mem::replace(&mut self.touchpad_buttons, 0);
                for b in 1..=5u8 {
                    if btns & (1u8 << (b - 1)) != 0
                        && let Ok(btn) = MouseButton::from_wire(u32::from(b))
                    {
                        let _ = self.session.send_input(
                            now,
                            InputEvent::Button {
                                button: btn,
                                pressed: false,
                            },
                        );
                    }
                }
            }
        }
        self.pump();
    }

    fn send_touchpad_text(&mut self, text: &str) {
        let now = self.now();
        if text.is_empty() {
            return;
        }
        let all_ascii = text.chars().all(|c| touchpad_ascii_to_hid(c).is_some());
        if all_ascii {
            for ch in text.chars() {
                if let Some((usage, shift)) = touchpad_ascii_to_hid(ch)
                    && let Ok(k) = HidUsage::new(usage)
                {
                    if shift {
                        let _ = self.session.send_input(
                            now,
                            InputEvent::Key {
                                usage: HidUsage::LEFT_SHIFT,
                                pressed: true,
                            },
                        );
                    }
                    let _ = self
                        .session
                        .send_input(now, InputEvent::Key { usage: k, pressed: true });
                    let _ = self
                        .session
                        .send_input(now, InputEvent::Key { usage: k, pressed: false });
                    if shift {
                        let _ = self.session.send_input(
                            now,
                            InputEvent::Key {
                                usage: HidUsage::LEFT_SHIFT,
                                pressed: false,
                            },
                        );
                    }
                    self.forwarded += 1;
                }
            }
            return;
        }
        if self.granted.contains(Capability::ClipboardIn)
            && let Some(payload) = rf_session::encode_clipboard_text(text)
        {
            let _ = self.link.send(ChannelKind::Data, payload);
            let mod_u = if self.keys_for_peer.peer == Some(rf_platform::Os::MacOs) {
                0xE3u16
            } else {
                0xE0u16
            };
            if let (Ok(m), Ok(v)) = (HidUsage::new(mod_u), HidUsage::new(0x19)) {
                let _ = self
                    .session
                    .send_input(now, InputEvent::Key { usage: m, pressed: true });
                let _ = self
                    .session
                    .send_input(now, InputEvent::Key { usage: v, pressed: true });
                let _ = self
                    .session
                    .send_input(now, InputEvent::Key { usage: v, pressed: false });
                let _ = self
                    .session
                    .send_input(now, InputEvent::Key { usage: m, pressed: false });
                self.forwarded += 1;
            }
        }
    }

    /// 把拓扑中的对方屏幕编号换回对方系统的显示器编号。
    fn remote_display(&self, id: DisplayId) -> Option<u32> {
        let index = usize::try_from(id.0.checked_sub(REMOTE_BASE)?).ok()?;
        Some(self.arrangement.as_ref()?.remote.get(index)?.id)
    }

    /// 取当前引擎在远端屏幕上的精确绝对坐标，使每次移动都与拓扑严格同步、永不漂移瞬移。
    fn current_remote_absolute(&self) -> Option<InputEvent> {
        let display = self.engine.active_display()?;
        let point = self.engine.pointer()?;
        let info = self.engine.topology().display(display)?;
        let remote_id = self.remote_display(display)?;
        let norm = info.rect().normalize(point);
        Some(InputEvent::PointerAbsolute {
            display: DisplayId(remote_id),
            x: norm.x,
            y: norm.y,
        })
    }

    fn apply(&mut self, out: KvmOutput, platform: &dyn PlatformBackend) {
        let now = self.now();
        let switching = out.switched.is_some();
        for (device, event) in out.forwarded() {
            if device != self.remote_dev {
                continue;
            }
            let event = match event {
                InputEvent::PointerAbsolute { display, x, y } => match self.remote_display(display)
                {
                    Some(id) => InputEvent::PointerAbsolute {
                        display: DisplayId(id),
                        x,
                        y,
                    },
                    None => continue,
                },
                // 桌面 KVM 统一发送精确绝对坐标（与 Synergy / DeskFlow 一致），彻底杜绝相对累积漂移与撞边瞬移。
                InputEvent::PointerRelative { .. } => self
                    .current_remote_absolute()
                    .unwrap_or(event),
                other => self.keys_for_peer.map(other),
            };
            if let InputEvent::PointerAbsolute { display, x, y } = event {
                let coords = (display.0, x, y);
                if self.last_sent_pointer == Some(coords) && self.pending_pointer.is_none() {
                    continue;
                }
                let due = switching
                    || self
                        .last_pointer_sent_at
                        .is_none_or(|t| t.elapsed() >= POINTER_COALESCE_INTERVAL);
                if due {
                    self.pending_pointer = None;
                    self.last_sent_pointer = Some(coords);
                    self.last_pointer_sent_at = Some(Instant::now());
                    if self.session.send_input(now, event).is_ok() {
                        self.forwarded += 1;
                    }
                } else {
                    self.pending_pointer = Some(event);
                }
            } else {
                // 点击、滚轮与按键前立即冲刷暂存光标，保证点击坐标 100% 精准。
                self.flush_pending_pointer(now);
                if self.session.send_input(now, event).is_ok() {
                    self.forwarded += 1;
                }
            }
        }
        if switching {
            self.flush_pending_pointer(now);
            self.last_sent_pointer = None;
        }
        // 回到本机时必须先解冻光标，再归位光标（否则 macOS / Windows 会在解冻瞬间产生巨幅跳变位移）。
        if matches!(out.switched, Some(ActiveTarget::Local)) {
            self.remote_active_flag.store(false, Ordering::Release);
            self.last_switch = Some(Instant::now());
            self.last_freeze_retry = None;
            if self.frozen || self.freeze_attempted {
                let _ = platform.freeze_pointer(false);
                self.frozen = false;
                self.freeze_attempted = false;
            }
        }
        for action in &out.local {
            let LocalAction::WarpPointer { display, x, y } = *action;
            let index = usize::try_from(display.0)
                .ok()
                .and_then(|i| i.checked_sub(1));
            if let Some(s) = index.and_then(|i| self.local.get(i)) {
                let mut px = s.x + f64::from(x) / 65535.0 * (s.w - 1.0);
                let mut py = s.y + f64::from(y) / 65535.0 * (s.h - 1.0);
                // 归位到本机边缘时向屏内退让 2 个逻辑点，防止手部微抖立刻回弹到对方屏幕。
                if s.w > 6.0 {
                    px = px.clamp(s.x + 2.0, s.x + s.w - 3.0);
                }
                if s.h > 6.0 {
                    py = py.clamp(s.y + 2.0, s.y + s.h - 3.0);
                }
                let _ = platform.warp_pointer(px, py);
            }
        }
        match out.switched {
            Some(ActiveTarget::Remote(_)) => {
                self.remote_active_flag
                    .store(self.active, Ordering::Release);
                self.last_switch = Some(Instant::now());
                if !self.frozen {
                    self.freeze_attempted = true;
                    self.frozen = platform.freeze_pointer(true).is_ok();
                    self.last_freeze_retry = Some(Instant::now());
                }
                self.sync_video_stream();
                self.wake_ui();
            }
            Some(ActiveTarget::Local) => {
                self.sync_video_stream();
                self.wake_ui();
                if self.stale {
                    self.rebuild();
                }
            }
            None => {
                // 远端多显示器间跨屏移动时，无缝切屏画面自动跟随当前光标所在的远端显示器。
                if self.remote_screen_mode && self.remote_active() {
                    self.sync_video_stream();
                }
            }
        }
        self.pump();
    }

    /// 回到本机：释放对方按住的键，恢复本机光标。
    pub(crate) fn return_local(&mut self, platform: &dyn PlatformBackend) {
        let out = self.engine.force_local();
        self.apply(out, platform);
        self.remote_active_flag.store(false, Ordering::Release);
        self.last_freeze_retry = None;
        if self.frozen || self.freeze_attempted {
            let _ = platform.freeze_pointer(false);
            self.frozen = false;
            self.freeze_attempted = false;
        }
    }

    /// 主动断开。
    pub(crate) fn disconnect(&mut self, platform: &dyn PlatformBackend) {
        self.return_local(platform);
        self.video_release_pending = true;
        self.video_paused_since = None;
        self.session.close(CloseReason::LocalDisconnect);
        self.pump();
        self.link.close();
        self.active = false;
        self.remote_active_flag.store(false, Ordering::Release);
        self.closed.get_or_insert_with(|| "已断开".to_owned());
    }

    pub(crate) fn link(&self) -> &Link {
        &self.link
    }

    pub(crate) fn link_arc(&self) -> Arc<Link> {
        self.link.clone()
    }
}

impl Drop for ControllerCore {
    fn drop(&mut self) {
        self.remote_active_flag.store(false, Ordering::Release);
    }
}

/// 在 `ControllerCore` 互斥锁之外执行双向剪贴板同步，避免 Windows `OpenClipboard` 等慢速系统调用拖住键盘钩子。
pub(crate) fn sync_clipboard(
    sync: &mut Option<ClipboardSync>,
    link: &Link,
    granted: CapabilitySet,
    incoming: Vec<Vec<u8>>,
    platform: &dyn PlatformBackend,
) {
    let enabled = granted.contains(Capability::ClipboardIn)
        || granted.contains(Capability::ClipboardOut);
    if !enabled {
        return;
    }
    if sync.is_none() {
        *sync = ClipboardSync::new(platform);
    }
    let Some(c) = sync.as_mut() else {
        return;
    };
    if granted.contains(Capability::ClipboardOut) {
        for payload in incoming {
            c.apply(platform, &payload);
        }
    }
    if granted.contains(Capability::ClipboardIn) {
        for msg in c.poll_frames(platform) {
            let _ = link.send(ChannelKind::Data, msg);
        }
    }
}

/// US-QWERTY ASCII 字符到 `(HID usage, 是否需要 Shift)` 的映射（供移动/XR 无线触控板键盘输入）。
fn touchpad_ascii_to_hid(ch: char) -> Option<(u16, bool)> {
    match ch {
        'a'..='z' => Some((0x04 + (ch as u16 - b'a' as u16), false)),
        'A'..='Z' => Some((0x04 + (ch as u16 - b'A' as u16), true)),
        '1'..='9' => Some((0x1E + (ch as u16 - b'1' as u16), false)),
        '0' => Some((0x27, false)),
        '\n' | '\r' => Some((0x28, false)),
        '\x08' => Some((0x2A, false)),
        '\t' => Some((0x2B, false)),
        ' ' => Some((0x2C, false)),
        '-' => Some((0x2D, false)),
        '_' => Some((0x2D, true)),
        '=' => Some((0x2E, false)),
        '+' => Some((0x2E, true)),
        '[' => Some((0x2F, false)),
        '{' => Some((0x2F, true)),
        ']' => Some((0x30, false)),
        '}' => Some((0x30, true)),
        '\\' => Some((0x31, false)),
        '|' => Some((0x31, true)),
        ';' => Some((0x33, false)),
        ':' => Some((0x33, true)),
        '\'' => Some((0x34, false)),
        '"' => Some((0x34, true)),
        '`' => Some((0x35, false)),
        '~' => Some((0x35, true)),
        ',' => Some((0x36, false)),
        '<' => Some((0x36, true)),
        '.' => Some((0x37, false)),
        '>' => Some((0x37, true)),
        '/' => Some((0x38, false)),
        '?' => Some((0x38, true)),
        '!' => Some((0x1E, true)),
        '@' => Some((0x1F, true)),
        '#' => Some((0x20, true)),
        '$' => Some((0x21, true)),
        '%' => Some((0x22, true)),
        '^' => Some((0x23, true)),
        '&' => Some((0x24, true)),
        '*' => Some((0x25, true)),
        '(' => Some((0x26, true)),
        ')' => Some((0x27, true)),
        _ => None,
    }
}
