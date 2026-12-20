//! 控制端多远端集线器：全局捕获本机键鼠，在单一共享 [`KvmEngine`] 上按 [`DeviceId`] 路由，
//! 同时保持多台远端设备在线，支持 A↔B↔C 任意越边切换、单台掉线隔离与焦点路由。
//!
//! - 统一桌面由本机全部屏幕与所有在线远端设备的屏幕组组成，每个远端组可独立拖动与吸附；
//! - 光标在本机时，本机多屏之间的移动由系统完成，引擎只跟随真实光标；越过与某台远端屏幕相邻的边即
//!   冻结本机光标并将全部键鼠只发往该焦点设备；
//! - 在远端 B 与远端 C 之间直接越边时，引擎在同一次切换输出中先释放 B 上按住的所有键鼠，
//!   再把焦点与初始绝对坐标切到 C，全程保持本机光标冻结不回弹；
//! - 切换、紧急热键（`Ctrl+Alt+Esc` / `⌃⌥Esc`）或单台断线时，按设备粒度释放按键，其余在线设备不受影响。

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
use rf_link::{ChannelKind, Fingerprint, Link, LinkEvent, PathKind};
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

use crate::layout::{Layout, SnapSide};

/// 单台控制端同时保持在线的远端键鼠共享设备上限。
pub(crate) const MAX_KVM_PEERS: usize = 8;

/// 拓扑中远端屏幕编号：`((slot as u32) << 16) | idx`，本机屏幕从 1 开始编号。
const SLOT_SHIFT: u32 = 16;
const DISPLAY_IDX_MASK: u32 = 0xFFFF;

fn remote_display_id(slot: u32, idx: usize) -> Option<DisplayId> {
    if slot == 0 || slot > MAX_KVM_PEERS as u32 {
        return None;
    }
    let idx_u32 = u32::try_from(idx).ok()?;
    if idx_u32 > DISPLAY_IDX_MASK {
        return None;
    }
    Some(DisplayId((slot << SLOT_SHIFT) | idx_u32))
}

fn split_remote_id(id: DisplayId) -> Option<(u32, usize)> {
    let slot = id.0 >> SLOT_SHIFT;
    if slot == 0 {
        return None;
    }
    Some((slot, (id.0 & DISPLAY_IDX_MASK) as usize))
}

/// 高频鼠标（如 1000Hz 游戏鼠标）移动合批发送最小间隔：约 166Hz，兼顾丝滑跟手与 6 倍网络减负。
const POINTER_COALESCE_INTERVAL: Duration = Duration::from_millis(6);
/// 切回本机暂停远端画面超过该时长后，释放控制端解码缓冲与视频表面内存。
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
    local: &[Screen],
    peers: &[(DeviceId, u32, Vec<Screen>)],
    dwell_ms: u64,
) -> Option<KvmEngine> {
    let extra: usize = peers.iter().map(|(_, _, screens)| screens.len()).sum();
    let mut displays = Vec::with_capacity(local.len() + extra);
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
    for (dev, slot, screens) in peers {
        for (j, s) in screens.iter().enumerate() {
            let id = remote_display_id(*slot, j)?;
            displays.push(DisplayInfo::new(
                id,
                *dev,
                rect(s)?,
                DisplayScale::NORMAL,
                Rotation::None,
            ));
        }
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
            self.surface.clear();
            self.size = (0, 0);
            self.seq = 0;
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
    pub(crate) target: Option<DeviceId>,
    pub(crate) want_video: bool,
    pub(crate) reset_gen: u64,
    pub(crate) release_memory: bool,
}

struct PendingInputRx {
    rx: mpsc::Receiver<CapturedInput>,
    queued: Arc<AtomicUsize>,
}

/// 供 OS 全局键鼠钩子（`CGEventTap` / `WH_MOUSE_LL` / `WH_KEYBOARD_LL`）使用的零阻塞分发器。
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

enum PeerSignal {
    InputReset,
    Activated,
    Closed,
}

/// 单个远端被控设备的会话状态。
pub(crate) struct PeerCtl {
    pub(crate) dev: DeviceId,
    pub(crate) slot: u32,
    pub(crate) label: String,
    pub(crate) link: Arc<Link>,
    pub(crate) session: ControllerSession,
    saved_offset: Option<(f64, f64)>,
    pub(crate) active: bool,
    pub(crate) ever_active: bool,
    pub(crate) awaiting_consent: bool,
    pub(crate) closed: Option<String>,
    lost: Option<String>,
    pub(crate) granted: CapabilitySet,
    incoming_clipboard: Vec<Vec<u8>>,
    pub(crate) outbox: Outbox,
    keys_for_peer: PeerKeys,
    pub(crate) remote_settings: Option<RemoteSettingsSnapshot>,
    pub(crate) remote_settings_relay: String,
    pub(crate) remote_settings_feedback: Option<(bool, String)>,
    pub(crate) video_display: Option<u32>,
    video_paused: bool,
    video_paused_since: Option<Instant>,
    last_sent_pointer: Option<(u32, u16, u16)>,
    pending_pointer: Option<InputEvent>,
    last_pointer_sent_at: Option<Instant>,
    pub(crate) peer_privacy_supported: bool,
    pub(crate) peer_privacy_active: bool,
    pub(crate) peer_privacy_pending: Option<(bool, Instant)>,
    pending_privacy_toast: Option<String>,
    pub(crate) peer_sleep_on_disconnect: bool,
    pub(crate) peer_capture_error: Option<String>,
    pending_capture_toast: Option<String>,
    pub(crate) forwarded: u64,
}

impl PeerCtl {
    fn new(
        dev: DeviceId,
        slot: u32,
        label: String,
        link: Arc<Link>,
        saved_offset: Option<(f64, f64)>,
        keymap: KeymapConfig,
    ) -> Self {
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
        Self {
            dev,
            slot,
            label,
            link,
            session,
            saved_offset,
            active: false,
            ever_active: false,
            awaiting_consent: false,
            closed: None,
            lost: None,
            granted: CapabilitySet::EMPTY,
            incoming_clipboard: Vec::new(),
            outbox: Outbox::default(),
            keys_for_peer: {
                let mut k = PeerKeys::default();
                k.set_config(keymap);
                k
            },
            remote_settings: None,
            remote_settings_relay: String::new(),
            remote_settings_feedback: None,
            video_display: None,
            video_paused: true,
            video_paused_since: None,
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
            forwarded: 0,
        }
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

    fn pump(&mut self, keymap: KeymapConfig, has_h264_decoder: bool) -> Vec<PeerSignal> {
        let mut signals = Vec::new();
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
                        PeerKeys::with_config(&negotiated.peer_platform, keymap);
                    self.awaiting_consent = false;
                    self.granted = granted;
                    self.active = granted.contains(Capability::Input);
                    if self.active {
                        self.ever_active = true;
                        if granted.contains(Capability::View) {
                            let caps = if has_h264_decoder {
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
                        }
                        signals.push(PeerSignal::Activated);
                    } else {
                        let reason = "对方没有授予键鼠控制权限".to_owned();
                        self.closed = Some(reason);
                        signals.push(PeerSignal::Closed);
                    }
                }
                ControllerOutput::InputReset { .. } => {
                    signals.push(PeerSignal::InputReset);
                }
                ControllerOutput::Closed { reason } => {
                    self.active = false;
                    self.awaiting_consent = false;
                    let text = match &self.lost {
                        Some(detail) if reason == CloseReason::TransportLost => {
                            format!("连接中断：{detail}")
                        }
                        _ => close_text(reason),
                    };
                    self.closed = Some(text);
                    signals.push(PeerSignal::Closed);
                }
            }
        }
        signals
    }
}

/// 供界面展示的单台远端会话摘要。
#[derive(Debug, Clone)]
pub(crate) struct PeerSummary {
    pub(crate) dev: DeviceId,
    pub(crate) slot: u32,
    pub(crate) label: String,
    pub(crate) fp: Fingerprint,
    pub(crate) ip: String,
    pub(crate) path: &'static str,
    pub(crate) code: String,
    pub(crate) active: bool,
    pub(crate) awaiting_consent: bool,
    pub(crate) is_target: bool,
    pub(crate) is_selected: bool,
}

/// 已关闭（掉线或主动断开）的远端会话记录，交由插件层处理自动重连与资源回收。
#[derive(Debug, Clone)]
pub(crate) struct ClosedPeer {
    pub(crate) dev: DeviceId,
    pub(crate) fp: Fingerprint,
    pub(crate) label: String,
    pub(crate) reason: String,
    pub(crate) ever_active: bool,
    pub(crate) remote_addr: std::net::SocketAddr,
    pub(crate) path_kind: PathKind,
    pub(crate) user_initiated: bool,
}

/// 远程无缝切屏叠加层元数据：`(对端指纹, 对端 IP, 边缘返回提示, 隐私防窥中, 触屏远端零延迟光标归一化坐标)`。
pub(crate) type RemoteOverlayMeta = (Fingerprint, String, &'static str, bool, Option<(f32, f32)>);

/// 供锁外执行的单台对端剪贴板同步任务。
pub(crate) type ClipboardWorkItem = (DeviceId, Arc<Link>, CapabilitySet, Vec<Vec<u8>>);

type RemoteDisplayUpdate = (u32, String, Option<(f64, f64)>, Vec<Screen>);

/// 控制端多远端集线器（被全局捕获线程和界面线程共享，锁内操作均为微秒级）。
pub(crate) struct ControllerCore {
    engine: KvmEngine,
    local_dev: DeviceId,
    local: Vec<Screen>,
    layout: Layout,
    peers: Vec<PeerCtl>,
    selected: Option<DeviceId>,
    closed_peers: Vec<ClosedPeer>,
    stale: bool,
    start: Instant,
    frozen: bool,
    freeze_attempted: bool,
    last_freeze_retry: Option<Instant>,
    remote_active_flag: Arc<AtomicBool>,
    pending_inputs: Option<PendingInputRx>,
    last_switch: Option<Instant>,
    pub(crate) layout_error: Option<String>,
    pub(crate) keymap: KeymapConfig,
    dwell_ms: u64,
    pointer_scale: f64,
    scale_rest: (f64, f64),
    pub(crate) remote_screen_mode: bool,
    direct_control_mode: bool,
    touchpad_keys: std::collections::BTreeSet<u16>,
    touchpad_buttons: u8,
    has_h264_decoder: bool,
    last_video_peer: Option<DeviceId>,
    video_reset_gen: u64,
    video_release_pending: bool,
    waker: Option<Waker>,
}

impl ControllerCore {
    /// 创建多远端键鼠共享集线器（0 台远端也合法，拓扑仅含本机屏幕）。
    pub(crate) fn new_hub(
        local: Vec<Screen>,
        local_fp: Fingerprint,
        has_h264_decoder: bool,
    ) -> Option<Self> {
        let local_dev = device_id(local_fp)?;
        if local.is_empty() {
            return None;
        }
        let engine = build_engine(local_dev, &local, &[], 0)?;
        Some(Self {
            engine,
            local_dev,
            layout: Layout::new(local.clone()),
            local,
            peers: Vec::new(),
            selected: None,
            closed_peers: Vec::new(),
            stale: false,
            start: Instant::now(),
            frozen: false,
            freeze_attempted: false,
            last_freeze_retry: None,
            remote_active_flag: Arc::new(AtomicBool::new(false)),
            pending_inputs: None,
            last_switch: None,
            layout_error: None,
            keymap: KeymapConfig::default(),
            dwell_ms: 0,
            pointer_scale: 1.0,
            scale_rest: (0.0, 0.0),
            remote_screen_mode: false,
            direct_control_mode: false,
            touchpad_keys: std::collections::BTreeSet::new(),
            touchpad_buttons: 0,
            has_h264_decoder,
            last_video_peer: None,
            video_reset_gen: 0,
            video_release_pending: false,
            waker: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn new(
        link: Arc<Link>,
        local: Vec<Screen>,
        local_fp: Fingerprint,
        saved_offset: Option<(f64, f64)>,
    ) -> Option<Self> {
        Self::with_h264_decoder(link, local, local_fp, saved_offset, local_media().decoder.is_some())
    }

    #[cfg(test)]
    pub(crate) fn with_h264_decoder(
        link: Arc<Link>,
        local: Vec<Screen>,
        local_fp: Fingerprint,
        saved_offset: Option<(f64, f64)>,
        has_h264_decoder: bool,
    ) -> Option<Self> {
        let mut hub = Self::new_hub(local, local_fp, has_h264_decoder)?;
        let label = link.remote_addr().ip().to_string();
        hub.add_peer(link, label, saved_offset).ok()?;
        Some(hub)
    }

    fn alloc_slot(&self) -> Option<u32> {
        (1..=MAX_KVM_PEERS as u32).find(|&s| !self.peers.iter().any(|p| p.slot == s))
    }

    /// 向集线器新增一条远端键鼠共享会话（支持同时保持最多 [`MAX_KVM_PEERS`] 台在线）。
    pub(crate) fn add_peer(
        &mut self,
        link: Arc<Link>,
        label: String,
        saved_offset: Option<(f64, f64)>,
    ) -> Result<DeviceId, String> {
        let dev = device_id(link.peer_fingerprint())
            .ok_or_else(|| "无法生成对端设备标识".to_owned())?;
        if let Some(existing) = self.peers.iter().find(|p| p.dev == dev) {
            if existing.closed.is_none() {
                return Err("该设备已在键鼠共享中".to_owned());
            }
            // 先清理已关闭的旧实例。
            let closed_fp = existing.link.peer_fingerprint();
            let slot = existing.slot;
            self.peers.retain(|p| p.dev != dev);
            self.layout.remove_group(slot);
            let _ = closed_fp;
        }
        let slot = self
            .alloc_slot()
            .ok_or_else(|| format!("同时连接的键鼠共享设备已达上限（{MAX_KVM_PEERS} 台）"))?;
        let mut peer = PeerCtl::new(dev, slot, label, link, saved_offset, self.keymap);
        let signals = peer.pump(self.keymap, self.has_h264_decoder);
        self.peers.push(peer);
        if self.selected.is_none() {
            self.selected = Some(dev);
        }
        self.handle_peer_signals(dev, signals, false);
        Ok(dev)
    }

    pub(crate) fn peer_count(&self) -> usize {
        self.peers.len()
    }

    #[cfg(test)]
    pub(crate) fn peer_devices(&self) -> Vec<DeviceId> {
        self.peers.iter().map(|p| p.dev).collect()
    }

    pub(crate) fn peer_fp(&self, dev: DeviceId) -> Option<Fingerprint> {
        self.peers
            .iter()
            .find(|p| p.dev == dev)
            .map(|p| p.link.peer_fingerprint())
    }

    pub(crate) fn links(&self) -> Vec<(DeviceId, Arc<Link>)> {
        self.peers.iter().map(|p| (p.dev, p.link.clone())).collect()
    }

    pub(crate) fn peer_link(&self, dev: DeviceId) -> Option<Arc<Link>> {
        self.peers.iter().find(|p| p.dev == dev).map(|p| p.link.clone())
    }

    pub(crate) fn selected_peer(&self) -> Option<DeviceId> {
        self.selected
            .filter(|d| self.peers.iter().any(|p| p.dev == *d))
            .or_else(|| self.peers.first().map(|p| p.dev))
    }

    pub(crate) fn select_peer(&mut self, dev: DeviceId) {
        if self.peers.iter().any(|p| p.dev == dev) {
            self.selected = Some(dev);
            self.sync_video_stream();
            self.wake_ui();
        }
    }

    pub(crate) fn selected_peer_ref(&self) -> Option<&PeerCtl> {
        let dev = self.selected_peer()?;
        self.peers.iter().find(|p| p.dev == dev)
    }

    fn selected_peer_mut(&mut self) -> Option<&mut PeerCtl> {
        let dev = self.selected_peer()?;
        self.peers.iter_mut().find(|p| p.dev == dev)
    }

    pub(crate) fn peer_ref(&self, dev: DeviceId) -> Option<&PeerCtl> {
        self.peers.iter().find(|p| p.dev == dev)
    }

    #[cfg(test)]
    pub(crate) fn selected_link(&self) -> Option<Arc<Link>> {
        self.selected_peer_ref().map(|p| p.link.clone())
    }

    #[cfg(test)]
    pub(crate) fn active_target(&self) -> ActiveTarget {
        self.engine.target()
    }

    pub(crate) fn any_active(&self) -> bool {
        self.peers.iter().any(|p| p.active)
    }

    pub(crate) fn peer_summaries(&self) -> Vec<PeerSummary> {
        let target_dev = self.engine.target().device();
        let selected = self.selected_peer();
        self.peers
            .iter()
            .map(|p| PeerSummary {
                dev: p.dev,
                slot: p.slot,
                label: p.label.clone(),
                fp: p.link.peer_fingerprint(),
                ip: p.link.remote_addr().ip().to_string(),
                path: p.link.path_kind().label(),
                code: p.link.verification_code(),
                active: p.active,
                awaiting_consent: p.awaiting_consent,
                is_target: target_dev == Some(p.dev),
                is_selected: selected == Some(p.dev),
            })
            .collect()
    }

    pub(crate) fn peer_summary_by_fp(&self, fp_hex: &str) -> Option<(usize, PeerSummary)> {
        self.peer_summaries()
            .into_iter()
            .enumerate()
            .find(|(_, s)| rf_personal::fingerprint_hex(s.fp) == fp_hex)
    }

    pub(crate) fn take_closed_peers(&mut self) -> Vec<ClosedPeer> {
        std::mem::take(&mut self.closed_peers)
    }

    fn now(&self) -> u64 {
        self.start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    /// 当前是否在控制任意远端（桌面端为光标越边进入某远端，移动端/XR 无线触控板模式下未锁定且焦点远端活跃）。
    pub(crate) fn remote_active(&self) -> bool {
        !self.engine.target().is_local()
            || (self.direct_control_mode
                && self.selected_peer_ref().is_some_and(|p| p.active)
                && !self.engine.is_locked())
    }

    pub(crate) fn set_direct_control_mode(&mut self, on: bool) {
        self.direct_control_mode = on;
        self.sync_remote_flag();
        self.sync_video_stream();
    }

    pub(crate) fn peer_os(&self) -> Option<rf_platform::Os> {
        self.selected_peer_ref().and_then(|p| p.keys_for_peer.peer)
    }

    fn sync_remote_flag(&self) {
        self.remote_active_flag
            .store(self.any_active() && self.remote_active(), Ordering::Release);
    }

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

    pub(crate) fn is_locked(&self) -> bool {
        self.engine.is_locked()
    }

    pub(crate) fn set_locked(&mut self, locked: bool, platform: &dyn PlatformBackend) {
        if locked && self.remote_active() {
            self.return_local(platform);
        }
        self.engine.set_locked(locked);
        self.sync_remote_flag();
        self.sync_video_stream();
    }

    pub(crate) fn set_dwell_ms(&mut self, dwell_ms: u64) {
        self.dwell_ms = dwell_ms;
        self.rebuild();
    }

    pub(crate) fn set_keymap(&mut self, keymap: KeymapConfig) {
        self.keymap = keymap;
        for p in &mut self.peers {
            p.keys_for_peer.set_config(keymap);
        }
    }

    pub(crate) fn set_pointer_scale_pct(&mut self, pct: u16) {
        self.pointer_scale = f64::from(pct.clamp(50, 200)) / 100.0;
        self.scale_rest = (0.0, 0.0);
    }

    pub(crate) fn set_waker(&mut self, waker: Option<Waker>) {
        self.waker = waker;
    }

    pub(crate) fn set_remote_screen_mode(&mut self, on: bool) {
        self.remote_screen_mode = on;
        if !on {
            self.video_release_pending = true;
            for p in &mut self.peers {
                p.video_paused_since = None;
            }
        }
        self.sync_video_stream();
        self.wake_ui();
    }

    pub(crate) fn video_peer(&self) -> Option<DeviceId> {
        if !self.remote_screen_mode && !self.direct_control_mode {
            return None;
        }
        if let ActiveTarget::Remote(dev) = self.engine.target() {
            return self.peers.iter().any(|p| p.dev == dev && p.active).then_some(dev);
        }
        if self.direct_control_mode && !self.engine.is_locked() {
            return self.selected_peer_ref().filter(|p| p.active).map(|p| p.dev);
        }
        None
    }

    pub(crate) fn take_video_directive(&mut self) -> VideoDecodeDirective {
        let release_memory = std::mem::take(&mut self.video_release_pending);
        let target = self.video_peer();
        let want_video = target.is_some()
            && self.remote_screen_mode
            && self.remote_active()
            && target.is_some_and(|d| self.peer_ref(d).is_some_and(|p| p.active));
        VideoDecodeDirective {
            target,
            want_video,
            reset_gen: self.video_reset_gen,
            release_memory,
        }
    }

    pub(crate) fn supports_remote_screen(&self) -> bool {
        self.selected_peer_ref()
            .is_some_and(|p| p.granted.contains(Capability::View))
    }

    fn wake_ui(&self) {
        if let Some(w) = &self.waker {
            w();
        }
    }

    fn sync_video_stream(&mut self) {
        let want_peer = if self.remote_screen_mode && self.remote_active() {
            self.video_peer()
        } else {
            None
        };
        if want_peer != self.last_video_peer {
            self.last_video_peer = want_peer;
            self.video_reset_gen = self.video_reset_gen.wrapping_add(1);
        }
        let active_remote_disp = want_peer.and_then(|dev| {
            self.engine
                .active_display()
                .and_then(|d| {
                    let (slot, _) = split_remote_id(d)?;
                    let p = self.peers.iter().find(|p| p.slot == slot)?;
                    (p.dev == dev).then(|| self.remote_display(d)).flatten()
                })
                .or_else(|| {
                    self.direct_control_mode
                        .then(|| self.primary_remote_display_id(dev))
                })
        });
        for p in &mut self.peers {
            if !p.active || !p.granted.contains(Capability::View) {
                continue;
            }
            if want_peer == Some(p.dev) {
                if let Some(remote_id) = active_remote_disp
                    && p.video_display != Some(remote_id)
                {
                    p.video_display = Some(remote_id);
                    self.video_reset_gen = self.video_reset_gen.wrapping_add(1);
                    let _ = p.link.send(ChannelKind::Data, encode_select(remote_id));
                    let _ = p.link.send(ChannelKind::Data, encode_keyframe_request());
                }
                if p.video_paused {
                    p.video_paused = false;
                    p.video_paused_since = None;
                    let _ = p.link.send(ChannelKind::Data, encode_pause(false));
                    let _ = p.link.send(ChannelKind::Data, encode_keyframe_request());
                }
            } else if !p.video_paused {
                p.video_paused = true;
                p.video_paused_since = Some(Instant::now());
                let _ = p.link.send(ChannelKind::Data, encode_pause(true));
            }
        }
    }

    fn return_edge_hint(&self, slot: u32) -> &'static str {
        let Some(g) = self.layout.group(slot) else {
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
        let remote = g.placed();
        let (Some((lx, ly)), Some((rx, ry))) = (center(&self.layout.local), center(&remote)) else {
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

    pub(crate) fn remote_overlay_meta(&self) -> Option<RemoteOverlayMeta> {
        if self.direct_control_mode || !self.remote_screen_mode || !self.remote_active() {
            return None;
        }
        let dev = self.video_peer()?;
        let peer = self.peer_ref(dev)?;
        if !peer.active || !peer.granted.contains(Capability::View) {
            return None;
        }
        let cursor_norm = if matches!(
            peer.keys_for_peer.peer,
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
            peer.link.peer_fingerprint(),
            peer.link.remote_addr().ip().to_string(),
            self.return_edge_hint(peer.slot),
            peer.peer_privacy_active,
            cursor_norm,
        ))
    }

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

    pub(crate) fn take_toasts(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        for p in &mut self.peers {
            if let Some((_, msg)) = p.remote_settings_feedback.take() {
                out.push(msg);
            }
            if let Some(msg) = p.pending_capture_toast.take() {
                out.push(msg);
            }
            if let Some(msg) = p.pending_privacy_toast.take() {
                out.push(msg);
            }
        }
        out
    }

    pub(crate) fn set_peer_privacy(&mut self, enabled: bool) {
        let Some(p) = self.selected_peer_mut() else {
            return;
        };
        if !p.active {
            return;
        }
        if let Some((want, at)) = p.peer_privacy_pending
            && want == enabled
            && at.elapsed() < Duration::from_secs(2)
        {
            return;
        }
        p.peer_privacy_pending = Some((enabled, Instant::now()));
        if let Err(e) = p.link.send(ChannelKind::Data, encode_privacy_set(enabled)) {
            p.peer_privacy_pending = None;
            p.pending_privacy_toast = Some(format!("发送黑屏防窥指令失败：{e}"));
        }
        self.wake_ui();
    }

    pub(crate) fn set_peer_sleep_on_disconnect(&mut self, enabled: bool) {
        if let Some(p) = self.selected_peer_mut()
            && p.active
        {
            p.peer_sleep_on_disconnect = enabled;
            let _ = p
                .link
                .send(ChannelKind::Data, encode_sleep_on_disconnect_set(enabled));
        }
    }

    pub(crate) fn request_remote_settings(&mut self) {
        if let Some(p) = self.selected_peer_mut()
            && p.active
        {
            let _ = p
                .link
                .send(ChannelKind::Data, encode_remote_settings_get());
        }
    }

    pub(crate) fn update_remote_settings(&mut self, patch: RemoteSettingsPatch) {
        if let Some(p) = self.selected_peer_mut()
            && p.active
        {
            let _ = p
                .link
                .send(ChannelKind::Data, encode_remote_settings_update(&patch));
        }
    }

    pub(crate) fn set_selected_relay_draft(&mut self, value: String) {
        if let Some(p) = self.selected_peer_mut() {
            p.remote_settings_relay = value;
        }
    }

    fn handle_peer_signals(&mut self, dev: DeviceId, signals: Vec<PeerSignal>, _user: bool) {
        for sig in signals {
            match sig {
                PeerSignal::InputReset => self.engine.forget_remote(dev),
                PeerSignal::Activated => {
                    if self.direct_control_mode && self.selected_peer() == Some(dev) {
                        self.sync_remote_flag();
                        self.sync_video_stream();
                    }
                }
                PeerSignal::Closed => {}
            }
        }
    }

    fn teardown_peer(
        &mut self,
        dev: DeviceId,
        platform: &dyn PlatformBackend,
        reason: String,
        user_initiated: bool,
    ) {
        let Some(pos) = self.peers.iter().position(|p| p.dev == dev) else {
            return;
        };
        let slot = self.peers[pos].slot;
        let out = self.engine.disconnect_device(dev);
        self.apply(out, platform);
        let disp_count = self.layout.group(slot).map_or(0, |g| g.remote.len());
        self.layout.remove_group(slot);
        if self.remote_active() {
            for j in 0..disp_count {
                if let Some(id) = remote_display_id(slot, j)
                    && let Ok(rm_out) = self.engine.remove_display(id)
                {
                    self.apply(rm_out, platform);
                }
            }
            self.stale = true;
        }
        let peer = self.peers.remove(pos);
        self.closed_peers.push(ClosedPeer {
            dev,
            fp: peer.link.peer_fingerprint(),
            label: peer.label,
            reason,
            ever_active: peer.ever_active,
            remote_addr: peer.link.remote_addr(),
            path_kind: peer.link.path_kind(),
            user_initiated,
        });
        if self.selected == Some(dev) {
            self.selected = self.peers.first().map(|p| p.dev);
        }
        if !self.remote_active() {
            self.rebuild();
        }
        self.sync_remote_flag();
        self.sync_video_stream();
        self.wake_ui();
    }

    /// 主动断开单台远端设备（其余在线设备不受影响）。
    pub(crate) fn remove_peer(&mut self, dev: DeviceId, platform: &dyn PlatformBackend) {
        let (close_out, link) = {
            let Some(p) = self.peers.iter_mut().find(|p| p.dev == dev) else {
                return;
            };
            p.session.close(CloseReason::LocalDisconnect);
            let signals = p.pump(self.keymap, self.has_h264_decoder);
            (signals, p.link.clone())
        };
        let _ = close_out;
        link.close();
        self.teardown_peer(dev, platform, "已断开".to_owned(), true);
    }

    /// 主动断开全部远端设备。
    pub(crate) fn disconnect_all(&mut self, platform: &dyn PlatformBackend) {
        self.return_local(platform);
        self.video_release_pending = true;
        let devs: Vec<DeviceId> = self.peers.iter().map(|p| p.dev).collect();
        for dev in devs {
            self.remove_peer(dev, platform);
        }
        self.remote_active_flag.store(false, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn disconnect(&mut self, platform: &dyn PlatformBackend) {
        self.disconnect_all(platform);
    }

    /// 按当前多组排列重建共享越边拓扑（控制远端期间推迟到回到本机）。
    fn rebuild(&mut self) {
        if self.remote_active() {
            self.stale = true;
            return;
        }
        self.stale = false;
        let placed_peers: Vec<(DeviceId, u32, Vec<Screen>)> = self
            .peers
            .iter()
            .filter(|p| p.active)
            .filter_map(|p| {
                let g = self.layout.group(p.slot)?;
                (!g.remote.is_empty()).then(|| (p.dev, p.slot, g.placed()))
            })
            .collect();
        let locked = self.engine.is_locked();
        match build_engine(self.local_dev, &self.local, &placed_peers, self.dwell_ms) {
            Some(mut engine) => {
                engine.set_locked(locked);
                self.engine = engine;
                self.layout_error = None;
                self.sync_remote_flag();
            }
            None => self.layout_error = Some("屏幕排列无效，请重新拖动对方屏幕".to_owned()),
        }
    }

    #[cfg(test)]
    pub(crate) fn layout(&self) -> &Layout {
        &self.layout
    }

    pub(crate) fn arrange_view(&self) -> Option<ArrangeView> {
        if self.layout.groups.is_empty() {
            return None;
        }
        let active_group = match self.engine.target() {
            ActiveTarget::Local => Some(0),
            ActiveTarget::Remote(dev) => self.peer_ref(dev).map(|p| p.slot),
        };
        let mut view = self.layout.view(active_group);
        view.cursor = self.engine.pointer().map(|p| (p.x as f64, p.y as f64));
        Some(view)
    }

    pub(crate) fn drag(&mut self, group: u32, dx: f64, dy: f64) {
        if group == 0 {
            return;
        }
        self.layout.drag(group, dx, dy);
    }

    pub(crate) fn drop_arrangement(&mut self, group: u32) -> Option<(Fingerprint, (f64, f64))> {
        if group == 0 {
            return None;
        }
        self.layout.snap(group);
        let offset = self.layout.group(group)?.offset;
        let fp = self
            .peers
            .iter()
            .find(|p| p.slot == group)
            .map(|p| p.link.peer_fingerprint())?;
        self.rebuild();
        Some((fp, offset))
    }

    pub(crate) fn snap_side(&mut self, side: SnapSide) -> Option<(Fingerprint, (f64, f64))> {
        let p = self.selected_peer_ref()?;
        let slot = p.slot;
        let fp = p.link.peer_fingerprint();
        let offset = self.layout.snap_to(slot, side)?;
        self.rebuild();
        Some((fp, offset))
    }

    pub(crate) fn set_local(&mut self, local: Vec<Screen>) {
        if local.is_empty() || local == self.local {
            return;
        }
        self.local = local.clone();
        self.layout.set_local(local);
        self.rebuild();
    }

    pub(crate) fn on_link(
        &mut self,
        dev: DeviceId,
        event: LinkEvent,
        platform: &dyn PlatformBackend,
    ) {
        let now = self.now();
        let mut remote_displays_update: Option<RemoteDisplayUpdate> = None;
        let mut need_return_local = false;
        let mut wake = false;
        let signals = {
            let Some(p) = self.peers.iter_mut().find(|p| p.dev == dev) else {
                return;
            };
            match event {
                LinkEvent::Frame {
                    kind: ChannelKind::Control,
                    payload,
                } => {
                    if let Some(msg) = wire::decode_control(&payload) {
                        let is_close = matches!(msg.body, Some(Control::Close(_)));
                        p.session.handle_control(now, msg);
                        if is_close && self.engine.target() == ActiveTarget::Remote(dev) {
                            need_return_local = true;
                        }
                    }
                }
                LinkEvent::Frame {
                    kind: ChannelKind::Video,
                    ..
                } => {}
                LinkEvent::Frame {
                    kind: ChannelKind::Data,
                    payload,
                } if is_clipboard_message(&payload) => {
                    if p.granted.contains(Capability::ClipboardOut) {
                        if p.incoming_clipboard.len() >= 32 {
                            p.incoming_clipboard.remove(0);
                        }
                        p.incoming_clipboard.push(payload);
                    }
                }
                LinkEvent::Frame {
                    kind: ChannelKind::Data,
                    payload,
                } if is_file_ack(&payload) => {
                    p.outbox.on_ack(&payload);
                }
                LinkEvent::Frame {
                    kind: ChannelKind::Data,
                    payload,
                } if is_remote_settings_message(&payload) => {
                    if let Some(msg) = decode_remote_settings(&payload) {
                        match msg {
                            RemoteSettingsMsg::StateResp(snap) => {
                                p.remote_settings_relay = snap.relay.clone();
                                p.remote_settings = Some(snap);
                            }
                            RemoteSettingsMsg::UpdateResp { ok, message, state } => {
                                if let Some(snap) = state {
                                    p.remote_settings_relay = snap.relay.clone();
                                    p.remote_settings = Some(snap);
                                }
                                p.remote_settings_feedback = Some((ok, message));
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
                        let prev_active = p.peer_privacy_active;
                        p.peer_privacy_supported = supported;
                        p.peer_privacy_active = active;
                        if let Some((want, _)) = p.peer_privacy_pending.take() {
                            if active == want {
                                p.pending_privacy_toast = Some(if active {
                                    format!("已开启「{}」隐私黑屏防窥", p.label)
                                } else {
                                    format!("已解除「{}」隐私黑屏", p.label)
                                });
                            } else if !supported {
                                p.pending_privacy_toast =
                                    Some(format!("「{}」暂不支持隐私黑屏防窥", p.label));
                            } else {
                                p.pending_privacy_toast = Some(if want {
                                    format!("开启「{}」隐私黑屏失败，请重试", p.label)
                                } else {
                                    format!("解除「{}」隐私黑屏失败，请重试", p.label)
                                });
                            }
                        } else if prev_active && !active {
                            p.pending_privacy_toast =
                                Some(format!("「{}」隐私黑屏已解除", p.label));
                        }
                        wake = true;
                    }
                }
                LinkEvent::Frame {
                    kind: ChannelKind::Data,
                    payload,
                } if decode_sleep_on_disconnect_state(&payload).is_some() => {
                    if let Some(enabled) = decode_sleep_on_disconnect_state(&payload) {
                        p.peer_sleep_on_disconnect = enabled;
                    }
                }
                LinkEvent::Frame {
                    kind: ChannelKind::Data,
                    payload,
                } if decode_capture_error(&payload).is_some() => {
                    if let Some(err) = decode_capture_error(&payload) {
                        if err.is_empty() {
                            p.peer_capture_error = None;
                            p.pending_capture_toast = None;
                        } else {
                            if p.peer_capture_error.as_deref() != Some(err.as_str()) {
                                p.pending_capture_toast = Some(err.clone());
                            }
                            p.peer_capture_error = Some(err);
                        }
                    }
                }
                LinkEvent::Frame {
                    kind: ChannelKind::Data,
                    payload,
                } => {
                    if let Some(remote) = wire::decode_displays(&payload) {
                        let unchanged = self
                            .layout
                            .group(p.slot)
                            .is_some_and(|g| g.remote == remote);
                        if !unchanged {
                            if self.engine.target() == ActiveTarget::Remote(dev) {
                                need_return_local = true;
                            }
                            remote_displays_update =
                                Some((p.slot, p.label.clone(), p.saved_offset, remote));
                        }
                    }
                }
                LinkEvent::Frame { .. } => {}
                LinkEvent::Closed(reason) => {
                    p.lost = Some(reason);
                    if self.engine.target() == ActiveTarget::Remote(dev) {
                        need_return_local = true;
                    }
                    p.session.transport_lost();
                }
            }
            p.pump(self.keymap, self.has_h264_decoder)
        };
        if wake {
            self.wake_ui();
        }
        if need_return_local {
            self.return_local(platform);
        }
        if let Some((slot, label, saved, remote)) = remote_displays_update {
            if self.layout.group(slot).is_some() {
                self.layout.set_group_remote(slot, remote);
            } else {
                self.layout.add_group(slot, label, remote, saved);
            }
            self.rebuild();
        }
        self.handle_peer_signals(dev, signals, false);
        self.reap_closed(platform);
    }

    fn reap_closed(&mut self, platform: &dyn PlatformBackend) {
        let closed: Vec<(DeviceId, String)> = self
            .peers
            .iter()
            .filter_map(|p| p.closed.clone().map(|r| (p.dev, r)))
            .collect();
        for (dev, reason) in closed {
            self.teardown_peer(dev, platform, reason, false);
        }
    }

    pub(crate) fn tick(&mut self, platform: &dyn PlatformBackend) {
        let now = self.now();
        let mut wake = false;
        let mut all_signals = Vec::new();
        let mut any_video_ttl = false;
        for p in &mut self.peers {
            p.flush_pending_pointer(now);
            if p.video_paused
                && p.video_paused_since
                    .is_some_and(|t| t.elapsed() >= VIDEO_RAM_RELEASE_TTL)
            {
                p.video_paused_since = None;
                any_video_ttl = true;
            }
            if p.peer_privacy_pending
                .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(4))
            {
                p.peer_privacy_pending = None;
                p.pending_privacy_toast =
                    Some(format!("等待「{}」响应黑屏防窥超时", p.label));
                wake = true;
            }
            p.session.handle_timeout(now);
            let sigs = p.pump(self.keymap, self.has_h264_decoder);
            if !sigs.is_empty() {
                all_signals.push((p.dev, sigs));
            }
        }
        if any_video_ttl && self.video_peer().is_none() {
            self.video_release_pending = true;
        }
        if wake {
            self.wake_ui();
        }
        for (dev, sigs) in all_signals {
            self.handle_peer_signals(dev, sigs, false);
        }
        self.reap_closed(platform);
    }

    pub(crate) fn take_clipboard_work(&mut self) -> Vec<ClipboardWorkItem> {
        let mut out = Vec::new();
        for p in &mut self.peers {
            if !p.active {
                p.incoming_clipboard.clear();
                continue;
            }
            let has_clip = p.granted.contains(Capability::ClipboardIn)
                || p.granted.contains(Capability::ClipboardOut);
            if !has_clip {
                p.incoming_clipboard.clear();
                continue;
            }
            out.push((
                p.dev,
                p.link.clone(),
                p.granted,
                std::mem::take(&mut p.incoming_clipboard),
            ));
        }
        out
    }

    pub(crate) fn send_file(&mut self, path: &std::path::Path) -> Result<(), String> {
        let Some(p) = self.selected_peer_mut() else {
            return Err("尚未连接任何设备".to_owned());
        };
        if !p.active || !p.granted.contains(Capability::FileIn) {
            return Err("对方没有允许接收文件".to_owned());
        }
        p.outbox
            .send(p.link.clone(), path)
            .map_err(|e| e.to_string())
    }

    fn on_local(&self, x: f64, y: f64) -> bool {
        self.local.iter().any(|s| s.contains(x, y))
    }

    pub(crate) fn on_input(
        &mut self,
        input: CapturedInput,
        platform: &dyn PlatformBackend,
    ) -> CaptureVerdict {
        if !self.any_active() {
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
        let mut wake = false;
        for p in &mut self.peers {
            if p.peer_privacy_pending
                .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(4))
            {
                p.peer_privacy_pending = None;
                p.pending_privacy_toast =
                    Some(format!("等待「{}」响应黑屏防窥超时", p.label));
                wake = true;
            }
            p.session.handle_timeout(now);
        }
        if wake {
            self.wake_ui();
        }
        let out = match input {
            CapturedInput::PointerMove { x, y, dx, dy } => {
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
                    let point = LogicalPoint::new(x.floor() as i64, y.floor() as i64);
                    self.engine.sync_local_pointer(point);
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

    fn primary_remote_display_id(&self, dev: DeviceId) -> u32 {
        let Some(p) = self.peer_ref(dev) else {
            return 0;
        };
        p.video_display
            .or_else(|| {
                self.layout
                    .group(p.slot)
                    .and_then(|g| g.remote.iter().find(|s| s.primary).or_else(|| g.remote.first()))
                    .map(|s| s.id)
            })
            .unwrap_or(0)
    }

    pub(crate) fn on_touchpad_input(&mut self, input: VideoInput) {
        let Some(dev) = self.selected_peer() else {
            return;
        };
        if self.engine.is_locked() {
            return;
        }
        let primary_disp = self.primary_remote_display_id(dev);
        let now = self.now();
        let signals = {
            let Some(p) = self.peers.iter_mut().find(|p| p.dev == dev) else {
                return;
            };
            if !p.active || !p.granted.contains(Capability::Input) {
                return;
            }
            match input {
                VideoInput::PointerMove { x, y } => {
                    let display = DisplayId(primary_disp);
                    let nx = (x.clamp(0.0, 1.0) * f64::from(u16::MAX)).round() as u16;
                    let ny = (y.clamp(0.0, 1.0) * f64::from(u16::MAX)).round() as u16;
                    if p.last_sent_pointer != Some((display.0, nx, ny)) {
                        let ev = InputEvent::PointerAbsolute {
                            display,
                            x: nx,
                            y: ny,
                        };
                        if p.last_pointer_sent_at
                            .is_some_and(|t| t.elapsed() < POINTER_COALESCE_INTERVAL)
                        {
                            p.pending_pointer = Some(ev);
                            return;
                        }
                        p.pending_pointer = None;
                        p.last_sent_pointer = Some((display.0, nx, ny));
                        p.last_pointer_sent_at = Some(Instant::now());
                        if p.session.send_input(now, ev).is_ok() {
                            p.forwarded += 1;
                        }
                    }
                }
                VideoInput::Button { button, pressed } => {
                    p.flush_pending_pointer(now);
                    if let Ok(btn) = MouseButton::from_wire(u32::from(button)) {
                        let bit = 1u8 << button.saturating_sub(1).min(7);
                        if pressed {
                            self.touchpad_buttons |= bit;
                        } else {
                            self.touchpad_buttons &= !bit;
                        }
                        if p.session
                            .send_input(now, InputEvent::Button { button: btn, pressed })
                            .is_ok()
                        {
                            p.forwarded += 1;
                        }
                    }
                }
                VideoInput::Wheel { dx, dy } => {
                    p.flush_pending_pointer(now);
                    let ev = p.keys_for_peer.map(InputEvent::Wheel { dx, dy });
                    if p.session.send_input(now, ev).is_ok() {
                        p.forwarded += 1;
                    }
                }
                VideoInput::Key { usage, pressed } => {
                    p.flush_pending_pointer(now);
                    if let Ok(raw_u) = HidUsage::new(usage) {
                        let ev = p.keys_for_peer.map(InputEvent::Key { usage: raw_u, pressed });
                        let mapped = match ev {
                            InputEvent::Key { usage, .. } => usage.get(),
                            _ => usage,
                        };
                        if pressed {
                            self.touchpad_keys.insert(mapped);
                        } else {
                            self.touchpad_keys.remove(&mapped);
                        }
                        if p.session.send_input(now, ev).is_ok() {
                            p.forwarded += 1;
                        }
                    }
                }
                VideoInput::Text(text) => {
                    p.flush_pending_pointer(now);
                    send_touchpad_text(p, now, &text);
                }
                VideoInput::FocusLost => {
                    p.flush_pending_pointer(now);
                    let keys: Vec<u16> =
                        std::mem::take(&mut self.touchpad_keys).into_iter().collect();
                    for u in keys {
                        if let Ok(hid) = HidUsage::new(u) {
                            let _ = p.session.send_input(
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
                            let _ = p.session.send_input(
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
            p.pump(self.keymap, self.has_h264_decoder)
        };
        self.handle_peer_signals(dev, signals, false);
    }

    fn remote_display(&self, id: DisplayId) -> Option<u32> {
        let (slot, index) = split_remote_id(id)?;
        Some(self.layout.group(slot)?.remote.get(index)?.id)
    }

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
        if switching {
            for p in &mut self.peers {
                p.flush_pending_pointer(now);
                p.last_sent_pointer = None;
            }
        }
        let fallback_abs = self.current_remote_absolute();
        let events: Vec<(DeviceId, InputEvent)> = out.forwarded().collect();
        for (device, event) in events {
            let mapped_abs = match event {
                InputEvent::PointerAbsolute { display, x, y } => {
                    let Some(id) = self.remote_display(display) else {
                        continue;
                    };
                    Some(InputEvent::PointerAbsolute {
                        display: DisplayId(id),
                        x,
                        y,
                    })
                }
                InputEvent::PointerRelative { .. } => Some(fallback_abs.unwrap_or(event)),
                _ => None,
            };
            let Some(p) = self.peers.iter_mut().find(|p| p.dev == device) else {
                continue;
            };
            if !p.active {
                continue;
            }
            let ev = mapped_abs.unwrap_or_else(|| p.keys_for_peer.map(event));
            if let InputEvent::PointerAbsolute { display, x, y } = ev {
                let coords = (display.0, x, y);
                if p.last_sent_pointer == Some(coords) && p.pending_pointer.is_none() {
                    continue;
                }
                let due = switching
                    || p.last_pointer_sent_at
                        .is_none_or(|t| t.elapsed() >= POINTER_COALESCE_INTERVAL);
                if due {
                    p.pending_pointer = None;
                    p.last_sent_pointer = Some(coords);
                    p.last_pointer_sent_at = Some(Instant::now());
                    if p.session.send_input(now, ev).is_ok() {
                        p.forwarded += 1;
                    }
                } else {
                    p.pending_pointer = Some(ev);
                }
            } else {
                p.flush_pending_pointer(now);
                if p.session.send_input(now, ev).is_ok() {
                    p.forwarded += 1;
                }
            }
        }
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
            Some(ActiveTarget::Remote(dev)) => {
                self.selected = Some(dev);
                self.remote_active_flag
                    .store(self.any_active(), Ordering::Release);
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
                if self.remote_screen_mode && self.remote_active() {
                    self.sync_video_stream();
                }
            }
        }
        let mut all_signals = Vec::new();
        for p in &mut self.peers {
            let sigs = p.pump(self.keymap, self.has_h264_decoder);
            if !sigs.is_empty() {
                all_signals.push((p.dev, sigs));
            }
        }
        for (dev, sigs) in all_signals {
            self.handle_peer_signals(dev, sigs, false);
        }
    }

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
}

impl Drop for ControllerCore {
    fn drop(&mut self) {
        self.remote_active_flag.store(false, Ordering::Release);
    }
}

fn send_touchpad_text(p: &mut PeerCtl, now: u64, text: &str) {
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
                    let _ = p.session.send_input(
                        now,
                        InputEvent::Key {
                            usage: HidUsage::LEFT_SHIFT,
                            pressed: true,
                        },
                    );
                }
                let _ = p
                    .session
                    .send_input(now, InputEvent::Key { usage: k, pressed: true });
                let _ = p
                    .session
                    .send_input(now, InputEvent::Key { usage: k, pressed: false });
                if shift {
                    let _ = p.session.send_input(
                        now,
                        InputEvent::Key {
                            usage: HidUsage::LEFT_SHIFT,
                            pressed: false,
                        },
                    );
                }
                p.forwarded += 1;
            }
        }
        return;
    }
    if p.granted.contains(Capability::ClipboardIn)
        && let Some(payload) = rf_session::encode_clipboard_text(text)
    {
        let _ = p.link.send(ChannelKind::Data, payload);
        let mod_u = if p.keys_for_peer.peer == Some(rf_platform::Os::MacOs) {
            0xE3u16
        } else {
            0xE0u16
        };
        if let (Ok(m), Ok(v)) = (HidUsage::new(mod_u), HidUsage::new(0x19)) {
            let _ = p
                .session
                .send_input(now, InputEvent::Key { usage: m, pressed: true });
            let _ = p
                .session
                .send_input(now, InputEvent::Key { usage: v, pressed: true });
            let _ = p
                .session
                .send_input(now, InputEvent::Key { usage: v, pressed: false });
            let _ = p
                .session
                .send_input(now, InputEvent::Key { usage: m, pressed: false });
            p.forwarded += 1;
        }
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
