//! 窗口、输入与事件循环（winit）。桌面与移动平台共用。
//!
//! - 鼠标：悬停高亮；按下与松开落在同一区域才算点击。
//! - 滚轮与触控板：滚动内容区。
//! - 触摸：轻点等同点击；移动超过阈值后变为滚动，不触发点击。
//! - 键盘：输入框获得焦点时编辑其内容；终端获得焦点时按键交给插件。Command 组合键留给系统。
//! - 插件有新内容时通过唤醒事件立即刷新，不轮询。
//! - Android 进入后台时释放窗口与 GPU 资源，回到前台时重建。

use std::sync::Arc;
use std::time::{Duration, Instant};

use rf_ui_core::{
    Action, AppState, Block, Key, KeyInput, Modifiers, PageId, UiHost, VideoInput, View,
};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, Touch, TouchPhase, WindowEvent};
use winit::event::{Ime, KeyEvent, StartCause};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::keyboard::{Key as WinitKey, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{CursorIcon, Fullscreen, Icon, Window, WindowId};

use crate::UiError;
use crate::render::{RenderTarget, Renderer};
use crate::scene::{self, DragArea, Focus, Frame, Hit, Rect, VideoArea};
use crate::text::TextEngine;
use crate::theme::Theme;

/// 触摸移动超过该逻辑距离后视为滚动。
const TOUCH_SLOP: f32 = 10.0;
/// 滚轮一行对应的逻辑像素。
const WHEEL_LINE: f32 = 48.0;
/// 取不到帧时的重试间隔。
const RETRY_DELAY: Duration = Duration::from_millis(250);
const TICK_INTERVAL: Duration = Duration::from_millis(100);

/// 插件通过唤醒器发出的事件。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Wake;

struct Gfx {
    window: Arc<Window>,
    instance: wgpu::Instance,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: Renderer,
    /// Windows 最小化时会发出 `Resized(0, 0)`；此时跳过 `configure` 与渲染，避免 DX12/Vulkan 校验失败退出。
    minimized: bool,
}

/// 解码编译期嵌入的透明双样条图标（`assets/icon.png`）供桌面窗口标题栏与任务栏使用。
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn load_window_icon() -> Option<Icon> {
    const ICON_PNG: &[u8] = include_bytes!("../../../assets/icon.png");
    let mut decoder = png::Decoder::new(std::io::Cursor::new(ICON_PNG));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let buf_size = reader.output_buffer_size()?;
    let mut buf = vec![0u8; buf_size];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba {
        return None;
    }
    buf.truncate(info.buffer_size());
    Icon::from_rgba(buf, info.width, info.height).ok()
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn load_window_icon() -> Option<Icon> {
    None
}

impl Gfx {
    fn new(event_loop: &ActiveEventLoop) -> Result<Self, UiError> {
        let icon = load_window_icon();
        #[allow(unused_mut)]
        let mut attributes = Window::default_attributes()
            .with_title("RustFlows")
            .with_inner_size(LogicalSize::new(1180.0, 760.0))
            .with_min_inner_size(LogicalSize::new(420.0, 560.0))
            .with_window_icon(icon.clone());
        #[cfg(target_os = "windows")]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            attributes = attributes.with_taskbar_icon(icon);
        }
        let window = Arc::new(event_loop.create_window(attributes)?);
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_with_display_handle(
            Box::new(event_loop.owned_display_handle()),
        ));
        let surface = instance.create_surface(window.clone())?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            force_fallback_adapter: false,
            compatible_surface: Some(&surface),
            // 只在 GPU 对不可信内容开放时需要（防指纹），本程序不需要。
            apply_limit_buckets: false,
        }))?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("rf-ui"),
                // 兼容只支持 GLES 的 Android 设备。
                required_limits:
                    wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits()),
                ..Default::default()
            }))?;
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .ok_or(UiError::NoSurfaceFormat)?;
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::AutoVsync,
            alpha_mode: caps
                .alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto),
            view_formats: Vec::new(),
            desired_maximum_frame_latency: 2,
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        let minimized = size.width == 0 || size.height == 0;
        if !minimized {
            surface.configure(&device, &config);
        }
        let renderer = Renderer::new(&device, &queue, format);
        Ok(Self {
            window,
            instance,
            surface,
            config,
            device,
            queue,
            renderer,
            minimized,
        })
    }

    fn resize(&mut self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            self.minimized = true;
            return;
        }
        self.minimized = false;
        self.config.width = size.width;
        self.config.height = size.height;
        self.surface.configure(&self.device, &self.config);
    }
}

struct TouchState {
    id: u64,
    start: PhysicalPosition<f64>,
    last: PhysicalPosition<f64>,
    scrolling: bool,
}

pub(crate) struct App {
    host: Box<dyn UiHost>,
    product: String,
    version: String,
    state: AppState,
    text: TextEngine,
    gfx: Option<Gfx>,
    dark: bool,
    toast: Option<(String, Instant)>,
    scroll: f32,
    max_scroll: f32,
    cursor: Option<PhysicalPosition<f64>>,
    hover: Option<Action>,
    pressed: Option<Action>,
    touch: Option<TouchState>,
    hits: Vec<Hit>,
    focus_areas: Vec<(Rect, Focus)>,
    drag_areas: Vec<DragArea>,
    video_areas: Vec<VideoArea>,
    /// 在视频画面上按下、尚未松开的鼠标按钮（位 0 为左键）。
    video_buttons: u8,
    /// 正在视频画面上的触摸：触摸编号与页面。
    video_touch: Option<(u64, PageId)>,
    /// 正在拖动的分组与上一次指针位置。
    dragging: Option<(DragArea, PhysicalPosition<f64>, Option<u64>)>,
    focus: Option<Focus>,
    /// 当前焦点输入框的光标字符位置与全选状态。
    field_caret: usize,
    field_select_all: bool,
    /// 当前窗口是否处于系统前台焦点（失焦时释放远端按键，悬停不抢占远端指针）。
    window_focused: bool,
    /// 上一次提交给系统的鼠标手型（避免重复调用系统 API）。
    cursor_icon: CursorIcon,
    /// 用户主动取消了焦点：在切换页面之前不再自动聚焦。
    blurred: bool,
    modifiers: ModifiersState,
    last_view: View,
    /// 上一个按键事件已输入的文字。同一次按键的输入法提交与之相同时跳过，避免重复输入。
    last_key_text: Option<String>,
    /// 上一个输入法提交的文字。紧随其后的按键事件文字与之相同时跳过。
    last_commit: Option<String>,
    terminal_size_sent: Option<(PageId, u16, u16)>,
    retry_at: Option<Instant>,
    clock_start: Instant,
    /// 额外放大倍数（头显等需要更大的点击目标）。
    pub(crate) zoom: f32,
    next_tick: Instant,
    pub(crate) error: Option<UiError>,
}

impl App {
    pub(crate) fn new(host: Box<dyn UiHost>) -> Self {
        let state = AppState::new(host.as_ref());
        let now = Instant::now();
        Self {
            product: host.product(),
            version: host.version(),
            host,
            state,
            text: TextEngine::new(),
            gfx: None,
            dark: true,
            toast: None,
            scroll: 0.0,
            max_scroll: 0.0,
            cursor: None,
            hover: None,
            pressed: None,
            touch: None,
            hits: Vec::new(),
            focus_areas: Vec::new(),
            drag_areas: Vec::new(),
            video_areas: Vec::new(),
            video_buttons: 0,
            video_touch: None,
            dragging: None,
            focus: None,
            field_caret: 0,
            field_select_all: false,
            window_focused: true,
            cursor_icon: CursorIcon::Default,
            blurred: false,
            modifiers: ModifiersState::empty(),
            last_view: View::new(),
            last_key_text: None,
            last_commit: None,
            terminal_size_sent: None,
            retry_at: None,
            clock_start: now,
            zoom: 1.0,
            next_tick: now + TICK_INTERVAL,
            error: None,
        }
    }

    fn request_redraw(&self) {
        if let Some(g) = &self.gfx {
            g.window.request_redraw();
        }
    }

    fn scale(&self) -> f32 {
        self.gfx
            .as_ref()
            .map(|g| g.window.scale_factor() as f32)
            .unwrap_or(1.0)
            * self.zoom
    }

    fn hit_at(&self, p: PhysicalPosition<f64>) -> Option<Action> {
        let (x, y) = (p.x as f32, p.y as f32);
        self.hits
            .iter()
            .rev()
            .find(|h| h.rect.contains(x, y))
            .map(|h| h.action)
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_millis(2800)));
        self.request_redraw();
    }

    fn dispatch(&mut self, action: Action) {
        if action == Action::ToggleTheme {
            self.dark = !self.dark;
            self.show_toast(if self.dark {
                "已切换到深色主题"
            } else {
                "已切换到浅色主题"
            });
            return;
        }
        if matches!(action, Action::Invoke(_, a) if a == rf_ui_core::TOGGLE_FULLSCREEN) {
            self.toggle_fullscreen();
            return;
        }
        if self.state.apply(action, self.host.as_mut()) {
            self.scroll = 0.0;
            self.set_focus(None);
            self.blurred = false;
        }
        if let Some(msg) = self.host.take_toast() {
            self.show_toast(msg);
        }
        self.request_redraw();
    }

    fn focus_at(&self, p: PhysicalPosition<f64>) -> Option<Focus> {
        let (x, y) = (p.x as f32, p.y as f32);
        self.focus_areas
            .iter()
            .rev()
            .find(|(r, _)| r.contains(x, y))
            .map(|(_, f)| *f)
    }

    fn update_cursor_icon(&mut self) {
        let next = if self.dragging.is_some() {
            CursorIcon::Grabbing
        } else if let Some(p) = self.cursor {
            if self.drag_at(p).is_some() {
                CursorIcon::Grab
            } else if matches!(self.focus_at(p), Some(Focus::Field(..))) {
                CursorIcon::Text
            } else if self.hit_at(p).is_some() {
                CursorIcon::Pointer
            } else {
                CursorIcon::Default
            }
        } else {
            CursorIcon::Default
        };
        if next != self.cursor_icon {
            self.cursor_icon = next;
            if let Some(g) = &self.gfx {
                g.window.set_cursor(next);
            }
        }
    }

    fn set_focus(&mut self, focus: Option<Focus>) {
        if self.focus != focus {
            if let Some(Focus::Video(page)) = self.focus {
                // 离开视频画面：让插件释放按住的键和按钮。
                self.video_buttons = 0;
                self.host.video_input(page, VideoInput::FocusLost);
            }
            self.focus = focus;
            self.field_select_all = false;
            self.field_caret = match focus {
                Some(Focus::Field(_, field)) => field_value(&self.last_view, field)
                    .map_or(0, |v| v.chars().count()),
                _ => 0,
            };
            if let Some(g) = &self.gfx {
                // 有文字输入目标时才允许输入法（中文等）；视频画面直接发送物理键。
                let text = matches!(focus, Some(Focus::Field(..) | Focus::Terminal(_)));
                g.window.set_ime_allowed(text);
            }
            self.request_redraw();
        }
    }

    fn video_at(&self, p: PhysicalPosition<f64>) -> Option<VideoArea> {
        let (x, y) = (p.x as f32, p.y as f32);
        self.video_areas
            .iter()
            .find(|a| a.visible.contains(x, y))
            .copied()
    }

    /// 指针在视频画面上移动（或按住按钮拖出画面）时告知插件；后台未聚焦窗口不抢占远端指针。
    fn video_pointer(&mut self, p: PhysicalPosition<f64>) -> bool {
        if !self.window_focused && self.video_buttons == 0 {
            return false;
        }
        let area = match (self.video_at(p), self.focus) {
            (Some(a), _) => a,
            (None, Some(Focus::Video(page))) if self.video_buttons != 0 => {
                match self.video_areas.iter().find(|a| a.page == page) {
                    Some(a) => *a,
                    None => return false,
                }
            }
            _ => return false,
        };
        let (x, y) = area.normalize(p.x as f32, p.y as f32);
        self.host
            .video_input(area.page, VideoInput::PointerMove { x, y });
        true
    }

    /// 视频画面上的鼠标按钮。返回是否已处理。
    fn video_button(&mut self, button: u8, pressed: bool) -> bool {
        let bit = 1u8 << (button - 1);
        if pressed {
            let Some(area) = self.cursor.and_then(|p| self.video_at(p)) else {
                return false;
            };
            self.blurred = false;
            self.set_focus(Some(Focus::Video(area.page)));
            if let Some(p) = self.cursor {
                self.video_pointer(p);
            }
            self.video_buttons |= bit;
            self.host
                .video_input(area.page, VideoInput::Button { button, pressed });
            true
        } else if self.video_buttons & bit != 0 {
            self.video_buttons &= !bit;
            if let Some(Focus::Video(page)) = self.focus {
                self.host
                    .video_input(page, VideoInput::Button { button, pressed });
            }
            true
        } else {
            false
        }
    }

    /// 点击（鼠标松开或轻点）：优先触发操作，否则把焦点交给点中的目标，点空白处取消焦点。
    fn click(&mut self, at: PhysicalPosition<f64>, pressed: Option<Action>) {
        if pressed.is_some() && self.hit_at(at) == pressed {
            if let Some(action) = pressed {
                self.dispatch(action);
            }
            return;
        }
        match self.focus_at(at) {
            Some(f) => {
                self.blurred = false;
                self.set_focus(Some(f));
            }
            None if pressed.is_none() => {
                self.blurred = true;
                self.set_focus(None);
            }
            None => {}
        }
    }

    fn drag_at(&self, p: PhysicalPosition<f64>) -> Option<DragArea> {
        let (x, y) = (p.x as f32, p.y as f32);
        self.drag_areas
            .iter()
            .rev()
            .find(|d| d.rect.contains(x, y))
            .copied()
    }

    /// 拖动中：把物理像素位移换算成逻辑点交给插件。
    fn drag_move(&mut self, to: PhysicalPosition<f64>) {
        if let Some((area, last, _)) = &mut self.dragging {
            let scale = f64::from(area.scale.max(0.001));
            let (dx, dy) = ((to.x - last.x) / scale, (to.y - last.y) / scale);
            *last = to;
            let (page, group) = (area.page, area.group);
            self.host.arrange_drag(page, group, dx, dy);
            self.request_redraw();
        }
    }

    fn drag_end(&mut self) {
        if let Some((area, _, _)) = self.dragging.take() {
            self.host.arrange_drop(area.page, area.group);
            self.request_redraw();
        }
    }

    /// 驱动插件；当前页面内容变化时重绘。
    fn tick_host(&mut self) {
        let elapsed = self.clock_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        // 只有当前页面内容因插件状态变化而改变时才重绘，空闲时不做无用的布局和渲染。
        let page = self.state.current().map(|p| p.id);
        let before = page.map(|p| self.host.view(p));
        self.host.tick(elapsed);
        let after = page.map(|p| self.host.view(p));
        if before != after {
            self.request_redraw();
        }
        if let Some(msg) = self.host.take_toast() {
            self.show_toast(msg);
        }
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, exp)| Instant::now() >= *exp)
        {
            self.toast = None;
            self.request_redraw();
        }
        if let Some(wanted) = self.host.attention() {
            self.dispatch(Action::Select(wanted));
            if let Some(g) = &self.gfx {
                g.window.focus_window();
                g.window
                    .request_user_attention(Some(winit::window::UserAttentionType::Critical));
            }
        }
    }

    /// 按键事件带来的文字。
    fn key_text(&mut self, text: &str) {
        let duplicate = self.last_commit.take().is_some_and(|c| c == text);
        if duplicate {
            return;
        }
        self.last_key_text = Some(text.to_owned());
        self.text_input(text);
    }

    /// 输入法提交的文字。
    fn ime_commit(&mut self, text: &str) {
        let duplicate = self.last_key_text.take().is_some_and(|k| k == text);
        if duplicate {
            return;
        }
        self.last_commit = Some(text.to_owned());
        self.text_input(text);
    }

    /// 文字输入（按键文字或输入法提交）。
    fn text_input(&mut self, text: &str) {
        match self.focus {
            Some(Focus::Field(page, field)) => {
                let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                if !clean.is_empty() {
                    let inserted = clean.chars().count();
                    let next = if self.field_select_all {
                        self.field_select_all = false;
                        self.field_caret = inserted;
                        clean
                    } else {
                        let cur = field_value(&self.last_view, field).unwrap_or_default();
                        let len = cur.chars().count();
                        let pos = self.field_caret.min(len);
                        let (a, b) = split_at_char(&cur, pos);
                        self.field_caret = pos + inserted;
                        format!("{a}{clean}{b}")
                    };
                    self.host.field_changed(page, field, next);
                    self.request_redraw();
                }
            }
            Some(Focus::Terminal(page)) => {
                self.host.key_input(page, KeyInput::Text(text.to_owned()));
            }
            Some(Focus::Video(_)) | None => {}
        }
    }

    fn toggle_fullscreen(&mut self) {
        if let Some(Focus::Video(page)) = self.focus {
            self.host.video_input(page, VideoInput::FocusLost);
        }
        if let Some(gfx) = &self.gfx {
            let next = if gfx.window.fullscreen().is_some() {
                None
            } else {
                Some(Fullscreen::Borderless(None))
            };
            gfx.window.set_fullscreen(next);
            self.request_redraw();
        }
    }

    fn keyboard(&mut self, event: &KeyEvent) {
        let mods = to_modifiers(self.modifiers);
        // Ctrl+Alt+F（在任何焦点下）或 F11（非文字/视频焦点下）切换无边框全屏。
        if event.state == ElementState::Pressed && !event.repeat {
            let is_f = matches!(&event.logical_key, WinitKey::Character(s) if s.eq_ignore_ascii_case("f"))
                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::KeyF));
            let ctrl_alt_f = mods.ctrl && mods.alt && !mods.meta && is_f;
            let plain_f11 = !matches!(self.focus, Some(Focus::Video(_) | Focus::Field(_, _)))
                && matches!(&event.logical_key, WinitKey::Named(NamedKey::F11));
            if ctrl_alt_f || plain_f11 {
                self.toggle_fullscreen();
                return;
            }
        }
        // 视频画面获得焦点时按物理键发送按下与松开（支持长按连发，包括退格与方向键）。
        if let Some(Focus::Video(page)) = self.focus {
            if let PhysicalKey::Code(code) = event.physical_key
                && let Some(usage) = crate::hid::hid_usage(code)
            {
                let pressed = event.state == ElementState::Pressed;
                self.host
                    .video_input(page, VideoInput::Key { usage, pressed });
            }
            return;
        }
        if event.state != ElementState::Pressed {
            return;
        }
        // 新的按键开始：上一个按键的文字不再用于去重。
        self.last_key_text = None;
        let mods = to_modifiers(self.modifiers);
        let cmd = if cfg!(target_os = "macos") {
            mods.meta && !mods.ctrl && !mods.alt
        } else {
            mods.ctrl && !mods.meta && !mods.alt
        };
        // 页面快捷切换：Cmd+1..5（macOS）或 Ctrl+1..5（Win/Linux，非输入框与终端焦点）。
        if cmd
            && !matches!(self.focus, Some(Focus::Terminal(_)))
            && let WinitKey::Character(s) = &event.logical_key
            && let Ok(n) = s.parse::<usize>()
            && (1..=9).contains(&n)
            && let Some(target_page) = self.state.pages().get(n - 1).map(|p| p.id)
        {
            self.dispatch(Action::Select(target_page));
            return;
        }
        // 剪贴板粘贴（Cmd+V / Ctrl+V in Field；Cmd+V / Ctrl+Shift+V in Terminal）与复制/清空。
        // Windows 下按住 Ctrl 或开启中文输入法时 logical_key 可能变成控制字符，因此同时兼容物理键。
        if cmd {
            let is_a = matches!(&event.logical_key, WinitKey::Character(s) if s.eq_ignore_ascii_case("a"))
                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::KeyA));
            let is_x = matches!(&event.logical_key, WinitKey::Character(s) if s.eq_ignore_ascii_case("x"))
                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::KeyX));
            let is_v = matches!(&event.logical_key, WinitKey::Character(s) if s.eq_ignore_ascii_case("v"))
                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::KeyV));
            let is_c = matches!(&event.logical_key, WinitKey::Character(s) if s.eq_ignore_ascii_case("c"))
                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::KeyC));
            if is_a && let Some(Focus::Field(_, field)) = self.focus {
                let len = field_value(&self.last_view, field)
                    .map_or(0, |v| v.chars().count());
                self.field_caret = len;
                self.field_select_all = len > 0;
                self.request_redraw();
                return;
            } else if is_x && let Some(Focus::Field(page, field)) = self.focus {
                if let Some((val, secret)) = field_value_and_secret(&self.last_view, field)
                    && !secret
                    && !val.is_empty()
                {
                    let _ = self.host.clipboard_write(&val);
                    self.field_caret = 0;
                    self.field_select_all = false;
                    self.host.field_changed(page, field, String::new());
                    self.request_redraw();
                }
                return;
            } else if is_v {
                match self.focus {
                    Some(Focus::Field(page, field)) => {
                        if let Some(clip) = self.host.clipboard_read() {
                            let clean: String =
                                clip.chars().filter(|c| !c.is_control()).collect();
                            if !clean.is_empty() {
                                let inserted = clean.chars().count();
                                let next = if self.field_select_all {
                                    self.field_select_all = false;
                                    self.field_caret = inserted;
                                    clean
                                } else {
                                    let cur =
                                        field_value(&self.last_view, field).unwrap_or_default();
                                    let len = cur.chars().count();
                                    let pos = self.field_caret.min(len);
                                    let (a, b) = split_at_char(&cur, pos);
                                    self.field_caret = pos + inserted;
                                    format!("{a}{clean}{b}")
                                };
                                self.host.field_changed(page, field, next);
                                self.request_redraw();
                            }
                        }
                        return;
                    }
                    Some(Focus::Terminal(page))
                        if cfg!(target_os = "macos") || mods.shift =>
                    {
                        if let Some(clip) = self.host.clipboard_read()
                            && !clip.is_empty()
                        {
                            self.host.key_input(page, KeyInput::Text(clip));
                            self.request_redraw();
                        }
                        return;
                    }
                    _ => {}
                }
            } else if is_c
                && let Some(Focus::Field(_, field)) = self.focus
            {
                if let Some((val, secret)) = field_value_and_secret(&self.last_view, field)
                    && !secret
                    && !val.is_empty()
                    && self.host.clipboard_write(&val)
                {
                    self.show_toast("已复制到剪贴板");
                }
                return;
            }
        }
        // 清空输入框：Cmd+Backspace（macOS）或 Ctrl+U（通用）。
        if let Some(Focus::Field(page, field)) = self.focus {
            let is_u = matches!(&event.logical_key, WinitKey::Character(s) if s.eq_ignore_ascii_case("u"))
                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::KeyU));
            let clear = (cfg!(target_os = "macos")
                && mods.meta
                && matches!(&event.logical_key, WinitKey::Named(NamedKey::Backspace)))
                || (mods.ctrl && is_u);
            if clear {
                self.field_caret = 0;
                self.field_select_all = false;
                self.host.field_changed(page, field, String::new());
                self.request_redraw();
                return;
            }
        }
        // 其他 Command 组合键留给系统和应用菜单。
        if mods.meta {
            return;
        }
        match self.focus {
            Some(Focus::Field(page, field)) => match &event.logical_key {
                WinitKey::Named(NamedKey::Enter) => {
                    if let Some(action) = field_submit(&self.last_view, field) {
                        self.dispatch(Action::Invoke(page, action));
                    }
                }
                WinitKey::Named(NamedKey::ArrowLeft) => {
                    let len = field_value(&self.last_view, field).map_or(0, |v| v.chars().count());
                    if self.field_select_all {
                        self.field_select_all = false;
                        self.field_caret = 0;
                    } else {
                        self.field_caret = self.field_caret.min(len).saturating_sub(1);
                    }
                    self.request_redraw();
                }
                WinitKey::Named(NamedKey::ArrowRight) => {
                    let len = field_value(&self.last_view, field).map_or(0, |v| v.chars().count());
                    if self.field_select_all {
                        self.field_select_all = false;
                        self.field_caret = len;
                    } else {
                        self.field_caret = (self.field_caret + 1).min(len);
                    }
                    self.request_redraw();
                }
                WinitKey::Named(NamedKey::Home) => {
                    self.field_select_all = false;
                    self.field_caret = 0;
                    self.request_redraw();
                }
                WinitKey::Named(NamedKey::End) => {
                    self.field_select_all = false;
                    self.field_caret =
                        field_value(&self.last_view, field).map_or(0, |v| v.chars().count());
                    self.request_redraw();
                }
                WinitKey::Named(NamedKey::Backspace) => {
                    let cur = field_value(&self.last_view, field).unwrap_or_default();
                    if self.field_select_all {
                        self.field_select_all = false;
                        self.field_caret = 0;
                        self.host.field_changed(page, field, String::new());
                        self.request_redraw();
                    } else {
                        let chars: Vec<char> = cur.chars().collect();
                        let pos = self.field_caret.min(chars.len());
                        if pos > 0 {
                            let del_from = if mods.alt || mods.ctrl {
                                word_start_before(&chars, pos)
                            } else {
                                pos - 1
                            };
                            let next: String = chars[..del_from]
                                .iter()
                                .chain(&chars[pos..])
                                .collect();
                            self.field_caret = del_from;
                            self.host.field_changed(page, field, next);
                            self.request_redraw();
                        }
                    }
                }
                WinitKey::Named(NamedKey::Delete) => {
                    let cur = field_value(&self.last_view, field).unwrap_or_default();
                    if self.field_select_all {
                        self.field_select_all = false;
                        self.field_caret = 0;
                        self.host.field_changed(page, field, String::new());
                        self.request_redraw();
                    } else {
                        let chars: Vec<char> = cur.chars().collect();
                        let pos = self.field_caret.min(chars.len());
                        if pos < chars.len() {
                            let next: String = chars[..pos]
                                .iter()
                                .chain(&chars[pos + 1..])
                                .collect();
                            self.host.field_changed(page, field, next);
                            self.request_redraw();
                        }
                    }
                }
                WinitKey::Named(NamedKey::Escape) => {
                    self.field_select_all = false;
                    self.blurred = true;
                    self.set_focus(None);
                }
                _ => {
                    if !mods.ctrl
                        && let Some(text) = &event.text
                    {
                        self.key_text(text);
                    }
                }
            },
            Some(Focus::Terminal(page)) => match to_key_input(event, mods) {
                Some(KeyInput::Text(text)) => self.key_text(&text),
                Some(input) => self.host.key_input(page, input),
                None => {}
            },
            Some(Focus::Video(_)) | None => {}
        }
    }

    /// 校验焦点仍然存在；没有焦点且用户未主动取消时，自动聚焦终端或第一个输入框。
    fn ensure_focus(&mut self, page: Option<PageId>, view: &View) {
        let Some(page) = page else {
            self.set_focus(None);
            return;
        };
        let targets = focus_targets(page, view);
        if self.focus.is_some_and(|f| targets.contains(&f)) {
            return;
        }
        let preferred = targets
            .iter()
            .find(|f| matches!(f, Focus::Terminal(_)))
            .or_else(|| targets.first())
            .copied();
        self.set_focus(if self.blurred { None } else { preferred });
    }

    fn scroll_by(&mut self, dy: f32) {
        self.scroll = (self.scroll + dy).clamp(0.0, self.max_scroll);
        self.request_redraw();
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        if self.gfx.as_ref().is_none_or(|g| g.minimized) {
            return;
        }
        let page = self.state.current().map(|p| p.id);
        let page_view = match page {
            Some(id) => self.host.view(id),
            None => View::new(),
        };
        self.ensure_focus(page, &page_view);
        let Some(g) = &mut self.gfx else {
            return;
        };
        let current = self.state.current();
        let frame = Frame {
            product: &self.product,
            version: &self.version,
            pages: self.state.pages(),
            current,
            view: &page_view,
            theme: Theme::pick(self.dark),
            dark: self.dark,
            toast: self.toast.as_ref().map(|(m, _)| m.as_str()),
            width: g.config.width as f32,
            height: g.config.height as f32,
            scale: g.window.scale_factor() as f32 * self.zoom,
            scroll: self.scroll,
            hover: self.hover,
            pressed: self.pressed,
            focus: self.focus,
            field_caret: matches!(self.focus, Some(Focus::Field(..))).then_some(self.field_caret),
            field_select_all: self.field_select_all,
            fullscreen: g.window.fullscreen().is_some(),
        };
        let scene = scene::build(&frame, &mut self.text);
        self.scroll = scene.scroll;
        self.max_scroll = scene.max_scroll;
        if scene.terminal_size != self.terminal_size_sent {
            if let Some((page, cols, rows)) = scene.terminal_size {
                self.host.terminal_resize(page, cols, rows);
                g.window.request_redraw();
            }
            self.terminal_size_sent = scene.terminal_size;
        }

        let surface_texture = match g.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) => t,
            // 窗口尚未显示（macOS 在窗口可见前报告 Occluded）或暂时取不到帧：
            // 不忙等，稍后重试一次；窗口变为可见时 Occluded(false) 也会触发重画。
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                self.retry_at = Some(Instant::now() + RETRY_DELAY);
                event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + RETRY_DELAY));
                return;
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Suboptimal(_) => {
                g.surface.configure(&g.device, &g.config);
                g.window.request_redraw();
                return;
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                match g.instance.create_surface(g.window.clone()) {
                    Ok(surface) => {
                        g.surface = surface;
                        g.surface.configure(&g.device, &g.config);
                        g.window.request_redraw();
                    }
                    Err(e) => {
                        self.error = Some(e.into());
                        event_loop.exit();
                    }
                }
                return;
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                self.error = Some(UiError::Surface("validation error".to_owned()));
                event_loop.exit();
                return;
            }
        };
        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let result = g.renderer.render(
            &g.device,
            &g.queue,
            RenderTarget {
                view: &view,
                width: g.config.width,
                height: g.config.height,
            },
            &scene,
            &mut self.text,
        );
        g.window.pre_present_notify();
        g.queue.present(surface_texture);
        self.hits = scene.hits;
        self.focus_areas = scene.focus_areas;
        self.drag_areas = scene.drag_areas;
        self.video_areas = scene.video_areas;
        self.last_view = page_view;
        if let Err(e) = result {
            self.error = Some(e);
            event_loop.exit();
        }
    }

    fn touch(&mut self, t: Touch) {
        // 视频画面上的触摸（手机、平板、头显的手柄射线与捏合）当作左键按下、移动、松开。
        if let Some((id, page)) = self.video_touch {
            if id == t.id {
                if let Some(area) = self.video_areas.iter().find(|a| a.page == page).copied() {
                    let (x, y) = area.normalize(t.location.x as f32, t.location.y as f32);
                    self.host
                        .video_input(page, VideoInput::PointerMove { x, y });
                }
                if matches!(t.phase, TouchPhase::Ended | TouchPhase::Cancelled) {
                    self.host.video_input(
                        page,
                        VideoInput::Button {
                            button: 1,
                            pressed: false,
                        },
                    );
                    self.video_touch = None;
                }
            }
            return;
        }
        if t.phase == TouchPhase::Started
            && let Some(area) = self.video_at(t.location)
        {
            self.blurred = false;
            self.set_focus(Some(Focus::Video(area.page)));
            let (x, y) = area.normalize(t.location.x as f32, t.location.y as f32);
            self.host
                .video_input(area.page, VideoInput::PointerMove { x, y });
            self.host.video_input(
                area.page,
                VideoInput::Button {
                    button: 1,
                    pressed: true,
                },
            );
            self.video_touch = Some((t.id, area.page));
            return;
        }
        let slop = TOUCH_SLOP * self.scale();
        match t.phase {
            TouchPhase::Started => {
                if let Some(area) = self.drag_at(t.location) {
                    self.dragging = Some((area, t.location, Some(t.id)));
                    return;
                }
                self.pressed = self.hit_at(t.location);
                self.touch = Some(TouchState {
                    id: t.id,
                    start: t.location,
                    last: t.location,
                    scrolling: false,
                });
                self.request_redraw();
            }
            TouchPhase::Moved => {
                if self.dragging.is_some_and(|(_, _, id)| id == Some(t.id)) {
                    self.drag_move(t.location);
                    return;
                }
                let Some(ts) = &mut self.touch else { return };
                if ts.id != t.id {
                    return;
                }
                let dy_total = (t.location.y - ts.start.y).abs() as f32;
                let dx_total = (t.location.x - ts.start.x).abs() as f32;
                if !ts.scrolling && dy_total.max(dx_total) > slop {
                    ts.scrolling = true;
                    self.pressed = None;
                }
                let dy = (ts.last.y - t.location.y) as f32;
                ts.last = t.location;
                if ts.scrolling {
                    self.scroll_by(dy);
                }
            }
            TouchPhase::Ended => {
                if self.dragging.is_some_and(|(_, _, id)| id == Some(t.id)) {
                    self.drag_end();
                    return;
                }
                let tapped = self
                    .touch
                    .take()
                    .filter(|ts| ts.id == t.id && !ts.scrolling)
                    .is_some();
                let pressed = self.pressed.take();
                if tapped {
                    self.click(t.location, pressed);
                }
                self.request_redraw();
            }
            TouchPhase::Cancelled => {
                self.touch = None;
                self.pressed = None;
                self.request_redraw();
            }
        }
    }
}

impl ApplicationHandler<Wake> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gfx.is_some() {
            return;
        }
        match Gfx::new(event_loop) {
            Ok(g) => {
                // 默认采用现代专业深色工作台主题（侧栏左下角随时可一键切换浅色）。
                self.dark = true;
                g.window.request_redraw();
                self.gfx = Some(g);
            }
            Err(e) => {
                self.error = Some(e);
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, _event: Wake) {
        self.tick_host();
        if self.host.should_exit() {
            event_loop.exit();
        }
    }

    fn new_events(&mut self, event_loop: &ActiveEventLoop, _cause: StartCause) {
        let now = Instant::now();
        if now >= self.next_tick {
            self.tick_host();
            if self.host.should_exit() {
                event_loop.exit();
                return;
            }
            self.next_tick = now + TICK_INTERVAL;
        }
        if self.retry_at.is_some_and(|retry| now >= retry) {
            self.retry_at = None;
            self.request_redraw();
        }
        let wake = self
            .retry_at
            .map(|retry| retry.min(self.next_tick))
            .unwrap_or(self.next_tick);
        event_loop.set_control_flow(ControlFlow::WaitUntil(wake));
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        self.gfx = None;
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Some(g) = &mut self.gfx {
                    g.resize(size);
                    if !g.minimized {
                        g.window.request_redraw();
                    }
                }
            }
            WindowEvent::ScaleFactorChanged { .. } | WindowEvent::Occluded(false) => {
                self.request_redraw()
            }
            WindowEvent::Focused(focused) => {
                self.window_focused = focused;
                if !focused && matches!(self.focus, Some(Focus::Video(_))) {
                    self.set_focus(None);
                }
                self.request_redraw();
            }
            WindowEvent::ThemeChanged(_) => {
                // 保持用户或默认的专业深色工作台主题，防止 Windows 浅色系统启动时把界面重置为浅色。
            }
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = Some(position);
                if self.dragging.is_some() {
                    self.drag_move(position);
                    self.update_cursor_icon();
                    return;
                }
                self.video_pointer(position);
                let hover = self.hit_at(position);
                if hover != self.hover {
                    self.hover = hover;
                    self.request_redraw();
                }
                self.update_cursor_icon();
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor = None;
                self.hover = None;
                self.pressed = None;
                self.update_cursor_icon();
                self.request_redraw();
            }
            WindowEvent::MouseInput { state, button, .. }
                if button_number(button)
                    .is_some_and(|n| self.video_button(n, state == ElementState::Pressed)) => {}
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                let at = self.cursor.and_then(|p| self.hit_at(p));
                match state {
                    ElementState::Pressed => {
                        if let Some(area) = self.cursor.and_then(|p| self.drag_at(p))
                            && let Some(p) = self.cursor
                        {
                            self.dragging = Some((area, p, None));
                        } else {
                            self.pressed = at;
                        }
                    }
                    ElementState::Released if self.dragging.is_some() => self.drag_end(),
                    ElementState::Released => {
                        let pressed = self.pressed.take();
                        if let Some(p) = self.cursor
                            && (at == pressed || pressed.is_none())
                        {
                            self.click(p, pressed);
                        }
                    }
                }
                self.update_cursor_icon();
                self.request_redraw();
            }
            WindowEvent::MouseWheel { delta, .. }
                if let Some(area) = self.cursor.and_then(|p| self.video_at(p)) =>
            {
                // 视频画面上的滚动发给对方（逻辑像素，正值为向上、向右）。
                let s = f64::from(self.scale().max(0.1));
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (f64::from(x) * 40.0, f64::from(y) * 40.0),
                    MouseScrollDelta::PixelDelta(p) => (p.x / s, p.y / s),
                };
                self.host.video_input(
                    area.page,
                    VideoInput::Wheel {
                        dx: dx.round() as i32,
                        dy: dy.round() as i32,
                    },
                );
            }
            WindowEvent::MouseWheel { delta, .. }
                if let Some(Focus::Terminal(page)) = self.cursor.and_then(|p| self.focus_at(p)) =>
            {
                let lines = match delta {
                    MouseScrollDelta::LineDelta(_, y) => (y * 3.0).round() as i32,
                    MouseScrollDelta::PixelDelta(p) => {
                        let step = (p.y / f64::from((24.0 * self.scale()).max(1.0))).round() as i32;
                        if step == 0 && p.y.abs() > 2.0 {
                            if p.y > 0.0 { 1 } else { -1 }
                        } else {
                            step
                        }
                    }
                };
                if lines != 0 {
                    self.host.terminal_scroll(page, lines);
                    self.request_redraw();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let dy = match delta {
                    MouseScrollDelta::LineDelta(_, y) => -y * WHEEL_LINE * self.scale(),
                    MouseScrollDelta::PixelDelta(p) => -p.y as f32,
                };
                self.scroll_by(dy);
            }
            WindowEvent::Touch(t) => self.touch(t),
            WindowEvent::DroppedFile(path) => {
                if let Some(page) = self.state.current().map(|p| p.id) {
                    self.host.files_dropped(page, vec![path]);
                    self.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::KeyboardInput { event, .. } => self.keyboard(&event),
            WindowEvent::Ime(Ime::Commit(text)) => self.ime_commit(&text),
            _ => {}
        }
    }
}

fn to_modifiers(m: ModifiersState) -> Modifiers {
    Modifiers {
        ctrl: m.control_key(),
        alt: m.alt_key(),
        shift: m.shift_key(),
        meta: m.super_key(),
    }
}

/// winit 按键 → 通用键盘输入。
fn to_key_input(event: &KeyEvent, mods: Modifiers) -> Option<KeyInput> {
    let key = |k: Key| Some(KeyInput::Key { key: k, mods });
    match &event.logical_key {
        WinitKey::Named(named) => match named {
            NamedKey::Enter => key(Key::Enter),
            NamedKey::Backspace => key(Key::Backspace),
            NamedKey::Tab => key(Key::Tab),
            NamedKey::Escape => key(Key::Escape),
            NamedKey::ArrowUp => key(Key::Up),
            NamedKey::ArrowDown => key(Key::Down),
            NamedKey::ArrowLeft => key(Key::Left),
            NamedKey::ArrowRight => key(Key::Right),
            NamedKey::Home => key(Key::Home),
            NamedKey::End => key(Key::End),
            NamedKey::PageUp => key(Key::PageUp),
            NamedKey::PageDown => key(Key::PageDown),
            NamedKey::Delete => key(Key::Delete),
            NamedKey::Insert => key(Key::Insert),
            NamedKey::F1 => key(Key::F(1)),
            NamedKey::F2 => key(Key::F(2)),
            NamedKey::F3 => key(Key::F(3)),
            NamedKey::F4 => key(Key::F(4)),
            NamedKey::F5 => key(Key::F(5)),
            NamedKey::F6 => key(Key::F(6)),
            NamedKey::F7 => key(Key::F(7)),
            NamedKey::F8 => key(Key::F(8)),
            NamedKey::F9 => key(Key::F(9)),
            NamedKey::F10 => key(Key::F(10)),
            NamedKey::F11 => key(Key::F(11)),
            NamedKey::F12 => key(Key::F(12)),
            NamedKey::Space if mods.ctrl => key(Key::Char(' ')),
            _ => event.text.as_ref().map(|t| KeyInput::Text(t.to_string())),
        },
        WinitKey::Character(c) => {
            // macOS 的 Option 用于输入特殊字符，按文字处理；其他系统的 Alt 作为修饰键。
            let alt_as_modifier = mods.alt && !cfg!(target_os = "macos");
            if mods.ctrl || alt_as_modifier {
                c.chars().next().and_then(|ch| key(Key::Char(ch)))
            } else {
                Some(KeyInput::Text(
                    event
                        .text
                        .as_ref()
                        .map_or_else(|| c.to_string(), |t| t.to_string()),
                ))
            }
        }
        _ => event.text.as_ref().map(|t| KeyInput::Text(t.to_string())),
    }
}

/// 鼠标按钮的线上编号：1 左、2 右、3 中、4 后退、5 前进。
fn button_number(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(1),
        MouseButton::Right => Some(2),
        MouseButton::Middle => Some(3),
        MouseButton::Back => Some(4),
        MouseButton::Forward => Some(5),
        MouseButton::Other(_) => None,
    }
}

fn focus_targets(page: PageId, view: &View) -> Vec<Focus> {
    view.blocks
        .iter()
        .filter_map(|b| match b {
            Block::Field { id, .. } => Some(Focus::Field(page, *id)),
            Block::Terminal(_) => Some(Focus::Terminal(page)),
            Block::Video(_) | Block::VideoGrid(_) => Some(Focus::Video(page)),
            _ => None,
        })
        .collect()
}

fn field_value(view: &View, field: rf_ui_core::FieldId) -> Option<String> {
    field_value_and_secret(view, field).map(|(v, _)| v)
}

fn field_value_and_secret(view: &View, field: rf_ui_core::FieldId) -> Option<(String, bool)> {
    view.blocks.iter().find_map(|b| match b {
        Block::Field {
            id, value, secret, ..
        } if *id == field => Some((value.clone(), *secret)),
        _ => None,
    })
}

fn split_at_char(s: &str, char_idx: usize) -> (&str, &str) {
    let byte_idx = s
        .char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(i, _)| i);
    (&s[..byte_idx], &s[byte_idx..])
}

fn word_start_before(chars: &[char], pos: usize) -> usize {
    let mut i = pos;
    while i > 0 && chars[i - 1].is_whitespace() {
        i -= 1;
    }
    while i > 0 && !chars[i - 1].is_whitespace() {
        i -= 1;
    }
    i
}

fn field_submit(view: &View, field: rf_ui_core::FieldId) -> Option<rf_ui_core::ActionId> {
    view.blocks.iter().find_map(|b| match b {
        Block::Field { id, submit, .. } if *id == field => *submit,
        _ => None,
    })
}
