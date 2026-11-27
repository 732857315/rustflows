//! 控制端观看：解码对方的画面到共享的 [`VideoSurface`]，把画面上的输入转成对方显示器上的
//! 绝对指针、按钮、滚轮和按键。
//!
//! - 只有对方授予键鼠时才发送输入；只授予画面时为纯观看；
//! - 画面失去焦点或断开时释放所有按住的键和按钮（rf-core 会话账本另有兜底）。

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use rf_codec::tiles::TileDecoder;
use rf_core::{ControllerConfig, ControllerOutput, ControllerSession};
use rf_input::{DisplayId, HidUsage, InputEvent, MouseButton};
use rf_link::{ChannelKind, Link, LinkEvent};
use rf_platform::PlatformBackend;
use rf_plugin::{VideoInput, VideoSurface};
use rf_proto::msg::{CloseReason, control_message::Body as Control};
use rf_proto::{Capability, CapabilitySet};
use rf_session::{
    ClipboardSync, Outbox, PeerKeys, Screen, close_text, is_clipboard_message, is_file_ack, wire,
};

use crate::stream::{
    CAP_H264, CAP_TILES, DecoderFactory, decode_h264, encode_caps, encode_keyframe_request,
    encode_select,
};
use rf_platform::VideoDecoder;

/// 观看一台设备。
pub(crate) struct Viewer {
    link: Arc<Link>,
    session: ControllerSession,
    start: Instant,
    decoder: TileDecoder,
    h264_factory: Option<DecoderFactory>,
    h264: Option<Box<dyn VideoDecoder>>,
    /// 上次请求关键帧的时间（限制频率）。
    key_requested: Option<Instant>,
    /// 收到的 H.264 帧数。
    pub(crate) h264_frames: u64,
    pub(crate) surface: VideoSurface,
    pub(crate) displays: Vec<Screen>,
    pub(crate) display: Option<u32>,
    pub(crate) active: bool,
    pub(crate) awaiting_consent: bool,
    pub(crate) granted: CapabilitySet,
    pub(crate) closed: Option<String>,
    lost: Option<String>,
    /// 对方系统与快捷键适配。
    keys_for_peer: PeerKeys,
    swap_keys: bool,
    keys: BTreeSet<u16>,
    buttons: u8,
    pub(crate) frames: u64,
    clipboard: Option<ClipboardSync>,
    /// 发给对方的文件。
    pub(crate) outbox: Outbox,
}

impl Viewer {
    /// `swap_keys`：控制另一种系统时互换 Ctrl 与 Command（本机偏好）。
    pub(crate) fn new(link: Arc<Link>, h264: Option<DecoderFactory>, swap_keys: bool) -> Self {
        let session = ControllerSession::new(
            ControllerConfig {
                requested: CapabilitySet::EMPTY
                    .with(Capability::View)
                    .with(Capability::Input)
                    .with(Capability::ClipboardIn)
                    .with(Capability::ClipboardOut)
                    .with(Capability::FileIn),
                ..ControllerConfig::default()
            },
            0,
        );
        let mut v = Self {
            link,
            session,
            start: Instant::now(),
            decoder: TileDecoder::new(),
            h264_factory: h264,
            h264: None,
            key_requested: None,
            h264_frames: 0,
            surface: VideoSurface::new(),
            displays: Vec::new(),
            display: None,
            active: false,
            awaiting_consent: false,
            granted: CapabilitySet::EMPTY,
            closed: None,
            lost: None,
            keys_for_peer: PeerKeys::default(),
            swap_keys,
            keys: BTreeSet::new(),
            buttons: 0,
            frames: 0,
            clipboard: None,
            outbox: Outbox::default(),
        };
        v.pump();
        v
    }

    pub(crate) fn link(&self) -> &Link {
        &self.link
    }

    fn now(&self) -> u64 {
        self.start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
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
                    self.active = granted.contains(Capability::View);
                    if self.active {
                        // 告诉对方本机能解码的格式。
                        let caps = if self.h264_factory.is_some() {
                            CAP_TILES | CAP_H264
                        } else {
                            CAP_TILES
                        };
                        let _ = self.link.send(ChannelKind::Data, encode_caps(caps));
                    } else {
                        self.closed = Some("对方没有允许查看屏幕".to_owned());
                    }
                }
                ControllerOutput::InputReset { .. } => {}
                ControllerOutput::Closed { reason } => {
                    self.active = false;
                    self.awaiting_consent = false;
                    self.closed = Some(match &self.lost {
                        Some(d) if reason == CloseReason::TransportLost => format!("连接中断：{d}"),
                        _ => close_text(reason),
                    });
                }
            }
        }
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
                    let close = matches!(msg.body, Some(Control::Close(_)));
                    self.session.handle_control(now, msg);
                    if close {
                        self.release_all();
                    }
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Video,
                payload,
            } => {
                if !self.active {
                } else if let Some((w, h, _, annex_b)) = decode_h264(&payload) {
                    self.on_h264(w, h, annex_b);
                } else if self.decoder.apply(&payload).is_ok() {
                    self.present();
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if is_clipboard_message(&payload) => {
                if self.granted.contains(Capability::ClipboardOut)
                    && let Some(c) = &mut self.clipboard
                {
                    c.apply(platform, &payload);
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
            } => {
                if let Some(screens) = wire::decode_displays(&payload) {
                    if self
                        .display
                        .is_none_or(|d| !screens.iter().any(|s| s.id == d))
                    {
                        self.display = screens
                            .iter()
                            .find(|s| s.primary)
                            .or_else(|| screens.first())
                            .map(|s| s.id);
                    }
                    self.displays = screens;
                }
            }
            LinkEvent::Frame { .. } => {}
            LinkEvent::Closed(reason) => {
                self.lost = Some(reason);
                self.session.transport_lost();
            }
        }
        self.pump();
    }

    /// H.264 画面：解码后整幅更新共享画面。解码器不可用时退回图块编码，解码出错时请求关键帧。
    fn on_h264(&mut self, width: u32, height: u32, annex_b: &[u8]) {
        if self.h264.is_none() {
            match self.h264_factory.as_ref().map(|make| make()) {
                Some(Ok(d)) => self.h264 = Some(d),
                _ => {
                    self.h264_factory = None;
                    let _ = self.link.send(ChannelKind::Data, encode_caps(CAP_TILES));
                    return;
                }
            }
        }
        let Some(dec) = &mut self.h264 else {
            return;
        };
        match dec.decode(annex_b) {
            Ok(Some(frame)) if (frame.width, frame.height) == (width, height) => {
                self.h264_frames += 1;
                let mut buf = self.surface.lock();
                buf.width = frame.width;
                buf.height = frame.height;
                buf.pixels = frame.data;
                buf.dirty = None;
                buf.seq += 1;
                drop(buf);
                self.frames += 1;
            }
            Ok(_) => {}
            Err(_) => {
                self.h264 = None;
                let due = self
                    .key_requested
                    .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1));
                if due {
                    self.key_requested = Some(Instant::now());
                    let _ = self.link.send(ChannelKind::Data, encode_keyframe_request());
                }
            }
        }
    }

    /// 把解码后的变化区域复制到共享画面。
    fn present(&mut self) {
        let (w, h) = self.decoder.size();
        let dirty = self.decoder.take_dirty();
        let src = self.decoder.pixels();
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
        self.frames += 1;
    }

    /// 心跳与超时；同步本机剪贴板。
    pub(crate) fn tick(&mut self, platform: &dyn PlatformBackend) {
        let now = self.now();
        self.session.handle_timeout(now);
        self.pump();
        if !self.active {
            return;
        }
        let clip = self.granted.contains(Capability::ClipboardIn)
            || self.granted.contains(Capability::ClipboardOut);
        if clip && self.clipboard.is_none() {
            self.clipboard = ClipboardSync::new(platform);
        }
        if self.granted.contains(Capability::ClipboardIn)
            && let Some(c) = &mut self.clipboard
            && let Some(msg) = c.poll(platform)
        {
            let _ = self.link.send(ChannelKind::Data, msg);
        }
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

    /// 切换到对方的另一块显示器。
    pub(crate) fn select_display(&mut self, id: u32) {
        if self.displays.iter().any(|s| s.id == id) && self.display != Some(id) {
            self.display = Some(id);
            let _ = self.link.send(ChannelKind::Data, encode_select(id));
        }
    }

    fn send(&mut self, event: InputEvent) {
        if self.active && self.granted.contains(Capability::Input) {
            let now = self.now();
            let event = self.keys_for_peer.map(event);
            let _ = self.session.send_input(now, event);
            self.pump();
        }
    }

    /// 画面上的输入。
    pub(crate) fn input(&mut self, input: VideoInput) {
        match input {
            VideoInput::PointerMove { x, y } => {
                let Some(display) = self.display else {
                    return;
                };
                let n = |v: f64| (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
                self.send(InputEvent::PointerAbsolute {
                    display: DisplayId(display),
                    x: n(x),
                    y: n(y),
                });
            }
            VideoInput::Button { button, pressed } => {
                if let Ok(b) = MouseButton::from_wire(u32::from(button)) {
                    let bit = 1u8 << (button - 1);
                    if pressed {
                        self.buttons |= bit;
                    } else {
                        self.buttons &= !bit;
                    }
                    self.send(InputEvent::Button { button: b, pressed });
                }
            }
            VideoInput::Wheel { dx, dy } => self.send(InputEvent::Wheel { dx, dy }),
            VideoInput::Key { usage, pressed } => {
                if let Ok(u) = HidUsage::new(usage) {
                    if pressed {
                        self.keys.insert(usage);
                    } else {
                        self.keys.remove(&usage);
                    }
                    self.send(InputEvent::Key { usage: u, pressed });
                }
            }
            VideoInput::FocusLost => self.release_all(),
        }
    }

    /// 松开所有按住的键和按钮。
    fn release_all(&mut self) {
        for usage in std::mem::take(&mut self.keys) {
            if let Ok(u) = HidUsage::new(usage) {
                self.send(InputEvent::Key {
                    usage: u,
                    pressed: false,
                });
            }
        }
        for button in 1..=5u8 {
            if self.buttons & (1 << (button - 1)) != 0
                && let Ok(b) = MouseButton::from_wire(u32::from(button))
            {
                self.send(InputEvent::Button {
                    button: b,
                    pressed: false,
                });
            }
        }
        self.buttons = 0;
    }

    /// 主动断开。
    pub(crate) fn disconnect(&mut self) {
        self.release_all();
        self.session.close(CloseReason::LocalDisconnect);
        self.pump();
        self.link.close();
        self.active = false;
        self.closed.get_or_insert_with(|| "已断开".to_owned());
    }
}
