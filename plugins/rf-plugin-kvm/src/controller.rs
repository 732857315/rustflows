//! 控制端：全局捕获本机键鼠，按统一桌面拓扑判断越边，把输入经加密连接发给被控端。
//!
//! - 统一桌面由本机全部屏幕和对方全部屏幕组成，对方屏幕的位置由用户在排列视图中拖动决定；
//! - 光标在本机时，本机多屏之间的移动由系统完成，引擎只跟随真实光标；光标被推到没有本机
//!   邻居的边缘时补上被挡住的位移，越过与对方屏幕相邻的边即冻结本机光标并转发全部键鼠；
//! - 从对方屏幕移回、按退出热键或连接断开时，把本机光标放回对应位置并恢复本机输入；
//! - 切换和断开时，在对方按住的键和按钮全部释放（rf-input 路由器与 rf-core 账本保证）。

use std::sync::Arc;
use std::time::{Duration, Instant};

use rf_core::{ControllerOutput, ControllerSession};
use rf_input::{EscapeHotkey, HidUsage, InputEvent, MouseButton};
use rf_kvm::{
    ActiveTarget, CrossingPolicy, DesktopTopology, DeviceId, DisplayId, DisplayInfo, DisplayScale,
    KvmEngine, KvmOutput, LocalAction, LogicalPoint, LogicalRect, Rotation,
};
use rf_link::{ChannelKind, Fingerprint, Link, LinkEvent};
use rf_platform::{CaptureVerdict, CapturedInput, PlatformBackend};
use rf_plugin::ArrangeView;
use rf_proto::msg::{CloseReason, control_message::Body as Control};
use rf_proto::{Capability, CapabilitySet};

use rf_session::{
    ClipboardSync, Outbox, PeerKeys, RemoteSettingsMsg, RemoteSettingsPatch,
    RemoteSettingsSnapshot, Screen, close_text, decode_remote_settings,
    encode_remote_settings_get, encode_remote_settings_update, is_clipboard_message, is_file_ack,
    is_remote_settings_message, wire,
};

use crate::layout::{Arrangement, SnapSide};

/// 拓扑中对方屏幕编号的起点；本机屏幕从 1 开始编号。
const REMOTE_BASE: u32 = 1 << 16;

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

/// 控制端核心状态。被全局捕获线程和界面线程共享（在互斥锁内）。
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
    /// 最近一次跨设备切换的时间，用于过滤系统 warp 后的合成尖峰位移并防止边缘回弹乒乓。
    last_switch: Option<Instant>,
    pub(crate) active: bool,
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
    /// 控制另一种系统时互换 Ctrl 与 Command（本机偏好，会话激活前设置）。
    pub(crate) swap_keys: bool,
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
}

impl ControllerCore {
    pub(crate) fn new(
        link: Arc<Link>,
        local: Vec<Screen>,
        local_fp: Fingerprint,
        saved_offset: Option<(f64, f64)>,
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
            last_switch: None,
            active: false,
            awaiting_consent: false,
            closed: None,
            forwarded: 0,
            layout_error: None,
            lost: None,
            granted: CapabilitySet::EMPTY,
            incoming_clipboard: Vec::new(),
            outbox: Outbox::default(),
            keys_for_peer: PeerKeys::default(),
            swap_keys: true,
            dwell_ms: 0,
            pointer_scale: 1.0,
            scale_rest: (0.0, 0.0),
            remote_settings: None,
            remote_settings_relay: String::new(),
            remote_settings_feedback: None,
        };
        core.pump();
        Some(core)
    }

    fn now(&self) -> u64 {
        self.start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    /// 当前是否在控制对方。
    pub(crate) fn remote_active(&self) -> bool {
        !self.engine.target().is_local()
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
    }

    /// 配置越边防误触延时（毫秒）。
    pub(crate) fn set_dwell_ms(&mut self, dwell_ms: u64) {
        self.dwell_ms = dwell_ms;
        self.rebuild();
    }

    /// 配置远端鼠标灵敏度百分比（50..=200）。
    pub(crate) fn set_pointer_scale_pct(&mut self, pct: u16) {
        self.pointer_scale = f64::from(pct.clamp(50, 200)) / 100.0;
        self.scale_rest = (0.0, 0.0);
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
                    self.keys_for_peer = PeerKeys::new(&negotiated.peer_platform, self.swap_keys);
                    self.awaiting_consent = false;
                    self.granted = granted;
                    self.active = granted.contains(Capability::Input);
                    if !self.active {
                        self.closed = Some("对方没有授予键鼠控制权限".to_owned());
                    }
                }
                ControllerOutput::InputReset { .. } => {
                    // 被控端已释放所有按住按键：同步清理路由表，防止后续松键或状态摘要脱节。
                    self.engine.forget_remote(self.remote_dev);
                }
                ControllerOutput::Closed { reason } => {
                    self.active = false;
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
                kind: ChannelKind::Data,
                payload,
            } if is_clipboard_message(&payload) => {
                if self.granted.contains(Capability::ClipboardOut) {
                    // 仅保留最新几条并移到锁外应用，绝不在全局键盘钩子共享锁内阻塞等待 OpenClipboard/NSPasteboard。
                    if self.incoming_clipboard.len() >= 4 {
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

    /// 定期驱动：心跳与超时（纯内存操作，微秒级完成，绝不阻塞键盘钩子锁）。
    pub(crate) fn tick(&mut self) {
        let now = self.now();
        self.session.handle_timeout(now);
        self.pump();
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
            return CaptureVerdict::Pass;
        }
        let was_remote = self.remote_active();
        let now = self.now();
        // 即使本机窗口最小化/处于后台导致 UI 定时节流，输入回调中照常驱动心跳超时，避免误触被控端看门狗。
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
            if self.session.send_input(now, event).is_ok() {
                self.forwarded += 1;
            }
        }
        // 回到本机时必须先解冻光标，再归位光标（否则 macOS / Windows 会在解冻瞬间产生巨幅跳变位移）。
        if matches!(out.switched, Some(ActiveTarget::Local)) {
            self.last_switch = Some(Instant::now());
            if self.frozen {
                let _ = platform.freeze_pointer(false);
                self.frozen = false;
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
                self.last_switch = Some(Instant::now());
                if !self.frozen {
                    self.frozen = platform.freeze_pointer(true).is_ok();
                }
            }
            Some(ActiveTarget::Local) if self.stale => {
                self.rebuild();
            }
            _ => {}
        }
        self.pump();
    }

    /// 回到本机：释放对方按住的键，恢复本机光标。
    pub(crate) fn return_local(&mut self, platform: &dyn PlatformBackend) {
        let out = self.engine.force_local();
        self.apply(out, platform);
        if self.frozen {
            let _ = platform.freeze_pointer(false);
            self.frozen = false;
        }
    }

    /// 主动断开。
    pub(crate) fn disconnect(&mut self, platform: &dyn PlatformBackend) {
        self.return_local(platform);
        self.session.close(CloseReason::LocalDisconnect);
        self.pump();
        self.link.close();
        self.active = false;
        self.closed.get_or_insert_with(|| "已断开".to_owned());
    }

    pub(crate) fn link(&self) -> &Link {
        &self.link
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
    if granted.contains(Capability::ClipboardIn)
        && let Some(msg) = c.poll(platform)
    {
        let _ = link.send(ChannelKind::Data, msg);
    }
}
