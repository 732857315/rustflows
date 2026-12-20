//! 跨平台快捷小悬浮球与贴边自动隐藏（macOS / Windows / Linux / Android / Meta Quest / iOS）：
//!
//! - **桌面端（macOS / Windows / Linux）**：独立的透明无边框置顶小窗口（[`DesktopOrb`]），
//!   共享主窗口 GPU 设备与渲染管线，支持跨屏自由拖动、松手自动吸附左右屏幕边缘、
//!   空闲 1.4 秒自动缩成纤细贴边胶囊（鼠标靠近瞬间滑出）、左键一键显隐主窗口、右键弹出快捷菜单；
//!   开启隐私黑屏防窥时自动隐身避让。
//! - **移动端与 XR（Android / Meta Quest / iOS）**：统一 UI 顶层贴边悬浮球（[`InAppOrb`]），
//!   支持触控/射线沿左右边缘拖动、松手吸边、空闲 2.2 秒半隐藏贴边以及一键切页/退后台。

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use std::sync::Arc;
use std::time::{Duration, Instant};

use rf_ui_core::{OrbStatus, PageId, UiRuntimeConfig};
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use rf_ui_core::VideoAdjust;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use winit::dpi::{PhysicalPosition, PhysicalSize};
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use winit::event::{ElementState, MouseButton, WindowEvent};
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use winit::event_loop::ActiveEventLoop;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use winit::monitor::MonitorHandle;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use winit::window::{CursorIcon, Window, WindowId, WindowLevel};

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use crate::UiError;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use crate::render::{RenderTarget, Renderer};
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use crate::scene::{self, ImageQuad};
use crate::scene::{Quad, Rect, Scene, TextItem};
use crate::text::{Style, TextEngine};
use crate::theme::{Rgba, Theme};

/// 桌面端独立悬浮球窗口标题（供 macOS/Windows 平台层精确配置透明/全 Space/无任务栏属性）。
#[allow(dead_code)]
pub(crate) const ORB_TITLE: &str = "RustFlows 悬浮球";

#[allow(dead_code)]
const ORB_SIZE_LP: f32 = 54.0;
#[allow(dead_code)]
const TUCK_W_LP: f32 = 14.0;
#[allow(dead_code)]
const TUCK_H_LP: f32 = 60.0;
#[allow(dead_code)]
const MENU_W_LP: f32 = 224.0;
#[allow(dead_code)]
const MENU_H_LP: f32 = 212.0;
#[allow(dead_code)]
const EDGE_INSET_LP: f32 = 10.0;
#[allow(dead_code)]
const DRAG_SLOP_PX: f32 = 6.0;
#[allow(dead_code)]
const DESKTOP_TUCK_DELAY: Duration = Duration::from_millis(1400);
#[allow(dead_code)]
const MOBILE_TUCK_DELAY: Duration = Duration::from_millis(2200);

/// 悬浮球触发的宿主操作指令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum OrbCommand {
    /// 切换主窗口显示/隐藏（桌面端）。
    ToggleMainWindow,
    /// 打开主窗口并跳转到指定页面。
    OpenPage(PageId),
    /// 请求彻底退出应用程序。
    RequestExit,
    /// 请求将应用静默退到后台（Android / Meta Quest）。
    MoveToBackground,
    /// 持久化用户拖动后的停靠边缘（`0` 左 / `1` 右）与纵向百分比（`5..=95`）。
    PersistPos(u8, u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrbEdge {
    Left,
    Right,
}

impl OrbEdge {
    const fn from_u8(v: u8) -> Self {
        if v == 0 { Self::Left } else { Self::Right }
    }

    const fn as_u8(self) -> u8 {
        match self {
            Self::Left => 0,
            Self::Right => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum MenuAction {
    ToggleMain,
    OpenDevices,
    OpenDesktop,
    OpenTerminal,
    OpenSettings,
    MoveBackground,
    ExitApp,
}

#[derive(Debug, Clone, Copy)]
struct MenuRow {
    rect: Rect,
    action: MenuAction,
}

fn status_dot_color(status: OrbStatus) -> Rgba {
    if status.remote_active {
        [0.24, 0.56, 1.0, 1.0]
    } else if status.online_peers > 0 {
        [0.16, 0.80, 0.44, 1.0]
    } else {
        [0.48, 0.56, 0.66, 0.95]
    }
}

fn orb_palette(theme: Theme) -> (Rgba, Rgba, Rgba, Rgba, Rgba) {
    // (本体玻璃底色, 外圈描边色, 悬浮高亮底色, 文字主色, 副文字色)
    if theme.bg[0] < 0.25 {
        (
            [0.09, 0.11, 0.15, 0.92],
            [0.32, 0.58, 0.96, 0.72],
            [0.17, 0.21, 0.29, 0.96],
            [0.95, 0.97, 1.0, 1.0],
            [0.64, 0.70, 0.78, 1.0],
        )
    } else {
        (
            [0.97, 0.98, 1.0, 0.94],
            [0.18, 0.48, 0.94, 0.78],
            [0.90, 0.94, 0.99, 0.98],
            [0.10, 0.13, 0.18, 1.0],
            [0.42, 0.47, 0.55, 1.0],
        )
    }
}

/// 桌面端独立透明悬浮球窗口（macOS / Windows / Linux）。
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(crate) struct DesktopOrb {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    renderer: Renderer,
    transparent_surface: bool,
    visible: bool,
    needs_configure: bool,
    edge: OrbEdge,
    y_pct: f32,
    auto_hide: bool,
    tucked: bool,
    hovering: bool,
    menu_open: bool,
    tuck_at: Option<Instant>,
    cursor: (f32, f32),
    dragging: bool,
    drag_moved: bool,
    press_local: (f32, f32),
    menu_rows: Vec<MenuRow>,
    hover_row: Option<usize>,
    last_rect: Option<(i32, i32, u32, u32)>,
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
impl DesktopOrb {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        event_loop: &ActiveEventLoop,
        instance: &wgpu::Instance,
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        main_format: wgpu::TextureFormat,
        monitor: Option<MonitorHandle>,
        cfg: UiRuntimeConfig,
    ) -> Result<Self, UiError> {
        #[allow(unused_mut)]
        let mut attrs = Window::default_attributes()
            .with_title(ORB_TITLE)
            .with_decorations(false)
            .with_resizable(false)
            .with_transparent(true)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_visible(false);
        #[cfg(target_os = "windows")]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            attrs = attrs.with_skip_taskbar(true).with_active(false);
        }
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::WindowAttributesExtMacOS;
            attrs = attrs.with_has_shadow(false);
        }
        let window = Arc::new(event_loop.create_window(attrs)?);
        let surface = instance.create_surface(window.clone())?;
        let caps = surface.get_capabilities(adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| *f == main_format)
            .or_else(|| caps.formats.iter().copied().find(|f| !f.is_srgb()))
            .or_else(|| caps.formats.first().copied())
            .ok_or(UiError::NoSurfaceFormat)?;
        let (alpha_mode, transparent_surface) =
            if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::PreMultiplied) {
                (wgpu::CompositeAlphaMode::PreMultiplied, true)
            } else if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::PostMultiplied) {
                (wgpu::CompositeAlphaMode::PostMultiplied, true)
            } else if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Inherit) {
                (wgpu::CompositeAlphaMode::Inherit, true)
            } else {
                (
                    caps.alpha_modes
                        .first()
                        .copied()
                        .unwrap_or(wgpu::CompositeAlphaMode::Opaque),
                    false,
                )
            };
        let scale = window.scale_factor() as f32;
        let init_px = (ORB_SIZE_LP * scale).round().max(1.0) as u32;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: init_px,
            height: init_px,
            present_mode: wgpu::PresentMode::AutoVsync,
            alpha_mode,
            desired_maximum_frame_latency: 2,
            view_formats: Vec::new(),
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(device, &config);
        let renderer = Renderer::new(device, queue, format);

        let mut orb = Self {
            window,
            surface,
            config,
            renderer,
            transparent_surface,
            visible: false,
            needs_configure: false,
            edge: OrbEdge::from_u8(cfg.orb_edge),
            y_pct: (f32::from(cfg.orb_y_pct.clamp(5, 95))) / 100.0,
            auto_hide: cfg.orb_auto_hide,
            tucked: cfg.orb_auto_hide,
            hovering: false,
            menu_open: false,
            tuck_at: None,
            cursor: (0.0, 0.0),
            dragging: false,
            drag_moved: false,
            press_local: (0.0, 0.0),
            menu_rows: Vec::new(),
            hover_row: None,
            last_rect: None,
        };
        orb.sync_geometry(monitor.as_ref());
        Ok(orb)
    }

    pub(crate) fn window_id(&self) -> WindowId {
        self.window.id()
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.visible
    }

    pub(crate) fn next_wake(&self) -> Option<Instant> {
        self.tuck_at
    }

    pub(crate) fn apply_config(&mut self, cfg: UiRuntimeConfig, monitor: Option<&MonitorHandle>) {
        if self.auto_hide != cfg.orb_auto_hide {
            self.auto_hide = cfg.orb_auto_hide;
            if !self.auto_hide {
                self.tucked = false;
                self.tuck_at = None;
            } else if !self.hovering && !self.dragging && !self.menu_open {
                self.tuck_at = Some(Instant::now() + DESKTOP_TUCK_DELAY);
            }
            self.sync_geometry(monitor);
            self.request_redraw();
        }
        if !self.dragging {
            let next_edge = OrbEdge::from_u8(cfg.orb_edge);
            let next_y = f32::from(cfg.orb_y_pct.clamp(5, 95)) / 100.0;
            if self.edge != next_edge || (self.y_pct - next_y).abs() > 0.005 {
                self.edge = next_edge;
                self.y_pct = next_y;
                self.sync_geometry(monitor);
                self.request_redraw();
            }
        }
    }

    pub(crate) fn set_visible(&mut self, show: bool, monitor: Option<&MonitorHandle>) -> bool {
        if self.visible == show {
            return false;
        }
        self.visible = show;
        if show {
            self.sync_geometry(monitor);
            self.window.set_visible(true);
            self.window.request_redraw();
            if self.auto_hide && !self.hovering && !self.menu_open && !self.tucked {
                self.tuck_at = Some(Instant::now() + DESKTOP_TUCK_DELAY);
            }
        } else {
            self.menu_open = false;
            self.dragging = false;
            self.tuck_at = None;
            self.window.set_visible(false);
        }
        true
    }

    pub(crate) fn tick_timers(&mut self, now: Instant, monitor: Option<&MonitorHandle>) {
        if !self.visible {
            return;
        }
        if let Some(deadline) = self.tuck_at
            && now >= deadline
        {
            self.tuck_at = None;
            if self.auto_hide && !self.hovering && !self.dragging && !self.menu_open && !self.tucked
            {
                self.tucked = true;
                self.sync_geometry(monitor);
                self.request_redraw();
            }
        }
    }

    pub(crate) fn request_redraw(&self) {
        if self.visible {
            self.window.request_redraw();
        }
    }

    fn desired_logical_size(&self) -> (f32, f32) {
        if self.menu_open {
            (MENU_W_LP, MENU_H_LP)
        } else if self.auto_hide && self.tucked && !self.hovering && !self.dragging {
            (TUCK_W_LP, TUCK_H_LP)
        } else {
            (ORB_SIZE_LP, ORB_SIZE_LP)
        }
    }

    fn monitor_bounds(&self, fallback: Option<&MonitorHandle>) -> (i32, i32, i32, i32) {
        let mon = self
            .window
            .current_monitor()
            .or_else(|| fallback.cloned())
            .or_else(|| self.window.primary_monitor());
        if let Some(m) = mon {
            let p = m.position();
            let s = m.size();
            (p.x, p.y, s.width.max(320) as i32, s.height.max(240) as i32)
        } else {
            (0, 0, 1440, 900)
        }
    }

    fn sync_geometry(&mut self, fallback_monitor: Option<&MonitorHandle>) {
        if self.dragging && self.drag_moved {
            return;
        }
        let scale = self.window.scale_factor() as f32;
        let (lw, lh) = self.desired_logical_size();
        let pw = (lw * scale).round().max(1.0) as u32;
        let ph = (lh * scale).round().max(1.0) as u32;
        let (mx, my, mw, mh) = self.monitor_bounds(fallback_monitor);
        let inset = if self.auto_hide && self.tucked && !self.hovering && !self.menu_open {
            0
        } else {
            (EDGE_INSET_LP * scale).round() as i32
        };
        let x = match self.edge {
            OrbEdge::Left => mx + inset,
            OrbEdge::Right => mx + mw - pw as i32 - inset,
        };
        let avail_h = (mh - ph as i32 - (16.0 * scale).round() as i32).max(1);
        let margin_top = (8.0 * scale).round() as i32;
        let y = my + margin_top + (avail_h as f32 * self.y_pct.clamp(0.05, 0.95)).round() as i32;
        let rect = (x, y, pw, ph);
        if self.last_rect == Some(rect) {
            return;
        }
        self.last_rect = Some(rect);
        let _ = self.window.request_inner_size(PhysicalSize::new(pw, ph));
        self.window.set_outer_position(PhysicalPosition::new(x, y));
        if self.config.width != pw || self.config.height != ph {
            self.config.width = pw;
            self.config.height = ph;
            self.needs_configure = true;
        }
    }

    pub(crate) fn handle_event(
        &mut self,
        event: WindowEvent,
        fallback_monitor: Option<&MonitorHandle>,
    ) -> (Vec<OrbCommand>, bool) {
        let mut cmds = Vec::new();
        let mut needs_redraw = false;
        match event {
            WindowEvent::Resized(size) => {
                if size.width > 0 && size.height > 0 {
                    if self.config.width != size.width || self.config.height != size.height {
                        self.config.width = size.width;
                        self.config.height = size.height;
                        self.needs_configure = true;
                    }
                    needs_redraw = true;
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                self.needs_configure = true;
                self.last_rect = None;
                self.sync_geometry(fallback_monitor);
                needs_redraw = true;
            }
            WindowEvent::CursorEntered { .. } => {
                self.hovering = true;
                self.tuck_at = None;
                self.window.set_cursor(CursorIcon::Pointer);
                if self.tucked {
                    self.tucked = false;
                    self.sync_geometry(fallback_monitor);
                }
                needs_redraw = true;
            }
            WindowEvent::CursorLeft { .. } => {
                self.hovering = false;
                self.hover_row = None;
                if self.auto_hide && !self.dragging && !self.menu_open {
                    self.tuck_at = Some(Instant::now() + DESKTOP_TUCK_DELAY);
                }
                needs_redraw = true;
            }
            WindowEvent::CursorMoved { position, .. } => {
                let px = position.x as f32;
                let py = position.y as f32;
                self.cursor = (px, py);
                if !self.hovering {
                    self.hovering = true;
                    self.tuck_at = None;
                    if self.tucked {
                        self.tucked = false;
                        self.sync_geometry(fallback_monitor);
                        needs_redraw = true;
                    }
                }
                if self.dragging && !self.menu_open {
                    let dx = px - self.press_local.0;
                    let dy = py - self.press_local.1;
                    if !self.drag_moved && (dx.abs() >= DRAG_SLOP_PX || dy.abs() >= DRAG_SLOP_PX) {
                        self.drag_moved = true;
                        self.tucked = false;
                        self.last_rect = None;
                        self.window.set_cursor(CursorIcon::Grabbing);
                    }
                    if self.drag_moved {
                        if let Ok(cur) = self.window.outer_position() {
                            let (mx, my, mw, mh) = self.monitor_bounds(fallback_monitor);
                            let nx = (cur.x + dx.round() as i32)
                                .clamp(mx, mx + mw - self.config.width as i32);
                            let ny = (cur.y + dy.round() as i32)
                                .clamp(my, my + mh - self.config.height as i32);
                            self.window.set_outer_position(PhysicalPosition::new(nx, ny));
                        } else {
                            let _ = self.window.drag_window();
                            self.dragging = false;
                            self.drag_moved = false;
                        }
                    }
                } else if self.menu_open {
                    let next = self
                        .menu_rows
                        .iter()
                        .position(|r| r.rect.contains(px, py));
                    if next != self.hover_row {
                        self.hover_row = next;
                        needs_redraw = true;
                    }
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                self.tuck_at = None;
                if self.menu_open {
                    if let Some(action) = self
                        .menu_rows
                        .iter()
                        .find(|r| r.rect.contains(self.cursor.0, self.cursor.1))
                        .map(|r| r.action)
                    {
                        self.menu_open = false;
                        self.hover_row = None;
                        self.last_rect = None;
                        self.sync_geometry(fallback_monitor);
                        cmds.push(menu_action_to_cmd(action));
                        if self.auto_hide {
                            self.tuck_at = Some(Instant::now() + DESKTOP_TUCK_DELAY);
                        }
                        needs_redraw = true;
                    } else {
                        self.menu_open = false;
                        self.hover_row = None;
                        self.last_rect = None;
                        self.sync_geometry(fallback_monitor);
                        needs_redraw = true;
                    }
                } else {
                    self.dragging = true;
                    self.drag_moved = false;
                    self.press_local = self.cursor;
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => {
                if self.dragging {
                    let was_drag = self.drag_moved;
                    self.dragging = false;
                    self.drag_moved = false;
                    self.window.set_cursor(CursorIcon::Pointer);
                    if was_drag {
                        let (mx, my, mw, mh) = self.monitor_bounds(fallback_monitor);
                        if let Ok(cur) = self.window.outer_position() {
                            let center_x = cur.x + (self.config.width as i32) / 2;
                            self.edge = if center_x < mx + mw / 2 {
                                OrbEdge::Left
                            } else {
                                OrbEdge::Right
                            };
                            let avail_h = (mh - self.config.height as i32).max(1);
                            self.y_pct = ((cur.y - my) as f32 / avail_h as f32).clamp(0.05, 0.95);
                            let pct = (self.y_pct * 100.0).round().clamp(5.0, 95.0) as u8;
                            cmds.push(OrbCommand::PersistPos(self.edge.as_u8(), pct));
                        }
                        self.last_rect = None;
                        self.sync_geometry(fallback_monitor);
                        if self.auto_hide && !self.hovering {
                            self.tuck_at = Some(Instant::now() + DESKTOP_TUCK_DELAY);
                        }
                        needs_redraw = true;
                    } else {
                        if self.tucked {
                            self.tucked = false;
                            self.sync_geometry(fallback_monitor);
                        }
                        cmds.push(OrbCommand::ToggleMainWindow);
                        needs_redraw = true;
                    }
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Right,
                ..
            } => {
                self.dragging = false;
                self.drag_moved = false;
                self.tucked = false;
                self.tuck_at = None;
                self.menu_open = !self.menu_open;
                self.hover_row = None;
                self.last_rect = None;
                self.sync_geometry(fallback_monitor);
                if self.menu_open {
                    self.window.focus_window();
                } else if self.auto_hide && !self.hovering {
                    self.tuck_at = Some(Instant::now() + DESKTOP_TUCK_DELAY);
                }
                needs_redraw = true;
            }
            WindowEvent::Focused(false) => {
                if self.menu_open {
                    self.menu_open = false;
                    self.hover_row = None;
                    self.last_rect = None;
                    self.sync_geometry(fallback_monitor);
                    if self.auto_hide && !self.hovering {
                        self.tuck_at = Some(Instant::now() + DESKTOP_TUCK_DELAY);
                    }
                    needs_redraw = true;
                }
            }
            WindowEvent::RedrawRequested => {
                needs_redraw = true;
            }
            _ => {}
        }
        (cmds, needs_redraw)
    }

    pub(crate) fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        text: &mut TextEngine,
        theme: Theme,
        status: OrbStatus,
        main_visible: bool,
    ) {
        if !self.visible || self.config.width == 0 || self.config.height == 0 {
            return;
        }
        if self.needs_configure {
            self.needs_configure = false;
            self.surface.configure(device, &self.config);
        }
        let scale = self.window.scale_factor() as f32;
        let w = self.config.width as f32;
        let h = self.config.height as f32;
        let full = Rect::new(0.0, 0.0, w, h);
        let clear = if self.transparent_surface {
            [0.0, 0.0, 0.0, 0.0]
        } else {
            theme.bg
        };

        let mut quads = Vec::new();
        let mut images = Vec::new();
        let mut texts = Vec::new();
        self.menu_rows.clear();

        let (glass_bg, ring_color, hover_bg, fg, muted) = orb_palette(theme);
        let dot_color = status_dot_color(status);
        let overlay_quad_start;
        let overlay_text_start;

        if self.menu_open {
            // 快捷悬浮菜单卡片（毛玻璃质感圆角面板 + 状态摘要 + 4 项高频操作）。
            let pad = 6.0 * scale;
            let card = Rect::new(pad, pad, (w - pad * 2.0).max(1.0), (h - pad * 2.0).max(1.0));
            let radius = 14.0 * scale;
            quads.push(Quad {
                rect: Rect::new(card.x - 1.0, card.y - 1.0, card.w + 2.0, card.h + 2.0),
                color: ring_color,
                radius: radius + 1.0,
                clip: full,
            });
            quads.push(Quad {
                rect: card,
                color: glass_bg,
                radius,
                clip: full,
            });
            overlay_quad_start = quads.len();
            overlay_text_start = texts.len();

            // 顶栏状态行
            let dot_r = 4.5 * scale;
            let hdr_y = card.y + 12.0 * scale;
            quads.push(Quad {
                rect: Rect::new(card.x + 14.0 * scale, hdr_y + 4.0 * scale, dot_r * 2.0, dot_r * 2.0),
                color: dot_color,
                radius: dot_r,
                clip: card,
            });
            let status_label = if status.remote_active {
                "RustFlows · 远程会话中".to_owned()
            } else if status.online_peers > 0 {
                format!("RustFlows · {} 台在线", status.online_peers)
            } else {
                "RustFlows · 后台就绪".to_owned()
            };
            let laid_hdr = text.layout(
                &status_label,
                Style::Small,
                scale,
                Some(card.w - 38.0 * scale),
                false,
            );
            texts.push(TextItem {
                laid: laid_hdr,
                x: card.x + 28.0 * scale,
                y: hdr_y,
                color: muted,
                clip: card,
            });

            // 分隔线
            let div_y = card.y + 36.0 * scale;
            quads.push(Quad {
                rect: Rect::new(card.x + 10.0 * scale, div_y, card.w - 20.0 * scale, 1.0),
                color: [ring_color[0], ring_color[1], ring_color[2], 0.22],
                radius: 0.0,
                clip: card,
            });

            let items = [
                (
                    if main_visible {
                        "隐藏主窗口到后台"
                    } else {
                        "打开主窗口"
                    },
                    MenuAction::ToggleMain,
                    false,
                ),
                ("设备中心", MenuAction::OpenDevices, false),
                ("远程桌面", MenuAction::OpenDesktop, false),
                ("完全退出 RustFlows", MenuAction::ExitApp, true),
            ];
            let row_h = 36.0 * scale;
            let row_gap = 4.0 * scale;
            let mut ry = div_y + 8.0 * scale;
            for (idx, (label, action, danger)) in items.into_iter().enumerate() {
                let row_rect = Rect::new(
                    card.x + 8.0 * scale,
                    ry,
                    card.w - 16.0 * scale,
                    row_h,
                );
                if self.hover_row == Some(idx) {
                    quads.push(Quad {
                        rect: row_rect,
                        color: if danger {
                            [0.86, 0.22, 0.26, 0.24]
                        } else {
                            hover_bg
                        },
                        radius: 8.0 * scale,
                        clip: card,
                    });
                }
                let laid = text.layout(
                    label,
                    Style::Body,
                    scale,
                    Some(row_rect.w - 20.0 * scale),
                    false,
                );
                let ty = row_rect.y + ((row_rect.h - laid.height) * 0.5).max(0.0);
                texts.push(TextItem {
                    laid,
                    x: row_rect.x + 12.0 * scale,
                    y: ty,
                    color: if danger {
                        [0.95, 0.36, 0.38, 1.0]
                    } else {
                        fg
                    },
                    clip: row_rect,
                });
                self.menu_rows.push(MenuRow {
                    rect: row_rect,
                    action,
                });
                ry += row_h + row_gap;
            }
        } else if self.auto_hide && self.tucked && !self.hovering && !self.dragging {
            // 贴边半隐藏胶囊（超轻薄玻璃指示条，不遮挡工作区内容）。
            let pill_w = w.max(6.0);
            let pill_h = (h - 4.0 * scale).max(20.0);
            let py = (h - pill_h) * 0.5;
            let px = match self.edge {
                OrbEdge::Left => -pill_w * 0.32,
                OrbEdge::Right => pill_w * 0.32,
            };
            let outer = Rect::new(px, py, pill_w, pill_h);
            quads.push(Quad {
                rect: outer,
                color: [glass_bg[0], glass_bg[1], glass_bg[2], 0.78],
                radius: pill_w * 0.5,
                clip: full,
            });
            let bar_w = (3.5 * scale).max(2.0);
            let bar_h = pill_h * 0.44;
            let bar_x = match self.edge {
                OrbEdge::Left => w * 0.42,
                OrbEdge::Right => w * 0.58 - bar_w,
            };
            quads.push(Quad {
                rect: Rect::new(bar_x, (h - bar_h) * 0.5, bar_w, bar_h),
                color: dot_color,
                radius: bar_w * 0.5,
                clip: full,
            });
            overlay_quad_start = quads.len();
            overlay_text_start = 0;
        } else {
            // 完整圆形毛玻璃悬浮球 + RustFlows 品牌图标 + 实时在线状态点。
            let pad = 3.0 * scale;
            let diam = (w.min(h) - pad * 2.0).max(12.0);
            let ox = (w - diam) * 0.5;
            let oy = (h - diam) * 0.5;
            let border = if self.hovering { 2.2 * scale } else { 1.4 * scale };
            quads.push(Quad {
                rect: Rect::new(ox - border, oy - border, diam + border * 2.0, diam + border * 2.0),
                color: if status.remote_active {
                    [0.24, 0.58, 1.0, 0.92]
                } else if self.hovering {
                    [ring_color[0], ring_color[1], ring_color[2], 0.96]
                } else {
                    ring_color
                },
                radius: (diam + border * 2.0) * 0.5,
                clip: full,
            });
            quads.push(Quad {
                rect: Rect::new(ox, oy, diam, diam),
                color: if self.hovering { hover_bg } else { glass_bg },
                radius: diam * 0.5,
                clip: full,
            });
            overlay_quad_start = quads.len();
            overlay_text_start = 0;

            if let Some(icon) = scene::brand_icon_surface() {
                let icon_sz = diam * 0.56;
                let ix = ox + (diam - icon_sz) * 0.5;
                let iy = oy + (diam - icon_sz) * 0.5;
                images.push(ImageQuad {
                    rect: Rect::new(ix, iy, icon_sz, icon_sz),
                    clip: full,
                    surface: icon,
                    opaque: false,
                    adjust: VideoAdjust::default(),
                    uv_scale: (1.0, 1.0),
                });
            }

            // 右下角实时状态点（带暗色描边隔离）
            let dot_d = (10.0 * scale).max(6.0);
            let halo = (2.0 * scale).max(1.5);
            let dx = ox + diam - dot_d - 1.0 * scale;
            let dy = oy + diam - dot_d - 1.0 * scale;
            quads.push(Quad {
                rect: Rect::new(dx - halo, dy - halo, dot_d + halo * 2.0, dot_d + halo * 2.0),
                color: glass_bg,
                radius: (dot_d + halo * 2.0) * 0.5,
                clip: full,
            });
            quads.push(Quad {
                rect: Rect::new(dx, dy, dot_d, dot_d),
                color: dot_color,
                radius: dot_d * 0.5,
                clip: full,
            });
        }

        let scene = Scene {
            clear,
            quads,
            texts,
            overlay_quad_start,
            overlay_text_start,
            images,
            video_areas: Vec::new(),
            hits: Vec::new(),
            focus_areas: Vec::new(),
            drag_areas: Vec::new(),
            terminal_size: None,
            scroll: 0.0,
            max_scroll: 0.0,
        };

        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f) => f,
            wgpu::CurrentSurfaceTexture::Suboptimal(f) => {
                self.needs_configure = true;
                f
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.needs_configure = true;
                return;
            }
            _ => return,
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let target = RenderTarget {
            view: &view,
            width: self.config.width,
            height: self.config.height,
        };
        if self.renderer.render(device, queue, target, &scene, text).is_ok() {
            queue.present(frame);
        }
    }
}

/// 移动与 XR 端应用内贴边悬浮球（Android / Meta Quest / iOS，覆盖在主界面与远程桌面视频最顶层）。
#[cfg(any(target_os = "android", target_os = "ios"))]
pub(crate) struct InAppOrb {
    enabled: bool,
    auto_hide: bool,
    edge: OrbEdge,
    y_pct: f32,
    tucked: bool,
    menu_open: bool,
    tuck_at: Option<Instant>,
    dragging: bool,
    drag_moved: bool,
    press_pos: (f32, f32),
    press_y_pct: f32,
    orb_rect: Rect,
    menu_rect: Rect,
    menu_rows: Vec<MenuRow>,
}

#[cfg(any(target_os = "android", target_os = "ios"))]
impl InAppOrb {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(cfg: UiRuntimeConfig) -> Self {
        Self {
            enabled: cfg.floating_orb,
            auto_hide: cfg.orb_auto_hide,
            edge: OrbEdge::from_u8(cfg.orb_edge),
            y_pct: f32::from(cfg.orb_y_pct.clamp(5, 95)) / 100.0,
            tucked: cfg.orb_auto_hide,
            menu_open: false,
            tuck_at: None,
            dragging: false,
            drag_moved: false,
            press_pos: (0.0, 0.0),
            press_y_pct: 0.62,
            orb_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
            menu_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
            menu_rows: Vec::new(),
        }
    }

    pub(crate) fn apply_config(&mut self, cfg: UiRuntimeConfig) {
        self.enabled = cfg.floating_orb;
        if !self.enabled {
            self.menu_open = false;
            self.dragging = false;
            self.tuck_at = None;
        }
        if self.auto_hide != cfg.orb_auto_hide {
            self.auto_hide = cfg.orb_auto_hide;
            if !self.auto_hide {
                self.tucked = false;
                self.tuck_at = None;
            } else if !self.menu_open && !self.dragging {
                self.tuck_at = Some(Instant::now() + MOBILE_TUCK_DELAY);
            }
        }
        if !self.dragging {
            self.edge = OrbEdge::from_u8(cfg.orb_edge);
            self.y_pct = f32::from(cfg.orb_y_pct.clamp(5, 95)) / 100.0;
        }
    }

    pub(crate) fn next_wake(&self) -> Option<Instant> {
        self.tuck_at
    }

    pub(crate) fn tick_timers(&mut self, now: Instant) -> bool {
        if !self.enabled {
            return false;
        }
        if let Some(deadline) = self.tuck_at
            && now >= deadline
        {
            self.tuck_at = None;
            if self.auto_hide && !self.menu_open && !self.dragging && !self.tucked {
                self.tucked = true;
                return true;
            }
        }
        false
    }

    pub(crate) fn on_pointer_down(&mut self, x: f32, y: f32) -> (Option<OrbCommand>, bool) {
        if !self.enabled {
            return (None, false);
        }
        if self.menu_open {
            if let Some(row) = self.menu_rows.iter().find(|r| r.rect.contains(x, y)) {
                self.menu_open = false;
                if self.auto_hide {
                    self.tuck_at = Some(Instant::now() + MOBILE_TUCK_DELAY);
                }
                return (Some(menu_action_to_cmd(row.action)), true);
            }
            if !self.menu_rect.contains(x, y) && !self.orb_rect.contains(x, y) {
                self.menu_open = false;
                if self.auto_hide {
                    self.tuck_at = Some(Instant::now() + MOBILE_TUCK_DELAY);
                }
                return (None, true);
            }
        }
        if self.orb_rect.contains(x, y) {
            self.dragging = true;
            self.drag_moved = false;
            self.press_pos = (x, y);
            self.press_y_pct = self.y_pct;
            self.tuck_at = None;
            return (None, true);
        }
        (None, false)
    }

    pub(crate) fn on_pointer_move(&mut self, x: f32, y: f32, win_w: f32, win_h: f32) -> bool {
        if !self.enabled || !self.dragging {
            return false;
        }
        let dx = x - self.press_pos.0;
        let dy = y - self.press_pos.1;
        if !self.drag_moved && (dx.abs() > 10.0 || dy.abs() > 10.0) {
            self.drag_moved = true;
            self.tucked = false;
            self.menu_open = false;
        }
        if self.drag_moved && win_h > 1.0 {
            self.y_pct = (self.press_y_pct + dy / win_h).clamp(0.08, 0.90);
            self.edge = if x < win_w * 0.5 {
                OrbEdge::Left
            } else {
                OrbEdge::Right
            };
        }
        true
    }

    pub(crate) fn on_pointer_up(&mut self) -> (Option<OrbCommand>, bool) {
        if !self.enabled || !self.dragging {
            return (None, false);
        }
        let was_drag = self.drag_moved;
        self.dragging = false;
        self.drag_moved = false;
        if was_drag {
            let pct = (self.y_pct * 100.0).round().clamp(5.0, 95.0) as u8;
            if self.auto_hide {
                self.tuck_at = Some(Instant::now() + MOBILE_TUCK_DELAY);
            }
            return (Some(OrbCommand::PersistPos(self.edge.as_u8(), pct)), true);
        }
        if self.tucked {
            self.tucked = false;
            if self.auto_hide {
                self.tuck_at = Some(Instant::now() + MOBILE_TUCK_DELAY);
            }
            return (None, true);
        }
        self.menu_open = !self.menu_open;
        if !self.menu_open && self.auto_hide {
            self.tuck_at = Some(Instant::now() + MOBILE_TUCK_DELAY);
        }
        (None, true)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_into_scene(
        &mut self,
        scene: &mut Scene,
        text: &mut TextEngine,
        theme: Theme,
        status: OrbStatus,
        win_w: f32,
        win_h: f32,
        scale: f32,
    ) {
        self.menu_rows.clear();
        self.menu_rect = Rect::new(0.0, 0.0, 0.0, 0.0);
        if !self.enabled || status.privacy_active || win_w < 120.0 || win_h < 120.0 {
            self.orb_rect = Rect::new(0.0, 0.0, 0.0, 0.0);
            return;
        }
        let full = Rect::new(0.0, 0.0, win_w, win_h);
        let (glass_bg, ring_color, _hover_bg, fg, muted) = orb_palette(theme);
        let dot_color = status_dot_color(status);

        if self.auto_hide && self.tucked && !self.menu_open && !self.dragging {
            let pw = 16.0 * scale;
            let ph = 64.0 * scale;
            let px = match self.edge {
                OrbEdge::Left => 0.0,
                OrbEdge::Right => (win_w - pw).max(0.0),
            };
            let py = ((win_h - ph) * self.y_pct.clamp(0.08, 0.90)).clamp(12.0 * scale, (win_h - ph - 12.0 * scale).max(0.0));
            self.orb_rect = Rect::new(px, py, pw, ph);
            let pill_x = match self.edge {
                OrbEdge::Left => -pw * 0.35,
                OrbEdge::Right => px + pw * 0.35,
            };
            scene.quads.push(Quad {
                rect: Rect::new(pill_x, py, pw, ph),
                color: [glass_bg[0], glass_bg[1], glass_bg[2], 0.72],
                radius: pw * 0.5,
                clip: full,
            });
            let bar_w = (3.5 * scale).max(2.0);
            let bar_h = ph * 0.46;
            let bar_x = match self.edge {
                OrbEdge::Left => 4.0 * scale,
                OrbEdge::Right => win_w - 4.0 * scale - bar_w,
            };
            scene.quads.push(Quad {
                rect: Rect::new(bar_x, py + (ph - bar_h) * 0.5, bar_w, bar_h),
                color: dot_color,
                radius: bar_w * 0.5,
                clip: full,
            });
            return;
        }

        let diam = 48.0 * scale;
        let inset = 12.0 * scale;
        let ox = match self.edge {
            OrbEdge::Left => inset,
            OrbEdge::Right => (win_w - diam - inset).max(inset),
        };
        let oy = ((win_h - diam) * self.y_pct.clamp(0.08, 0.90))
            .clamp(inset, (win_h - diam - inset).max(inset));
        self.orb_rect = Rect::new(ox, oy, diam, diam);

        let border = 2.0 * scale;
        scene.quads.push(Quad {
            rect: Rect::new(ox - border, oy - border, diam + border * 2.0, diam + border * 2.0),
            color: ring_color,
            radius: (diam + border * 2.0) * 0.5,
            clip: full,
        });
        scene.quads.push(Quad {
            rect: self.orb_rect,
            color: glass_bg,
            radius: diam * 0.5,
            clip: full,
        });
        let monogram = text.layout("RF", Style::Brand, scale * 0.85, Some(diam), false);
        let tx = ox + ((diam - monogram.width) * 0.5).max(0.0);
        let ty = oy + ((diam - monogram.height) * 0.5).max(0.0);
        scene.texts.push(TextItem {
            laid: monogram,
            x: tx,
            y: ty,
            color: fg,
            clip: self.orb_rect,
        });
        let dot_d = 9.0 * scale;
        scene.quads.push(Quad {
            rect: Rect::new(ox + diam - dot_d, oy + diam - dot_d, dot_d, dot_d),
            color: dot_color,
            radius: dot_d * 0.5,
            clip: full,
        });

        if self.menu_open {
            let mw = 192.0 * scale;
            let row_h = 38.0 * scale;
            let mut items: Vec<(&'static str, MenuAction)> = vec![
                ("设备中心", MenuAction::OpenDevices),
                ("远程桌面", MenuAction::OpenDesktop),
                ("终端", MenuAction::OpenTerminal),
                ("设置", MenuAction::OpenSettings),
            ];
            if cfg!(target_os = "android") {
                items.push(("退到后台保持在线", MenuAction::MoveBackground));
            }
            let mh = 38.0 * scale + items.len() as f32 * (row_h + 4.0 * scale) + 12.0 * scale;
            let mx = match self.edge {
                OrbEdge::Left => (ox + diam + 10.0 * scale).min((win_w - mw - inset).max(inset)),
                OrbEdge::Right => (ox - mw - 10.0 * scale).max(inset),
            };
            let my = oy.clamp(inset, (win_h - mh - inset).max(inset));
            let card = Rect::new(mx, my, mw, mh);
            self.menu_rect = card;
            let radius = 14.0 * scale;
            scene.quads.push(Quad {
                rect: Rect::new(card.x - 1.5, card.y - 1.5, card.w + 3.0, card.h + 3.0),
                color: ring_color,
                radius: radius + 1.5,
                clip: full,
            });
            scene.quads.push(Quad {
                rect: card,
                color: glass_bg,
                radius,
                clip: full,
            });
            let hdr = text.layout("RustFlows 快捷球", Style::Small, scale, Some(mw - 24.0 * scale), false);
            scene.texts.push(TextItem {
                laid: hdr,
                x: card.x + 12.0 * scale,
                y: card.y + 10.0 * scale,
                color: muted,
                clip: card,
            });
            let mut ry = card.y + 34.0 * scale;
            for (label, action) in items {
                let r = Rect::new(card.x + 8.0 * scale, ry, card.w - 16.0 * scale, row_h);
                scene.quads.push(Quad {
                    rect: r,
                    color: [ring_color[0], ring_color[1], ring_color[2], 0.14],
                    radius: 8.0 * scale,
                    clip: card,
                });
                let laid = text.layout(label, Style::Body, scale, Some(r.w - 16.0 * scale), false);
                let ty = r.y + ((r.h - laid.height) * 0.5).max(0.0);
                scene.texts.push(TextItem {
                    laid,
                    x: r.x + 12.0 * scale,
                    y: ty,
                    color: fg,
                    clip: r,
                });
                self.menu_rows.push(MenuRow { rect: r, action });
                ry += row_h + 4.0 * scale;
            }
        }
    }
}

const fn menu_action_to_cmd(action: MenuAction) -> OrbCommand {
    match action {
        MenuAction::ToggleMain => OrbCommand::ToggleMainWindow,
        MenuAction::OpenDevices => OrbCommand::OpenPage(PageId("kvm")),
        MenuAction::OpenDesktop => OrbCommand::OpenPage(PageId("desktop")),
        MenuAction::OpenTerminal => OrbCommand::OpenPage(PageId("terminal")),
        MenuAction::OpenSettings => OrbCommand::OpenPage(PageId("settings")),
        MenuAction::MoveBackground => OrbCommand::MoveToBackground,
        MenuAction::ExitApp => OrbCommand::RequestExit,
    }
}
