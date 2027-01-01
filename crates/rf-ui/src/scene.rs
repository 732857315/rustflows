//! 场景构建：把页面列表和当前页面的声明式内容布局成矩形、文字和可点击区域。
//! 所有坐标为物理像素。
//!
//! 本模块只认识通用积木（文字、按钮、摘要、卡片、空状态），不包含任何业务页面；
//! 页面内容全部来自插件宿主。同一套布局适配所有平台：逻辑宽度不小于
//! [`WIDE_BREAKPOINT`] 时用左侧导航，否则（手机竖屏等）用底部标签栏。

use rf_ui_core::{
    Action, ActionId, ArrangeView, Badge, Block, DRAG_WINDOW, DeviceKind, FieldId, GridLayout,
    Item, ListRow, MetricCard, PageIcon, PageId, PageSpec, RemoteOverlay, TOGGLE_FLOAT_PIN,
    TOGGLE_FLOAT_WINDOW, TOGGLE_FULLSCREEN, TabItem, TerminalView, Tile, Tone, ToolbarAction,
    ToolbarTone, VideoAdjust, VideoGridStyle, VideoGridTile, VideoSurface, VideoView, View,
};

use crate::text::{Laid, Style, TextEngine};
use crate::theme::{Rgba, Theme, ThemeMode};

/// 宽屏布局的最小逻辑宽度。
pub(crate) const WIDE_BREAKPOINT: f32 = 720.0;

/// 矩形。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rect {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) w: f32,
    pub(crate) h: f32,
}

impl Rect {
    pub(crate) const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub(crate) fn right(&self) -> f32 {
        self.x + self.w
    }

    pub(crate) fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub(crate) fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }

    fn intersect(&self, o: &Rect) -> Rect {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        let r = self.right().min(o.right());
        let b = self.bottom().min(o.bottom());
        Rect::new(x, y, (r - x).max(0.0), (b - y).max(0.0))
    }
}

/// 圆角矩形。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Quad {
    pub(crate) rect: Rect,
    pub(crate) color: Rgba,
    pub(crate) radius: f32,
    pub(crate) clip: Rect,
}

/// 一段文字。
#[derive(Debug)]
pub(crate) struct TextItem {
    pub(crate) laid: Laid,
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) color: Rgba,
    pub(crate) clip: Rect,
}

/// 可点击区域。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Hit {
    pub(crate) rect: Rect,
    pub(crate) action: Action,
}

/// 可获得键盘焦点的目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Focus {
    /// 输入框。
    Field(PageId, FieldId),
    /// 终端。
    Terminal(PageId),
    /// 视频画面（远程桌面）：键盘输入送给画面。
    Video(PageId),
}

/// 页面默认焦点：优先终端，其次第一个输入框。
pub(crate) fn default_focus(page: PageId, view: &View) -> Option<Focus> {
    for b in &view.blocks {
        if matches!(b, Block::Terminal(_)) {
            return Some(Focus::Terminal(page));
        }
    }
    None
}

/// 可拖动的区域：页面、分组，以及每个逻辑点对应的物理像素数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DragArea {
    pub(crate) rect: Rect,
    pub(crate) page: PageId,
    pub(crate) group: u32,
    pub(crate) scale: f32,
}

/// 点击区域的目标。
#[derive(Debug, Clone, Copy)]
enum Target {
    Action(Action),
    Focus(Focus),
    Drag(PageId, u32, f32),
}

/// 要绘制的视频或透明图标画面。
#[derive(Debug, Clone)]
pub(crate) struct ImageQuad {
    pub(crate) rect: Rect,
    pub(crate) clip: Rect,
    pub(crate) surface: VideoSurface,
    /// `true` 表示远端视频帧（GPU 强制不透明 alpha=1.0）；`false` 保留源 PNG 透明通道。
    pub(crate) opaque: bool,
    /// GPU 实时视觉调校、旋转、缩放与环幕属性。
    pub(crate) adjust: VideoAdjust,
    /// 铺满模式下的 UV 比例裁切（默认 `(1.0, 1.0)`）。
    pub(crate) uv_scale: (f32, f32),
}

/// 视频画面在屏幕上的区域（已裁剪到可见部分），用于把指针位置换算成画面坐标。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct VideoArea {
    /// 画面完整矩形（可能部分不可见）。
    pub(crate) rect: Rect,
    /// 可见部分。
    pub(crate) visible: Rect,
    pub(crate) page: PageId,
    /// 画面已出帧且处于可交互控制态时隐藏本机系统光标，仅显示远端画面内的光标，彻底消除双光标。
    pub(crate) hide_local_cursor: bool,
    /// 是否启用移动端虚拟触控板模式（单指相对移动光标、轻点左键、双击按住拖动）。
    pub(crate) trackpad_mode: bool,
    /// 与 GPU 着色器一致的几何变换属性（用于反向精确映射触控/射线/鼠标点击坐标）。
    pub(crate) adjust: VideoAdjust,
    /// 铺满模式下的 UV 比例裁切。
    pub(crate) uv_scale: (f32, f32),
}

impl VideoArea {
    /// 屏幕坐标换算成远端画面中的归一化坐标（与 `image.wgsl` 的环幕/铺满/缩放/平移/旋转完全同步）。
    pub(crate) fn normalize(&self, x: f32, y: f32) -> (f64, f64) {
        let mut u = ((x - self.rect.x) / self.rect.w.max(1.0)).clamp(0.0, 1.0);
        let mut v = ((y - self.rect.y) / self.rect.h.max(1.0)).clamp(0.0, 1.0);

        let curv = self.adjust.curvature.clamp(0.0, 1.0);
        if curv > 0.001 {
            let cx = u - 0.5;
            let cy = v - 0.5;
            let r2 = cx * cx + cy * cy;
            let factor = 1.0 + curv * 0.12 * r2;
            u = (0.5 + cx * factor).clamp(0.0, 1.0);
            v = (0.5 + cy * factor).clamp(0.0, 1.0);
        }

        u = (u - 0.5) * self.uv_scale.0.clamp(0.1, 1.0) + 0.5;
        v = (v - 0.5) * self.uv_scale.1.clamp(0.1, 1.0) + 0.5;

        let zoom = self.adjust.zoom.clamp(1.0, 4.0);
        let max_pan = (0.5 - 0.5 / zoom).max(0.0);
        let pan_x = self.adjust.pan_x.clamp(-max_pan, max_pan);
        let pan_y = self.adjust.pan_y.clamp(-max_pan, max_pan);
        u = (u - 0.5) / zoom + 0.5 + pan_x;
        v = (v - 0.5) / zoom + 0.5 + pan_y;

        let (ru, rv) = match (self.adjust.rotation_deg / 90) % 4 {
            1 => (v, 1.0 - u),
            2 => (1.0 - u, 1.0 - v),
            3 => (1.0 - v, u),
            _ => (u, v),
        };
        (
            f64::from(ru.clamp(0.0, 1.0)),
            f64::from(rv.clamp(0.0, 1.0)),
        )
    }
}

struct RawVideoArea {
    rect: Rect,
    page: PageId,
    clip: Rect,
    hide_local_cursor: bool,
    trackpad_mode: bool,
    adjust: VideoAdjust,
    uv_scale: (f32, f32),
}

/// 一帧的绘制内容。
#[derive(Debug)]
pub(crate) struct Scene {
    pub(crate) clear: Rgba,
    pub(crate) quads: Vec<Quad>,
    pub(crate) texts: Vec<TextItem>,
    /// 浮层（Toast 等）在 `quads` / `texts` 中的起始下标，绘制在主页面文字之上，避免叠字。
    pub(crate) overlay_quad_start: usize,
    pub(crate) overlay_text_start: usize,
    pub(crate) images: Vec<ImageQuad>,
    pub(crate) video_areas: Vec<VideoArea>,
    pub(crate) hits: Vec<Hit>,
    /// 点击后获得焦点的区域。
    pub(crate) focus_areas: Vec<(Rect, Focus)>,
    /// 可拖动的区域。
    pub(crate) drag_areas: Vec<DragArea>,
    /// 页面中终端在当前布局下可显示的行列数。
    pub(crate) terminal_size: Option<(PageId, u16, u16)>,
    /// 生效的滚动位置（已限制在合法范围内）。
    pub(crate) scroll: f32,
    pub(crate) max_scroll: f32,
}

/// 构建一帧所需的输入。
#[derive(Debug)]
pub(crate) struct Frame<'a> {
    pub(crate) product: &'a str,
    pub(crate) version: &'a str,
    pub(crate) pages: &'a [PageSpec],
    pub(crate) current: Option<&'a PageSpec>,
    pub(crate) view: &'a View,
    pub(crate) theme: Theme,
    pub(crate) theme_mode: ThemeMode,
    pub(crate) toast: Option<&'a str>,
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) scale: f32,
    pub(crate) scroll: f32,
    pub(crate) hover: Option<Action>,
    pub(crate) pressed: Option<Action>,
    pub(crate) focus: Option<Focus>,
    /// 当前焦点输入框的光标字符位置（None 表示置于末尾）。
    pub(crate) field_caret: Option<usize>,
    /// 当前焦点输入框是否处于全选高亮状态。
    pub(crate) field_select_all: bool,
    pub(crate) fullscreen: bool,
    /// 无边框按远端屏幕比例贴合的浮窗模式（隐藏侧栏、程序边框与标题栏，100% 展示远端画面）。
    pub(crate) float_window: bool,
    /// 浮窗模式当前是否处于置顶态（用于在悬浮胶囊中高亮「置顶」按钮）。
    pub(crate) float_always_on_top: bool,
    /// 虚拟触控板模式下的远端光标归一化位置（仅在远端无系统光标且启用触控板模式时绘制虚拟光标点）。
    pub(crate) trackpad_cursor: Option<(f32, f32)>,
    /// 纯净全屏或无边框浮窗下，鼠标移到顶部居中边缘时是否展开悬浮控制胶囊。
    pub(crate) fullscreen_drawer: bool,
}

/// 判断当前页面是否适合进入纯净无边框视频舞台（单视频画面且未展开文件/设置/通知等阻塞面板）。
pub(crate) fn view_supports_pure_stage(view: &View) -> bool {
    let has_single_video = view.blocks.iter().any(|b| matches!(b, Block::Video(_)));
    if !has_single_video {
        return false;
    }
    let extra_toolbars = view
        .blocks
        .iter()
        .filter(|b| matches!(b, Block::Toolbar { .. }))
        .count()
        > 1;
    let has_blocking_panel = extra_toolbars
        || view.blocks.iter().any(|b| {
            matches!(
                b,
                Block::Card { .. }
                    | Block::ListRows(_)
                    | Block::Field { .. }
                    | Block::Notice { .. }
                    | Block::VideoGrid { .. }
            )
        });
    !has_blocking_panel
}

/// 缓存解码后的透明双样条品牌图标纹理（BGRA），用于在侧栏与快捷悬浮球绘制高清晰真图标。
pub(crate) fn brand_icon_surface() -> Option<VideoSurface> {
    static ICON: std::sync::OnceLock<Option<VideoSurface>> = std::sync::OnceLock::new();
    ICON.get_or_init(|| {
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
        // GPU 贴图格式为 Bgra8Unorm，交换 R/B 通道。
        for px in buf.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let surface = VideoSurface::new();
        {
            let mut lock = surface.lock();
            lock.width = info.width;
            lock.height = info.height;
            lock.pixels = buf;
            lock.seq = 1;
            lock.dirty = None;
        }
        Some(surface)
    })
    .clone()
}

struct Builder<'a> {
    quads: Vec<Quad>,
    texts: Vec<TextItem>,
    images: Vec<ImageQuad>,
    videos: Vec<RawVideoArea>,
    /// 原始点击区域、目标及其裁剪矩形；滚动平移之后再裁剪。
    hits: Vec<(Rect, Target, Rect)>,
    terminal_size: Option<(PageId, u16, u16)>,
    /// 内容区底部（未滚动坐标），终端据此决定行数。
    content_bottom: f32,
    text: &'a mut TextEngine,
    s: f32,
    clip: Rect,
}

impl Builder<'_> {
    fn rect(&mut self, rect: Rect, color: Rgba, radius: f32) -> usize {
        self.quads.push(Quad {
            rect,
            color,
            radius,
            clip: self.clip,
        });
        self.quads.len() - 1
    }

    fn layout(&mut self, text: &str, style: Style, max_w: Option<f32>, center: bool) -> Laid {
        self.text.layout(text, style, self.s, max_w, center)
    }

    fn place(&mut self, laid: Laid, x: f32, y: f32, color: Rgba) {
        self.texts.push(TextItem {
            laid,
            x,
            y,
            color,
            clip: self.clip,
        });
    }

    /// 放置文字，返回高度。
    fn label(
        &mut self,
        text: &str,
        style: Style,
        x: f32,
        y: f32,
        max_w: Option<f32>,
        color: Rgba,
    ) -> f32 {
        let laid = self.layout(text, style, max_w, false);
        let h = laid.height;
        self.place(laid, x, y, color);
        h
    }

    fn hit(&mut self, rect: Rect, action: Action) {
        self.hits.push((rect, Target::Action(action), self.clip));
    }

    fn drag_area(&mut self, rect: Rect, page: PageId, group: u32, scale: f32) {
        self.hits
            .push((rect, Target::Drag(page, group, scale), self.clip));
    }

    fn focus_area(&mut self, rect: Rect, focus: Focus) {
        self.hits.push((rect, Target::Focus(focus), self.clip));
    }

    /// 小标记，返回宽度。
    fn badge(&mut self, text: &str, x: f32, y: f32, fg: Rgba, bg: Rgba) -> (f32, f32) {
        let s = self.s;
        let laid = self.layout(text, Style::Small, None, false);
        let (w, h) = (laid.width + 16.0 * s, laid.height + 4.0 * s);
        self.rect(Rect::new(x, y, w, h), bg, h / 2.0);
        self.place(laid, x + 8.0 * s, y + 2.0 * s, fg);
        (w, h)
    }

    fn line(&mut self, x: f32, y: f32, w: f32, color: Rgba) {
        let t = self.s.max(1.0).round();
        self.rect(Rect::new(x, y, w, t), color, 0.0);
    }
}

/// 卡片：先放背景，内容排好后再补上高度。
struct Card {
    shadow: usize,
    border: usize,
    fill: usize,
    x: f32,
    y: f32,
    w: f32,
}

impl Card {
    fn begin(b: &mut Builder<'_>, theme: &Theme, x: f32, y: f32, w: f32) -> Card {
        let r = 12.0 * b.s;
        let t = b.s.max(1.0).round();
        let shadow = b.rect(Rect::new(x, y + 1.5 * b.s, w, 0.0), theme.shadow, r);
        let border = b.rect(Rect::new(x, y, w, 0.0), theme.border, r);
        let fill = b.rect(
            Rect::new(x + t, y + t, w - 2.0 * t, 0.0),
            theme.surface,
            (r - t).max(0.0),
        );
        Card {
            shadow,
            border,
            fill,
            x,
            y,
            w,
        }
    }

    fn end(self, b: &mut Builder<'_>, bottom: f32) -> f32 {
        let t = b.s.max(1.0).round();
        let h = bottom - self.y;
        b.quads[self.shadow].rect.h = h;
        b.quads[self.border].rect.h = h;
        b.quads[self.fill].rect.h = h - 2.0 * t;
        let _ = (self.x, self.w);
        h
    }
}

/// 构建一帧。
pub(crate) fn build(f: &Frame<'_>, text: &mut TextEngine) -> Scene {
    let s = f.scale;
    let th = f.theme;
    let (w, h) = (f.width, f.height);
    let wide = w / s >= WIDE_BREAKPOINT;
    let px = s.max(1.0).round();
    // 观看远程桌面时自动进入沉浸式工作区：窗口模式下侧栏收窄为 58px 精简图标栏，全屏或无边框浮窗时彻底隐藏侧栏。
    let immersive = f
        .view
        .blocks
        .iter()
        .any(|b| matches!(b, Block::Video(_) | Block::VideoGrid { .. }));
    let stage_mode = f.fullscreen || f.float_window;
    // 纯净专业舞台（全屏或按远端画面比例贴合的无边框浮窗）：隐藏侧栏、隐藏常驻顶栏与边框，
    // 视频 100% 满屏铺满，仅鼠标触及顶部边缘时浮现半透明控制胶囊。
    let pure_fullscreen = stage_mode && view_supports_pure_stage(f.view);
    let compact_nav = wide && immersive && !stage_mode;
    let nav_w = if !wide || (immersive && stage_mode) {
        0.0
    } else if compact_nav {
        (58.0 * s).round()
    } else {
        (212.0 * s).round()
    };
    let mobile_safe_top = if cfg!(any(target_os = "ios", target_os = "android")) && !wide {
        (28.0 * s).round()
    } else {
        0.0
    };
    let mobile_safe_bottom = if cfg!(any(target_os = "ios", target_os = "android")) && !wide {
        (14.0 * s).round()
    } else {
        0.0
    };
    let top_h = if wide || immersive {
        mobile_safe_top
    } else {
        (52.0 * s).round() + mobile_safe_top
    };
    let tab_h = if wide || (immersive && stage_mode) {
        0.0
    } else {
        (62.0 * s).round() + mobile_safe_bottom
    };
    let full = Rect::new(0.0, 0.0, w, h);
    let content = Rect::new(
        nav_w,
        top_h,
        (w - nav_w).max(0.0),
        (h - top_h - tab_h).max(0.0),
    );

    let mut b = Builder {
        quads: Vec::new(),
        texts: Vec::new(),
        images: Vec::new(),
        videos: Vec::new(),
        hits: Vec::new(),
        text,
        s,
        clip: content,
        terminal_size: None,
        content_bottom: 0.0,
    };

    // 纯净全屏下零留白满屏显示；普通沉浸式远程桌面仅保留极窄边距，最大化画面面积。
    let pad_x = if pure_fullscreen {
        0.0
    } else if immersive {
        (8.0 * s).round()
    } else if wide {
        28.0 * s
    } else {
        16.0 * s
    };
    let pad_y = if pure_fullscreen {
        0.0
    } else if immersive {
        (6.0 * s).round()
    } else if wide {
        22.0 * s
    } else {
        16.0 * s
    };
    let col_w = if immersive {
        (content.w - 2.0 * pad_x).max(0.0)
    } else {
        (content.w - 2.0 * pad_x).min(1160.0 * s).max(0.0)
    };
    let col_x = content.x + ((content.w - col_w) / 2.0).max(pad_x.min(content.w / 2.0));
    let start = (b.quads.len(), b.texts.len(), b.hits.len());
    let y0 = content.y + pad_y;
    b.content_bottom = content.bottom() - pad_y;
    let mode = if pure_fullscreen {
        ViewMode::PureFullscreen
    } else if immersive {
        ViewMode::Immersive
    } else {
        ViewMode::Standard
    };
    let end_y = render_view(&mut b, f, col_x, y0, col_w, wide, mode);
    let total = end_y + pad_y - content.y;
    let max_scroll = (total - content.h).max(0.0);
    let scroll = f.scroll.clamp(0.0, max_scroll);
    for q in &mut b.quads[start.0..] {
        q.rect.y -= scroll;
    }
    for t in &mut b.texts[start.1..] {
        t.y -= scroll;
    }
    for (rect, _, _) in &mut b.hits[start.2..] {
        rect.y -= scroll;
    }
    for img in &mut b.images {
        img.rect.y -= scroll;
    }
    for v in &mut b.videos {
        v.rect.y -= scroll;
    }

    // 滚动条指示器（仅在可滚动时绘制）。
    if max_scroll > 1.0 && total > 1.0 && content.h > 40.0 * s {
        let track_pad = 6.0 * s;
        let track_h = (content.h - 2.0 * track_pad).max(16.0 * s);
        let thumb_h = ((content.h / total) * track_h).clamp(28.0 * s, track_h);
        let ratio = scroll / max_scroll;
        let thumb_y = content.y + track_pad + ratio * (track_h - thumb_h);
        let thumb_w = 5.0 * s;
        b.rect(
            Rect::new(content.right() - thumb_w - 4.0 * s, thumb_y, thumb_w, thumb_h),
            th.scrollbar,
            thumb_w / 2.0,
        );
    }

    // 外框：侧栏或顶栏与标签栏，画在内容之后，不受滚动影响。
    b.clip = full;
    if wide {
        if compact_nav {
            compact_sidebar(&mut b, f, nav_w, h, px);
        } else if nav_w > 0.0 {
            sidebar(&mut b, f, nav_w, h, px);
        }
    } else if !immersive {
        b.rect(Rect::new(0.0, 0.0, w, top_h), th.surface, 0.0);
        b.line(0.0, top_h - px, w, th.border);
        let bar_y = mobile_safe_top;
        let bar_h = (top_h - mobile_safe_top).max(1.0);
        if let Some(page) = f.current {
            let laid = b.layout(&page.title, Style::Title, None, false);
            let (lw, lh) = (laid.width, laid.height);
            b.place(laid, (w - lw) / 2.0, bar_y + (bar_h - lh) / 2.0, th.text);
        }
        // 手机/窄屏顶栏右侧：同样提供「跟随系统 / 深色 / 浅色」三态配色切换胶囊。
        let theme_label = f.theme_mode.label();
        let tl = b.layout(theme_label, Style::Small, None, false);
        let (tlw, tlh) = (tl.width, tl.height);
        let ico_sz = 12.0 * s;
        let pill_h = 28.0 * s;
        let pill_w = ico_sz + 5.0 * s + tlw + 16.0 * s;
        let theme_btn = Rect::new(
            (w - 12.0 * s - pill_w).max(8.0 * s),
            bar_y + (bar_h - pill_h) / 2.0,
            pill_w,
            pill_h,
        );
        let theme_bg = if f.hover == Some(Action::ToggleTheme) {
            th.hover
        } else {
            th.neutral_soft
        };
        outline(&mut b, theme_btn, 8.0 * s, px, th.border, theme_bg);
        let ix = theme_btn.x + 8.0 * s;
        theme_icon(
            &mut b,
            f.theme_mode,
            ix,
            theme_btn.y + (theme_btn.h - ico_sz) / 2.0,
            ico_sz,
            match f.theme_mode {
                ThemeMode::System => th.accent,
                ThemeMode::Dark => th.warning,
                ThemeMode::Light => th.accent,
            },
            theme_bg,
        );
        b.place(
            tl,
            ix + ico_sz + 5.0 * s,
            theme_btn.y + (theme_btn.h - tlh) / 2.0,
            th.text,
        );
        b.hit(theme_btn, Action::ToggleTheme);
        tab_bar(
            &mut b,
            f,
            Rect::new(0.0, h - tab_h, w, tab_h - mobile_safe_bottom),
            px,
        );
        if mobile_safe_bottom > 0.0 {
            b.rect(
                Rect::new(0.0, h - mobile_safe_bottom, w, mobile_safe_bottom),
                th.surface,
                0.0,
            );
        }
    } else if tab_h > 0.0 {
        tab_bar(
            &mut b,
            f,
            Rect::new(0.0, h - tab_h, w, tab_h - mobile_safe_bottom),
            px,
        );
        if mobile_safe_bottom > 0.0 {
            b.rect(
                Rect::new(0.0, h - mobile_safe_bottom, w, mobile_safe_bottom),
                th.surface,
                0.0,
            );
        }
    }

    // 浮层批次（全屏/浮窗悬浮控制胶囊、虚拟触控板光标与 Toast），绘制在视频画面和页面文字之上。
    let overlay_quad_start = b.quads.len();
    let overlay_text_start = b.texts.len();
    // 移动端触控板控制无光标设备（如手机/头显控另一台安卓）时，在画面上绘制零延迟虚拟光标点。
    if let Some((nx, ny)) = f.trackpad_cursor
        && let Some(rect) = b
            .videos
            .iter()
            .find(|v| v.trackpad_mode && !v.hide_local_cursor)
            .map(|v| v.rect)
    {
        let cx = rect.x + nx.clamp(0.0, 1.0) * rect.w;
        let cy = rect.y + ny.clamp(0.0, 1.0) * rect.h;
        draw_soft_cursor(&mut b, cx, cy, s);
    }
    // 无边框浮窗四边极细 1px 轮廓线，防止深色手机/桌面画面融入深色 IDE 背景，零多余边框留白。
    if f.float_window && pure_fullscreen {
        let rim = [1.0, 1.0, 1.0, 0.16];
        b.rect(Rect::new(0.0, 0.0, w, px), rim, 0.0);
        b.rect(Rect::new(0.0, (h - px).max(0.0), w, px), rim, 0.0);
        b.rect(Rect::new(0.0, 0.0, px, h), rim, 0.0);
        b.rect(Rect::new((w - px).max(0.0), 0.0, px, h), rim, 0.0);
    }
    if pure_fullscreen
        && f.fullscreen_drawer
        && let Some(page) = f.current
        && let Some((badges, actions)) = f.view.blocks.iter().find_map(|blk| match blk {
            Block::Toolbar { badges, actions } => Some((badges.as_slice(), actions.as_slice())),
            _ => None,
        })
    {
        floating_fullscreen_bar(&mut b, f, page.id, badges, actions, w, px);
    } else if pure_fullscreen && cfg!(any(target_os = "android", target_os = "ios")) {
        // 触控/头显无鼠标顶部悬停事件：在全屏顶部居中保留极小半透明拉环，轻点即可呼出退出全屏/工具栏。
        let pill_w = 104.0 * s;
        let pill_h = 22.0 * s;
        let bx = ((w - pill_w) / 2.0).round();
        let by = (6.0 * s).round();
        let r = Rect::new(bx, by, pill_w, pill_h);
        outline(
            &mut b,
            r,
            pill_h / 2.0,
            px,
            [1.0, 1.0, 1.0, 0.22],
            [0.06, 0.08, 0.13, 0.62],
        );
        let laid = b.layout("▾ 全屏菜单", Style::Small, None, false);
        let (lw, lh) = (laid.width, laid.height);
        b.place(
            laid,
            r.x + (r.w - lw) / 2.0,
            r.y + (r.h - lh) / 2.0,
            [0.92, 0.95, 1.0, 0.88],
        );
    }
    if let Some(msg) = f.toast {
        let laid = b.layout(msg, Style::Strong, Some((w - 80.0 * s).max(120.0 * s)), false);
        let (tw, tht) = (laid.width, laid.height);
        let pad_hx = 16.0 * s;
        let pad_hy = 10.0 * s;
        let box_w = tw + 2.0 * pad_hx;
        let box_h = tht + 2.0 * pad_hy;
        let bx = (w - box_w - 24.0 * s).max(12.0 * s);
        let by = (h - tab_h - box_h - 22.0 * s).max(12.0 * s);
        let r = Rect::new(bx, by, box_w, box_h);
        b.rect(Rect::new(r.x, r.y + 3.0 * s, r.w, r.h), th.shadow, 12.0 * s);
        outline(&mut b, r, 12.0 * s, px, th.accent, th.elevated);
        b.place(laid, bx + pad_hx, by + pad_hy, th.text);
    }

    let mut hits = Vec::new();
    let mut focus_areas = Vec::new();
    let mut drag_areas = Vec::new();
    for (rect, target, clip) in b.hits {
        let visible = rect.intersect(&clip);
        if visible.w <= 0.0 || visible.h <= 0.0 {
            continue;
        }
        match target {
            Target::Action(action) => hits.push(Hit {
                rect: visible,
                action,
            }),
            Target::Focus(focus) => focus_areas.push((visible, focus)),
            Target::Drag(page, group, scale) => drag_areas.push(DragArea {
                rect: visible,
                page,
                group,
                scale,
            }),
        }
    }
    let video_areas = b
        .videos
        .iter()
        .filter_map(|v| {
            let visible = v.rect.intersect(&v.clip);
            (visible.w > 0.0 && visible.h > 0.0).then_some(VideoArea {
                rect: v.rect,
                visible,
                page: v.page,
                hide_local_cursor: v.hide_local_cursor,
                trackpad_mode: v.trackpad_mode,
                adjust: v.adjust,
                uv_scale: v.uv_scale,
            })
        })
        .collect();
    Scene {
        clear: if pure_fullscreen {
            [0.0, 0.0, 0.0, 1.0]
        } else {
            th.bg
        },
        quads: b.quads,
        texts: b.texts,
        overlay_quad_start,
        overlay_text_start,
        images: b.images,
        video_areas,
        hits,
        focus_areas,
        drag_areas,
        terminal_size: b.terminal_size,
        scroll,
        max_scroll,
    }
}

/// 沉浸式远程桌面下的精简图标侧栏（58px），最大化远程画面可视面积。
fn compact_sidebar(b: &mut Builder<'_>, f: &Frame<'_>, nav_w: f32, h: f32, px: f32) {
    let s = b.s;
    let th = f.theme;
    b.rect(Rect::new(0.0, 0.0, nav_w, h), th.sidebar, 0.0);
    b.rect(Rect::new(nav_w - px, 0.0, px, h), th.border, 0.0);
    let logo_sz = 34.0 * s;
    let lx = ((nav_w - logo_sz) / 2.0).round();
    let ly = (14.0 * s).round();
    if let Some(surface) = brand_icon_surface() {
        b.images.push(ImageQuad {
            rect: Rect::new(lx, ly, logo_sz, logo_sz),
            clip: b.clip,
            surface,
            opaque: false,
            adjust: VideoAdjust::default(),
            uv_scale: (1.0, 1.0),
        });
    }
    let mut y = ly + logo_sz + 18.0 * s;
    let item_sz = 38.0 * s;
    let ix = ((nav_w - item_sz) / 2.0).round();
    for page in f.pages {
        let item = Rect::new(ix, y, item_sz, item_sz);
        let action = Action::Select(page.id);
        let selected = f.current.is_some_and(|c| c.id == page.id);
        let bg = if selected {
            th.accent_soft
        } else if f.hover == Some(action) {
            th.hover
        } else {
            th.sidebar
        };
        if bg != th.sidebar {
            b.rect(item, bg, 10.0 * s);
        }
        let color = if selected { th.accent } else { th.muted };
        let isz = 18.0 * s;
        icon(
            b,
            page.icon,
            item.x + (item.w - isz) / 2.0,
            item.y + (item.h - isz) / 2.0,
            isz,
            color,
            bg,
        );
        b.hit(item, action);
        y += item_sz + 8.0 * s;
    }
    // 底部主题切换图标按钮（自动/深色/浅色三态矢量图标）。
    let btn = Rect::new(ix, h - item_sz - 14.0 * s, item_sz, item_sz);
    let hover = f.hover == Some(Action::ToggleTheme);
    let bg = if hover { th.hover } else { th.neutral_soft };
    outline(b, btn, 10.0 * s, px, th.border, bg);
    let icon_sz = 15.0 * s;
    theme_icon(
        b,
        f.theme_mode,
        btn.x + (btn.w - icon_sz) / 2.0,
        btn.y + (btn.h - icon_sz) / 2.0,
        icon_sz,
        match f.theme_mode {
            ThemeMode::System => th.accent,
            ThemeMode::Dark => th.warning,
            ThemeMode::Light => th.accent,
        },
        bg,
    );
    b.hit(btn, Action::ToggleTheme);
}

/// 宽屏左侧栏：无背景双样条品牌图标、导航和紧凑底部主题/版本栏。
fn sidebar(b: &mut Builder<'_>, f: &Frame<'_>, nav_w: f32, h: f32, px: f32) {
    let s = b.s;
    let th = f.theme;
    b.rect(Rect::new(0.0, 0.0, nav_w, h), th.sidebar, 0.0);
    b.rect(Rect::new(nav_w - px, 0.0, px, h), th.border, 0.0);
    let logo_sz = 34.0 * s;
    let (mx, my) = (16.0 * s, 18.0 * s);
    if let Some(surface) = brand_icon_surface() {
        b.images.push(ImageQuad {
            rect: Rect::new(mx.round(), my.round(), logo_sz.round(), logo_sz.round()),
            clip: b.clip,
            surface,
            opaque: false,
            adjust: VideoAdjust::default(),
            uv_scale: (1.0, 1.0),
        });
    }
    let brand = b.layout(f.product, Style::Brand, None, false);
    let bh = brand.height;
    b.place(
        brand,
        mx + logo_sz + 10.0 * s,
        my + (logo_sz - bh) / 2.0,
        th.text,
    );

    let mut y = my + logo_sz + 22.0 * s;
    for page in f.pages {
        let item = Rect::new(10.0 * s, y, nav_w - 20.0 * s, 36.0 * s);
        let action = Action::Select(page.id);
        let selected = f.current.is_some_and(|c| c.id == page.id);
        let bg = if selected {
            th.accent_soft
        } else if f.hover == Some(action) {
            th.hover
        } else {
            th.sidebar
        };
        if bg != th.sidebar {
            b.rect(item, bg, 8.0 * s);
        }
        if selected {
            b.rect(
                Rect::new(
                    item.x + 2.0 * s,
                    item.y + 8.0 * s,
                    3.0 * s,
                    item.h - 16.0 * s,
                ),
                th.accent,
                1.5 * s,
            );
        }
        let color = if selected { th.accent } else { th.muted };
        let isz = 16.0 * s;
        icon(
            b,
            page.icon,
            item.x + 14.0 * s,
            item.y + (item.h - isz) / 2.0,
            isz,
            color,
            bg,
        );
        let laid = b.layout(&page.title, Style::Strong, None, false);
        let lh = laid.height;
        let tc = if selected { th.accent } else { th.text };
        b.place(laid, item.x + 40.0 * s, item.y + (item.h - lh) / 2.0, tc);
        b.hit(item, action);
        y += 40.0 * s;
    }

    // 底部：简洁单行版本 + 三态主题切换胶囊（跟随系统 / 深色 / 浅色）。
    let footer_h = 28.0 * s;
    let footer_y = h - 14.0 * s - footer_h;
    b.line(12.0 * s, footer_y - 11.0 * s, nav_w - 24.0 * s, th.border);
    let theme_label = f.theme_mode.label();
    let tl = b.layout(theme_label, Style::Caption, None, false);
    let (tlw, tlh) = (tl.width, tl.height);
    let ico_sz = 12.0 * s;
    let pill_w = ico_sz + 6.0 * s + tlw + 18.0 * s;
    let theme_btn = Rect::new(nav_w - 12.0 * s - pill_w, footer_y, pill_w, footer_h);
    let theme_bg = if f.hover == Some(Action::ToggleTheme) {
        th.hover
    } else {
        th.surface
    };
    outline(b, theme_btn, 7.0 * s, px, th.border, theme_bg);
    let ix = theme_btn.x + 9.0 * s;
    theme_icon(
        b,
        f.theme_mode,
        ix,
        theme_btn.y + (theme_btn.h - ico_sz) / 2.0,
        ico_sz,
        match f.theme_mode {
            ThemeMode::System => th.accent,
            ThemeMode::Dark => th.warning,
            ThemeMode::Light => th.accent,
        },
        theme_bg,
    );
    b.place(
        tl,
        ix + ico_sz + 6.0 * s,
        theme_btn.y + (theme_btn.h - tlh) / 2.0,
        th.text,
    );
    b.hit(theme_btn, Action::ToggleTheme);

    let ver_max = (theme_btn.x - 20.0 * s).max(40.0 * s);
    let ver = b.layout(f.version, Style::Caption, Some(ver_max), false);
    let vh = ver.height;
    b.place(ver, 14.0 * s, footer_y + (footer_h - vh) / 2.0, th.muted);
}

/// 窄屏底部标签栏：图标加文字。
fn tab_bar(b: &mut Builder<'_>, f: &Frame<'_>, bar: Rect, px: f32) {
    let s = b.s;
    let th = f.theme;
    b.rect(bar, th.surface, 0.0);
    b.line(0.0, bar.y, bar.w, th.border);
    let tab_w = bar.w / f.pages.len().max(1) as f32;
    for (i, page) in f.pages.iter().enumerate() {
        let item = Rect::new(i as f32 * tab_w, bar.y + px, tab_w, bar.h - px);
        let action = Action::Select(page.id);
        let selected = f.current.is_some_and(|c| c.id == page.id);
        let mut bg = th.surface;
        if !selected && f.hover == Some(action) {
            bg = th.hover;
            b.rect(item, bg, 0.0);
        }
        let color = if selected { th.accent } else { th.muted };
        let isz = 20.0 * s;
        icon(
            b,
            page.icon,
            item.x + (tab_w - isz) / 2.0,
            item.y + 9.0 * s,
            isz,
            color,
            bg,
        );
        let laid = b.layout(&page.title, Style::Caption, None, false);
        let (lw, _) = (laid.width, laid.height);
        b.place(laid, item.x + (tab_w - lw) / 2.0, item.y + 33.0 * s, color);
        b.hit(item, action);
    }
}

/// 描边矩形：外框颜色加内部底色。
fn outline(b: &mut Builder<'_>, r: Rect, radius: f32, t: f32, color: Rgba, bg: Rgba) {
    b.rect(r, color, radius);
    b.rect(
        Rect::new(
            r.x + t,
            r.y + t,
            (r.w - 2.0 * t).max(0.0),
            (r.h - 2.0 * t).max(0.0),
        ),
        bg,
        (radius - t).max(0.0),
    );
}

/// 矢量绘制三态主题图标：半圆对比（跟随系统）、弯月（深色）、太阳（浅色），全平台零字体缺字。
fn theme_icon(b: &mut Builder<'_>, mode: ThemeMode, x: f32, y: f32, size: f32, color: Rgba, bg: Rgba) {
    let s = b.s;
    match mode {
        ThemeMode::System => {
            // 跟随系统：像素对齐的外圆环 + 清晰左半圆实心对比，直观表达自动明暗。
            let d = (size * 0.86).round().max(8.0);
            let ox = (x + (size - d) / 2.0).round();
            let oy = (y + (size - d) / 2.0).round();
            let ring = (1.4 * s).max(1.0).round();
            outline(b, Rect::new(ox, oy, d, d), d / 2.0, ring, color, bg);
            let old_clip = b.clip;
            b.clip = b.clip.intersect(&Rect::new(ox, oy, (d / 2.0).round(), d));
            b.rect(Rect::new(ox, oy, d, d), color, d / 2.0);
            b.clip = old_clip;
        }
        ThemeMode::Light => {
            // 浅色：太阳（中心圆 + 四向短射线）。
            let core = size * 0.44;
            let cx = x + size / 2.0;
            let cy = y + size / 2.0;
            b.rect(
                Rect::new(cx - core / 2.0, cy - core / 2.0, core, core),
                color,
                core / 2.0,
            );
            let ray_len = (size * 0.18).max(1.5 * s);
            let ray_t = (1.5 * s).max(1.0);
            let off = core / 2.0 + 1.5 * s;
            b.rect(Rect::new(cx - ray_t / 2.0, cy - off - ray_len, ray_t, ray_len), color, ray_t / 2.0);
            b.rect(Rect::new(cx - ray_t / 2.0, cy + off, ray_t, ray_len), color, ray_t / 2.0);
            b.rect(Rect::new(cx - off - ray_len, cy - ray_t / 2.0, ray_len, ray_t), color, ray_t / 2.0);
            b.rect(Rect::new(cx + off, cy - ray_t / 2.0, ray_len, ray_t), color, ray_t / 2.0);
        }
        ThemeMode::Dark => {
            // 深色：弯月（实心圆叠加偏移底色圆）。
            let d = size * 0.78;
            let ox = x + (size - d) / 2.0;
            let oy = y + (size - d) / 2.0;
            b.rect(Rect::new(ox, oy, d, d), color, d / 2.0);
            let cut = d * 0.78;
            b.rect(
                Rect::new(ox + d * 0.34, oy - d * 0.12, cut, cut),
                bg,
                cut / 2.0,
            );
        }
    }
}

/// 绘制高对比零延迟软件指针（用于 KVM 无缝切屏操控 Android/iOS 或触控板模式无光标远端）。
fn draw_soft_cursor(b: &mut Builder<'_>, cx: f32, cy: f32, s: f32) {
    let outer = 16.0 * s;
    let mid = 12.0 * s;
    let core = 6.0 * s;
    b.rect(
        Rect::new(cx - outer / 2.0, cy - outer / 2.0, outer, outer),
        [0.0, 0.0, 0.0, 0.55],
        outer / 2.0,
    );
    b.rect(
        Rect::new(cx - mid / 2.0, cy - mid / 2.0, mid, mid),
        [1.0, 1.0, 1.0, 0.96],
        mid / 2.0,
    );
    b.rect(
        Rect::new(cx - core / 2.0, cy - core / 2.0, core, core),
        [0.14, 0.52, 0.98, 1.0],
        core / 2.0,
    );
}

/// 构建软件 KVM「远程无缝切屏」全屏叠加层场景：纯黑底色、100% 满屏无框渲染远端桌面，零顶部悬浮框遮挡。
pub(crate) fn build_overlay(
    overlay: &RemoteOverlay,
    width: f32,
    height: f32,
    scale: f32,
    text: &mut TextEngine,
) -> Scene {
    let full = Rect::new(0.0, 0.0, width, height);
    let mut b = Builder {
        s: scale,
        text,
        quads: Vec::new(),
        texts: Vec::new(),
        images: Vec::new(),
        videos: Vec::new(),
        hits: Vec::new(),
        terminal_size: None,
        content_bottom: height,
        clip: full,
    };
    let mut img_rect = full;
    if overlay.width > 0 && overlay.height > 0 {
        let sx = width / overlay.width as f32;
        let sy = height / overlay.height as f32;
        let fit = sx.min(sy);
        let dw = (overlay.width as f32 * fit).round().max(1.0);
        let dh = (overlay.height as f32 * fit).round().max(1.0);
        let dx = ((width - dw) / 2.0).round();
        let dy = ((height - dh) / 2.0).round();
        img_rect = Rect::new(dx, dy, dw, dh);
        b.images.push(ImageQuad {
            rect: img_rect,
            clip: full,
            surface: overlay.surface.clone(),
            opaque: true,
            adjust: VideoAdjust::default(),
            uv_scale: (1.0, 1.0),
        });
    }
    let overlay_quad_start = b.quads.len();
    let overlay_text_start = b.texts.len();
    if let Some((nx, ny)) = overlay.cursor_norm
        && overlay.width > 0
        && overlay.height > 0
    {
        let cx = img_rect.x + nx.clamp(0.0, 1.0) * img_rect.w;
        let cy = img_rect.y + ny.clamp(0.0, 1.0) * img_rect.h;
        draw_soft_cursor(&mut b, cx, cy, scale);
    }
    Scene {
        clear: [0.0, 0.0, 0.0, 1.0],
        quads: b.quads,
        texts: b.texts,
        overlay_quad_start,
        overlay_text_start,
        images: b.images,
        video_areas: Vec::new(),
        hits: Vec::new(),
        focus_areas: Vec::new(),
        drag_areas: Vec::new(),
        terminal_size: None,
        scroll: 0.0,
        max_scroll: 0.0,
    }
}

/// 纯净全屏 / 无边框浮窗下鼠标滑到顶部边缘时临时浮现的深色磨砂胶囊控制栏（自动适配竖屏窄手机浮窗换行，绝不裁切关键操作）。
fn floating_fullscreen_bar(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    page: PageId,
    badges: &[Badge],
    actions: &[ToolbarAction],
    width: f32,
    px: f32,
) {
    let s = b.s;
    let th = f.theme;
    let pad_x = 10.0 * s;
    let pad_y = 6.0 * s;
    let btn_h = 26.0 * s;
    let gap = 5.0 * s;
    let row_gap = 5.0 * s;
    let dot_sz = 7.0 * s;
    let status_text = badges.first().map(|t| t.text.as_str()).unwrap_or("");
    let status_laid =
        (!status_text.is_empty()).then(|| b.layout(status_text, Style::Small, None, false));
    let status_w = status_laid
        .as_ref()
        .map(|l| dot_sz + 7.0 * s + l.width + 10.0 * s)
        .unwrap_or(0.0);

    struct PillItem {
        label: String,
        action: ActionId,
        tone: ToolbarTone,
        active: bool,
        w: f32,
    }

    let mut items: Vec<PillItem> = Vec::with_capacity(actions.len() + 2);
    if f.float_window {
        let drag_label = if width / s >= 520.0 { "⠿ 移动" } else { "⠿" };
        let dw = b.layout(drag_label, Style::Small, None, false).width + 14.0 * s;
        items.push(PillItem {
            label: drag_label.to_owned(),
            action: DRAG_WINDOW,
            tone: ToolbarTone::Default,
            active: false,
            w: dw,
        });
        let pin_label = "置顶";
        let pw = b.layout(pin_label, Style::Small, None, false).width + 14.0 * s;
        items.push(PillItem {
            label: pin_label.to_owned(),
            action: TOGGLE_FLOAT_PIN,
            tone: ToolbarTone::Default,
            active: f.float_always_on_top,
            w: pw,
        });
    }
    for act in actions {
        let label = if act.action == TOGGLE_FULLSCREEN && f.fullscreen {
            "退出全屏"
        } else if act.action == TOGGLE_FLOAT_WINDOW && f.float_window {
            "还原"
        } else {
            act.label.as_str()
        };
        let bw = b.layout(label, Style::Small, None, false).width + 16.0 * s;
        items.push(PillItem {
            label: label.to_owned(),
            action: act.action,
            tone: act.tone,
            active: act.active,
            w: bw,
        });
    }

    let actions_w: f32 =
        items.iter().map(|it| it.w).sum::<f32>() + gap * items.len().saturating_sub(1) as f32;
    let max_bar_w = (width - 16.0 * s).max(160.0 * s);
    let inner_max = (max_bar_w - pad_x * 2.0).max(120.0 * s);
    let show_status = status_w > 0.0 && (status_w + actions_w) <= inner_max;

    // 宽屏单行胶囊；窄手机浮窗（如 360~420px）自动折成最多 2 行居中胶囊，确保「全屏 / 还原 / 断开」永不被裁切。
    let mut rows: Vec<Vec<usize>> = Vec::new();
    if show_status || actions_w <= inner_max {
        rows.push((0..items.len()).collect());
    } else {
        let mut cur: Vec<usize> = Vec::new();
        let mut cur_w = 0.0_f32;
        for (idx, it) in items.iter().enumerate() {
            let need = if cur.is_empty() { it.w } else { gap + it.w };
            if !cur.is_empty() && cur_w + need > inner_max && rows.len() < 2 {
                rows.push(cur);
                cur = vec![idx];
                cur_w = it.w;
            } else {
                cur.push(idx);
                cur_w += need;
            }
        }
        if !cur.is_empty() {
            rows.push(cur);
        }
    }

    let row_widths: Vec<f32> = rows
        .iter()
        .enumerate()
        .map(|(ri, r)| {
            let mut rw: f32 = r.iter().map(|&idx| items[idx].w).sum::<f32>()
                + gap * r.len().saturating_sub(1) as f32;
            if ri == 0 && show_status {
                rw += status_w;
            }
            rw
        })
        .collect();
    let max_row_w = row_widths.iter().copied().fold(0.0_f32, f32::max);
    let bar_w = (max_row_w + pad_x * 2.0).min(max_bar_w);
    let bar_h = rows.len() as f32 * btn_h
        + rows.len().saturating_sub(1) as f32 * row_gap
        + pad_y * 2.0;
    let radius = if rows.len() == 1 {
        bar_h / 2.0
    } else {
        14.0 * s
    };
    let bx = ((width - bar_w) / 2.0).round();
    let by = (8.0 * s).round();
    let bar_rect = Rect::new(bx, by, bar_w, bar_h);

    // 投影 + 深色半透明胶囊边框
    b.rect(
        Rect::new(bx, by + 3.0 * s, bar_w, bar_h),
        [0.0, 0.0, 0.0, 0.44],
        radius,
    );
    outline(
        b,
        bar_rect,
        radius,
        px,
        [1.0, 1.0, 1.0, 0.18],
        [0.06, 0.08, 0.13, 0.92],
    );

    for (ri, r) in rows.iter().enumerate() {
        let cy = by + pad_y + ri as f32 * (btn_h + row_gap);
        let rw = row_widths[ri].min(bar_w - pad_x * 2.0);
        let mut cx = bx + ((bar_w - rw) / 2.0).max(pad_x);
        if ri == 0 && show_status && let Some(laid) = status_laid.as_ref() {
            let lh = laid.height;
            b.rect(
                Rect::new(cx, cy + (btn_h - dot_sz) / 2.0, dot_sz, dot_sz),
                [0.13, 0.77, 0.37, 1.0],
                dot_sz / 2.0,
            );
            b.place(
                laid.clone(),
                cx + dot_sz + 7.0 * s,
                cy + (btn_h - lh) / 2.0,
                [0.88, 0.92, 0.98, 0.92],
            );
            cx += status_w;
        }
        for &idx in r {
            let item = &items[idx];
            if cx + item.w > bx + bar_w - pad_x + 2.0 {
                break;
            }
            let rect = Rect::new(cx, cy, item.w, btn_h);
            let a = Action::Invoke(page, item.action);
            let hovered = f.hover == Some(a);
            let pressed = f.pressed == Some(a);
            let (bg, fg) = match item.tone {
                ToolbarTone::Primary => (
                    if pressed {
                        th.accent_pressed
                    } else if hovered {
                        th.accent_hover
                    } else {
                        th.accent
                    },
                    th.on_accent,
                ),
                ToolbarTone::Danger => (
                    if hovered || pressed {
                        th.danger
                    } else {
                        [0.90, 0.22, 0.25, 0.24]
                    },
                    if hovered || pressed {
                        [1.0, 1.0, 1.0, 1.0]
                    } else {
                        [1.0, 0.52, 0.54, 1.0]
                    },
                ),
                ToolbarTone::Default if item.active => (
                    if hovered || pressed {
                        th.accent_hover
                    } else {
                        th.accent
                    },
                    th.on_accent,
                ),
                ToolbarTone::Default => (
                    if pressed {
                        [1.0, 1.0, 1.0, 0.20]
                    } else if hovered {
                        [1.0, 1.0, 1.0, 0.14]
                    } else {
                        [1.0, 1.0, 1.0, 0.08]
                    },
                    [0.95, 0.97, 1.0, 0.96],
                ),
            };
            b.rect(rect, bg, btn_h / 2.0);
            let laid = b.layout(&item.label, Style::Small, None, false);
            let (lw, lh) = (laid.width, laid.height);
            b.place(
                laid,
                rect.x + (item.w - lw) / 2.0,
                rect.y + (btn_h - lh) / 2.0,
                fg,
            );
            b.hit(rect, a);
            cx += item.w + gap;
        }
    }
}

/// 导航图标：用圆角矩形组合的清晰矢量图形，`bg` 为图标所在的底色。
fn icon(b: &mut Builder<'_>, kind: PageIcon, x: f32, y: f32, size: f32, color: Rgba, bg: Rgba) {
    let s = b.s;
    let t = (1.6 * s).max(1.0);
    match kind {
        PageIcon::Devices => {
            // 2×2 圆角设备中心网格图标，与远程桌面屏幕图标清晰区分。
            let gap = 2.6 * s;
            let cell = ((size - gap) / 2.0).max(3.0 * s);
            for row in 0..2 {
                for col in 0..2 {
                    let rx = x + col as f32 * (cell + gap);
                    let ry = y + row as f32 * (cell + gap);
                    if row == 0 && col == 0 {
                        b.rect(Rect::new(rx, ry, cell, cell), color, 2.2 * s);
                    } else {
                        outline(b, Rect::new(rx, ry, cell, cell), 2.2 * s, t, color, bg);
                    }
                }
            }
        }
        PageIcon::Terminal => {
            let r = Rect::new(x, y + 1.5 * s, size, size - 3.0 * s);
            outline(b, r, 3.5 * s, t, color, bg);
            b.rect(
                Rect::new(x + 4.0 * s, r.y + r.h * 0.36, 4.5 * s, t),
                color,
                t / 2.0,
            );
            b.rect(
                Rect::new(x + 8.5 * s, r.y + r.h * 0.62, 5.5 * s, t),
                color,
                t / 2.0,
            );
        }
        PageIcon::Desktop => {
            let screen = Rect::new(x, y + 1.5 * s, size, size * 0.68);
            outline(b, screen, 3.0 * s, t, color, bg);
            b.rect(
                Rect::new(x + size / 2.0 - t / 2.0, screen.bottom(), t, size * 0.14),
                color,
                0.0,
            );
            b.rect(
                Rect::new(x + size * 0.26, y + size - t - s, size * 0.48, t),
                color,
                t / 2.0,
            );
        }
        PageIcon::Kvm => {
            // 双屏协同图标：左右两块屏幕 + 中间跨屏流转连接桥。
            let gap = 3.0 * s;
            let sw = ((size - gap) / 2.0).max(4.0 * s);
            let sh = size * 0.66;
            let sy = y + (size - sh) / 2.0;
            outline(b, Rect::new(x, sy, sw, sh), 2.5 * s, t, color, bg);
            outline(b, Rect::new(x + sw + gap, sy, sw, sh), 2.5 * s, t, color, bg);
            b.rect(
                Rect::new(x + sw * 0.55, sy + sh / 2.0 - t / 2.0, sw * 0.9 + gap, t),
                color,
                t / 2.0,
            );
        }
        PageIcon::Files => {
            let r = Rect::new(x + 2.5 * s, y, size - 5.0 * s, size);
            outline(b, r, 3.0 * s, t, color, bg);
            for i in 0..3 {
                let ly = r.y + r.h * (0.32 + 0.18 * i as f32);
                b.rect(
                    Rect::new(r.x + 3.5 * s, ly, r.w - 7.0 * s, t),
                    color,
                    t / 2.0,
                );
            }
        }
        PageIcon::Settings => {
            // 三条滑杆，各带一个圆形滑块。
            let k = size * 0.34;
            for (i, at) in [0.68_f32, 0.3, 0.55].into_iter().enumerate() {
                let cy = y + size * (0.18 + 0.32 * i as f32);
                b.rect(Rect::new(x, cy - t / 2.0, size, t), color, t / 2.0);
                let kx = x + size * at - k / 2.0;
                outline(b, Rect::new(kx, cy - k / 2.0, k, k), k / 2.0, t, color, bg);
            }
        }
        PageIcon::Generic => {
            let d = size * 0.7;
            b.rect(
                Rect::new(x + (size - d) / 2.0, y + (size - d) / 2.0, d, d),
                color,
                4.0 * s,
            );
        }
    }
}

/// 设备外形图（约 44×32 逻辑点）。
fn device_glyph(b: &mut Builder<'_>, kind: DeviceKind, x: f32, y: f32, color: Rgba, bg: Rgba) {
    let s = b.s;
    let t = 2.0 * s;
    match kind {
        DeviceKind::Laptop => {
            let screen = Rect::new(x + 5.0 * s, y + 2.0 * s, 34.0 * s, 23.0 * s);
            outline(b, screen, 3.5 * s, t, color, bg);
            b.rect(
                Rect::new(x, y + 26.0 * s, 44.0 * s, 4.0 * s),
                color,
                2.0 * s,
            );
        }
        DeviceKind::Desktop => {
            let screen = Rect::new(x + 2.0 * s, y, 40.0 * s, 25.0 * s);
            outline(b, screen, 3.5 * s, t, color, bg);
            b.rect(
                Rect::new(x + 20.5 * s, y + 25.0 * s, 3.0 * s, 4.0 * s),
                color,
                0.0,
            );
            b.rect(
                Rect::new(x + 13.0 * s, y + 29.0 * s, 18.0 * s, 3.0 * s),
                color,
                1.5 * s,
            );
        }
        DeviceKind::Phone => {
            let body = Rect::new(x + 13.0 * s, y, 18.0 * s, 32.0 * s);
            outline(b, body, 4.5 * s, t, color, bg);
            b.rect(
                Rect::new(x + 19.0 * s, y + 27.0 * s, 6.0 * s, 2.0 * s),
                color,
                s,
            );
        }
        DeviceKind::Tablet => {
            let body = Rect::new(x + 8.0 * s, y, 28.0 * s, 32.0 * s);
            outline(b, body, 4.0 * s, t, color, bg);
            b.rect(
                Rect::new(x + 19.0 * s, y + 27.0 * s, 6.0 * s, 2.0 * s),
                color,
                s,
            );
        }
        DeviceKind::Headset => {
            let body = Rect::new(x, y + 6.0 * s, 44.0 * s, 20.0 * s);
            outline(b, body, 10.0 * s, t, color, bg);
            for lx in [x + 7.0 * s, x + 25.0 * s] {
                b.rect(
                    Rect::new(lx, y + 11.0 * s, 12.0 * s, 10.0 * s),
                    color,
                    5.0 * s,
                );
            }
        }
        DeviceKind::Server => {
            for i in 0..2 {
                let r = Rect::new(
                    x + 2.0 * s,
                    y + 2.0 * s + i as f32 * 15.0 * s,
                    40.0 * s,
                    12.0 * s,
                );
                outline(b, r, 3.0 * s, t, color, bg);
                b.rect(
                    Rect::new(r.x + 6.0 * s, r.y + 5.0 * s, 3.0 * s, 3.0 * s),
                    color,
                    1.5 * s,
                );
            }
        }
    }
}

fn tone_colors(th: &Theme, tone: Tone) -> (Rgba, Rgba) {
    match tone {
        Tone::Positive => (th.success, th.success_soft),
        Tone::Warning => (th.warning, th.warning_soft),
        Tone::Negative => (th.danger, th.danger_soft),
        Tone::Neutral => (th.muted, th.neutral_soft),
        Tone::Accent => (th.accent, th.accent_soft),
    }
}

fn badge(b: &mut Builder<'_>, th: &Theme, badge: &Badge, x: f32, y: f32) -> (f32, f32) {
    let (fg, bg) = tone_colors(th, badge.tone);
    b.badge(&badge.text, x, y, fg, bg)
}

fn badge_width(b: &mut Builder<'_>, badge: &Badge) -> f32 {
    b.layout(&badge.text, Style::Small, None, false).width + 16.0 * b.s
}

const BUTTON_H: f32 = if cfg!(any(target_os = "android", target_os = "ios")) {
    38.0
} else {
    34.0
};

fn button_width(b: &mut Builder<'_>, label: &str) -> f32 {
    b.layout(label, Style::Button, None, false).width + 30.0 * b.s
}

/// 按钮，返回宽高。`action` 为 None 时显示为不可用且不注册点击区域。
/// `on_soft` 为 true 时次要按钮用卡片底色（放在有色背景上）。
#[allow(clippy::too_many_arguments)]
fn button_at(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    label: &str,
    action: Option<Action>,
    primary: bool,
    on_soft: bool,
    rect: Rect,
) {
    let s = b.s;
    let th = f.theme;
    let px = s.max(1.0).round();
    let laid = b.layout(label, Style::Button, None, false);
    let (lw, lh) = (laid.width, laid.height);
    let hovered = action.is_some() && f.hover == action;
    let pressed = action.is_some() && f.pressed == action;
    let radius = 8.0 * s;
    let (bg, fg, border) = match (action.is_some(), primary) {
        (false, _) => (th.neutral_soft, th.muted, Some(th.border)),
        (true, true) if pressed => (th.accent_pressed, th.on_accent, None),
        (true, true) if hovered => (th.accent_hover, th.on_accent, None),
        (true, true) => (th.accent, th.on_accent, None),
        (true, false) if hovered || pressed => (th.hover, th.text, Some(th.border)),
        (true, false) if on_soft => (th.elevated, th.text, Some(th.border)),
        (true, false) => (th.surface, th.text, Some(th.border)),
    };
    if let Some(bc) = border {
        outline(b, rect, radius, px, bc, bg);
    } else {
        b.rect(rect, bg, radius);
    }
    b.place(
        laid,
        rect.x + (rect.w - lw) / 2.0,
        rect.y + (rect.h - lh) / 2.0,
        fg,
    );
    if let Some(a) = action {
        b.hit(rect, a);
    }
}

fn button(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    label: &str,
    action: Option<Action>,
    primary: bool,
    x: f32,
    y: f32,
) -> (f32, f32) {
    let w = button_width(b, label);
    let rect = Rect::new(x, y, w, BUTTON_H * b.s);
    button_at(b, f, label, action, primary, false, rect);
    (rect.w, rect.h)
}

/// 一行按钮，放不下时换行。返回高度。
fn button_row(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    buttons: &[(&str, Option<Action>, bool)],
    on_soft: bool,
    x: f32,
    y: f32,
    w: f32,
) -> f32 {
    let s = b.s;
    let (gap, bh) = (10.0 * s, BUTTON_H * s);
    let (mut cx, mut cy) = (x, y);
    for (label, action, primary) in buttons {
        let bw = button_width(b, label);
        if cx > x && cx + bw > x + w {
            cx = x;
            cy += bh + gap;
        }
        button_at(
            b,
            f,
            label,
            *action,
            *primary,
            on_soft,
            Rect::new(cx, cy, bw, bh),
        );
        cx += bw + gap;
    }
    cy + bh - y
}

/// 设备卡片网格（支持内联能力标签与多个操作按钮）。返回高度。
fn tiles(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    page: PageId,
    items: &[Tile],
    x: f32,
    y: f32,
    w: f32,
) -> f32 {
    let s = b.s;
    let th = f.theme;
    let gap = 14.0 * s;
    let pad = 16.0 * s;
    let cols = (((w + gap) / (280.0 * s + gap)).floor() as usize).clamp(1, 3);
    let tw = (w - gap * (cols - 1) as f32) / cols as f32;
    let inner = (tw - 2.0 * pad).max(40.0 * s);
    let mut cy = y;
    for row in items.chunks(cols) {
        // 先量出这一行最高的卡片，按钮在同一行内对齐到底部。
        let mut row_h: f32 = 0.0;
        for t in row {
            let title_h = b.layout(&t.title, Style::Title, Some(inner), false).height;
            let detail_h = if t.detail.is_empty() {
                0.0
            } else {
                b.layout(&t.detail, Style::Caption, Some(inner), false)
                    .height
                    + 3.0 * s
            };
            let chips_h = if t.chips.is_empty() { 0.0 } else { 24.0 * s };
            let has_actions = t.action.is_some() || !t.secondary_actions.is_empty();
            let action_h = if has_actions { 12.0 * s + 34.0 * s } else { 0.0 };
            row_h =
                row_h.max(46.0 * s + 12.0 * s + title_h + detail_h + chips_h + action_h + pad);
        }
        let is_dark = th.bg[0] < 0.5;
        let banner_bg = if is_dark { th.elevated } else { th.bg };
        for (i, t) in row.iter().enumerate() {
            let tx = x + i as f32 * (tw + gap);
            let r = Rect::new(tx, cy, tw, row_h);
            b.rect(Rect::new(r.x, r.y + 2.0 * s, r.w, r.h), th.shadow, 12.0 * s);
            let border = if t.highlight { th.accent } else { th.border };
            let bt = if t.highlight {
                2.0 * s
            } else {
                s.max(1.0).round()
            };
            outline(b, r, 12.0 * s, bt, border, th.surface);
            let online = t.online.unwrap_or(true);
            let gc = if online { th.accent } else { th.muted };
            // 顶部质感横幅条：上圆角、下直角与分割线严丝合缝，展示设备外形 + 在线状态 + 可选角色角标。
            let banner_h = 46.0 * s;
            let inset = bt;
            b.rect(
                Rect::new(r.x + inset, r.y + inset, r.w - 2.0 * inset, banner_h),
                banner_bg,
                11.0 * s,
            );
            b.rect(
                Rect::new(
                    r.x + inset,
                    r.y + banner_h - 11.0 * s,
                    r.w - 2.0 * inset,
                    11.0 * s,
                ),
                banner_bg,
                0.0,
            );
            b.line(r.x + inset, r.y + banner_h, r.w - 2.0 * inset, th.border);
            device_glyph(
                b,
                t.kind,
                tx + pad,
                cy + (banner_h - 30.0 * s) / 2.0,
                gc,
                banner_bg,
            );
            let mut right_edge = tx + tw - pad;
            if let Some(tag) = &t.badge {
                let bw = badge_width(b, tag);
                let bh = b.layout(&tag.text, Style::Small, None, false).height + 4.0 * s;
                badge(
                    b,
                    &th,
                    tag,
                    right_edge - bw,
                    cy + (banner_h - bh) / 2.0,
                );
                right_edge -= bw + 8.0 * s;
            }
            if let Some(on) = t.online {
                let label = if on { "在线" } else { "离线" };
                let laid = b.layout(label, Style::Small, None, false);
                let (lw, lh) = (laid.width, laid.height);
                let d = 8.0 * s;
                let pill_w = d + 6.0 * s + lw + 14.0 * s;
                let pill_h = lh + 6.0 * s;
                let px0 = right_edge - pill_w;
                let py0 = cy + (banner_h - pill_h) / 2.0;
                let (dot_col, pill_bg, txt_col) = if on {
                    (th.success, th.success_soft, th.success)
                } else {
                    (th.switch_off, th.neutral_soft, th.muted)
                };
                b.rect(Rect::new(px0, py0, pill_w, pill_h), pill_bg, pill_h / 2.0);
                b.rect(
                    Rect::new(px0 + 7.0 * s, py0 + (pill_h - d) / 2.0, d, d),
                    dot_col,
                    d / 2.0,
                );
                b.place(laid, px0 + 7.0 * s + d + 5.0 * s, py0 + 3.0 * s, txt_col);
            }
            let mut ty = cy + banner_h + 12.0 * s;
            ty += b.label(&t.title, Style::Title, tx + pad, ty, Some(inner), th.text);
            if !t.detail.is_empty() {
                ty += 3.0 * s;
                ty += b.label(
                    &t.detail,
                    Style::Caption,
                    tx + pad,
                    ty,
                    Some(inner),
                    th.muted,
                );
            }
            if !t.chips.is_empty() {
                ty += 8.0 * s;
                let mut cx = tx + pad;
                for chip in &t.chips {
                    let cw = badge_width(b, chip);
                    if cx + cw > tx + tw - pad {
                        break;
                    }
                    badge(b, &th, chip, cx, ty);
                    cx += cw + 6.0 * s;
                }
            }
            // 底部操作按钮行（主操作 + 若干次操作平分或紧凑排布）。
            let mut btns: Vec<(&str, ActionId, bool)> = Vec::new();
            if let Some((label, act)) = &t.action {
                btns.push((label.as_str(), *act, online));
            }
            for (label, act) in &t.secondary_actions {
                btns.push((label.as_str(), *act, false));
            }
            if !btns.is_empty() {
                let bgap = 8.0 * s;
                let n = btns.len() as f32;
                let bw = ((inner - bgap * (n - 1.0)) / n).max(40.0 * s);
                let by = cy + row_h - pad - 34.0 * s;
                for (bi, (label, act, primary)) in btns.into_iter().enumerate() {
                    let br = Rect::new(tx + pad + bi as f32 * (bw + bgap), by, bw, 34.0 * s);
                    button_at(b, f, label, Some(Action::Invoke(page, act)), primary, false, br);
                }
            }
        }
        cy += row_h + gap;
    }
    (cy - gap - y).max(0.0)
}

/// 现代下划线式标签栏：底部细分割线贯穿内容宽度，激活项高亮并带圆角强调指示条，告别大块灰底留白。返回高度。
fn tabs(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    page: PageId,
    items: &[TabItem],
    x: f32,
    y: f32,
    w: f32,
) -> f32 {
    if items.is_empty() {
        return 0.0;
    }
    let s = b.s;
    let th = f.theme;
    let px = s.max(1.0).round();
    let touch = cfg!(any(target_os = "android", target_os = "ios"));
    let item_h = if touch { 42.0 } else { 34.0 } * s;
    let gap = 4.0 * s;
    let mut cx = x;
    let mut cy = y;
    let mut active_indicator: Option<Rect> = None;
    for item in items {
        let style = if item.active {
            Style::Strong
        } else {
            Style::Muted
        };
        let pad_x = 12.0 * s;
        let close_w = if item.close.is_none() {
            0.0
        } else if touch {
            38.0 * s
        } else {
            26.0 * s
        };
        let budget = (w - 2.0 * pad_x - close_w).max(1.0);
        let shown_badge = item
            .badge
            .as_ref()
            .filter(|tg| badge_width(b, tg) + 62.0 * s <= budget);
        let badge_w = shown_badge.map_or(0.0, |tg| badge_width(b, tg) + 6.0 * s);
        let label_limit = (budget - badge_w).min(240.0 * s);
        let laid = b.text.single_line(&item.label, style, s, label_limit);
        let (lw, lh) = (laid.width.min(label_limit), laid.height);
        let iw = (lw + 2.0 * pad_x + badge_w + close_w).min(w);
        if cx > x && cx + iw > x + w {
            cx = x;
            cy += item_h + 4.0 * s;
        }
        let rect = Rect::new(cx, cy, iw, item_h);
        let act = Action::Invoke(page, item.action);
        let hovered = f.hover == Some(act);
        if !item.active && hovered {
            b.rect(
                Rect::new(rect.x, rect.y + 3.0 * s, rect.w, rect.h - 6.0 * s),
                th.hover,
                7.0 * s,
            );
        }
        let tc = if item.active {
            th.accent
        } else if hovered {
            th.text
        } else {
            th.muted
        };
        b.place(laid, cx + pad_x, cy + (item_h - lh) / 2.0, tc);
        if let Some(tg) = shown_badge {
            let bh = b.layout(&tg.text, Style::Small, None, false).height + 4.0 * s;
            badge(
                b,
                &th,
                tg,
                cx + pad_x + lw + 6.0 * s,
                cy + (item_h - bh) / 2.0,
            );
        }
        if item.active {
            let ind_h = (2.5 * s).max(2.0).round();
            active_indicator = Some(Rect::new(
                cx + pad_x * 0.5,
                cy + item_h - ind_h + px,
                (iw - pad_x).max(16.0 * s),
                ind_h,
            ));
        }
        if let Some(close_act) = item.close {
            let ca = Action::Invoke(page, close_act);
            let cr = Rect::new(cx + iw - close_w, cy + 2.0 * s, close_w, item_h - 4.0 * s);
            if f.hover == Some(ca) {
                b.rect(cr, th.danger_soft, 5.0 * s);
            }
            let x_laid = b.layout("×", Style::Small, None, false);
            let (xw, xh) = (x_laid.width, x_laid.height);
            b.place(
                x_laid,
                cr.x + (cr.w - xw) / 2.0,
                cr.y + (cr.h - xh) / 2.0,
                if f.hover == Some(ca) { th.danger } else { th.muted },
            );
            // 先注册标签主体，再注册关闭按钮（命中检测从后向前优先关闭按钮）。
            b.hit(Rect::new(rect.x, rect.y, rect.w - close_w, rect.h), act);
            b.hit(cr, ca);
        } else {
            b.hit(rect, act);
        }
        cx += iw + gap;
    }
    let total_h = (cy + item_h + px) - y;
    b.line(x, y + total_h - px, w, th.border);
    if let Some(ind) = active_indicator {
        b.rect(ind, th.accent, ind.h / 2.0);
    }
    total_h
}

/// 紧凑水平工具栏：左侧状态徽章 + 右侧操作按钮。返回高度。
#[allow(clippy::too_many_arguments)]
fn toolbar(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    page: PageId,
    badges: &[Badge],
    actions: &[ToolbarAction],
    x: f32,
    y: f32,
    w: f32,
) -> f32 {
    let s = b.s;
    let th = f.theme;
    let px = s.max(1.0).round();
    let pad_x = 12.0 * s;
    let pad_y = 6.0 * s;
    let btn_h = if cfg!(any(target_os = "android", target_os = "ios")) {
        33.0 * s
    } else {
        28.0 * s
    };
    let gap = 7.0 * s;
    let border_idx = b.rect(Rect::new(x, y, w, 0.0), th.border, 10.0 * s);
    let fill_idx = b.rect(
        Rect::new(x + px, y + px, w - 2.0 * px, 0.0),
        th.surface,
        10.0 * s - px,
    );
    let mut cx = x + pad_x;
    let mut cy = y + pad_y;
    for tag in badges {
        let bw = badge_width(b, tag);
        if cx > x + pad_x && cx + bw > x + w - pad_x {
            cx = x + pad_x;
            cy += btn_h + gap;
        }
        let bh = b.layout(&tag.text, Style::Small, None, false).height + 4.0 * s;
        badge(b, &th, tag, cx, cy + (btn_h - bh).max(0.0) / 2.0);
        cx += bw + 6.0 * s;
    }
    // 若右侧操作按钮与左侧徽章能放进同一行，则右对齐贴靠工具栏右侧，呈现专业原生桌面顶栏观感。
    let available = (w - 2.0 * pad_x).max(1.0);
    let labels: Vec<_> = actions
        .iter()
        .map(|a| {
            let laid = b
                .text
                .single_line(&a.label, Style::Small, s, available - 20.0 * s);
            let width = (laid.width + 20.0 * s).max(btn_h).min(available);
            (laid, width)
        })
        .collect();
    let total_actions_w: f32 =
        labels.iter().map(|(_, w)| w).sum::<f32>() + gap * actions.len().saturating_sub(1) as f32;
    let right_start = x + w - pad_x - total_actions_w;
    let right_aligned = !actions.is_empty() && right_start >= cx + 8.0 * s;
    if right_aligned {
        cx = right_start;
    } else if !badges.is_empty() && !actions.is_empty() {
        cx += 6.0 * s;
    }
    for (act, (laid, bw)) in actions.iter().zip(labels) {
        let (lw, lh) = (laid.width, laid.height);
        // `right_aligned` 分支已验证整组按钮总宽能放进同一行；
        // 用 `+ 0.5` 避免 `f32` 累加舍入误差导致最后一个按钮（如 Escape）被误判换行。
        if !right_aligned && cx > x + pad_x && cx + bw > x + w - pad_x + 0.5 {
            cx = x + pad_x;
            cy += btn_h + gap;
        }
        let rect = Rect::new(cx, cy, bw, btn_h);
        let a = Action::Invoke(page, act.action);
        let hovered = f.hover == Some(a);
        let pressed = f.pressed == Some(a);
        let (bg, fg, border) = match act.tone {
            ToolbarTone::Primary => (
                if pressed {
                    th.accent_pressed
                } else if hovered {
                    th.accent_hover
                } else {
                    th.accent
                },
                th.on_accent,
                None,
            ),
            ToolbarTone::Danger => (
                if hovered || pressed {
                    th.danger
                } else {
                    th.danger_soft
                },
                if hovered || pressed {
                    th.on_accent
                } else {
                    th.danger
                },
                None,
            ),
            ToolbarTone::Default if act.active => (th.accent_soft, th.accent, None),
            ToolbarTone::Default => (
                if hovered || pressed {
                    th.hover
                } else {
                    th.surface
                },
                th.text,
                Some(th.border),
            ),
        };
        if let Some(bc) = border {
            outline(b, rect, 7.0 * s, px, bc, bg);
        } else {
            b.rect(rect, bg, 7.0 * s);
        }
        b.place(
            laid,
            rect.x + (rect.w - lw) / 2.0,
            rect.y + (rect.h - lh) / 2.0,
            fg,
        );
        b.hit(rect, a);
        cx += bw + gap;
    }
    let h = (cy + btn_h + pad_y) - y;
    b.quads[border_idx].rect.h = h;
    b.quads[fill_idx].rect.h = (h - 2.0 * px).max(0.0);
    h
}

/// 水平指标卡网格（工作台概览）。返回高度。
fn metrics(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    page: PageId,
    cards: &[MetricCard],
    x: f32,
    y: f32,
    w: f32,
) -> f32 {
    if cards.is_empty() {
        return 0.0;
    }
    let s = b.s;
    let th = f.theme;
    let px = s.max(1.0).round();
    let gap = 12.0 * s;
    let mut cols = (((w + gap) / (190.0 * s + gap)).floor() as usize)
        .clamp(1, cards.len().min(4));
    // 4 张指标卡在中等宽度下避免 3+1 孤单换行，改为对称 2×2。
    if cards.len() == 4 && cols == 3 {
        cols = 2;
    }
    let cw = (w - gap * (cols - 1) as f32) / cols as f32;
    let pad = 14.0 * s;
    let inner = (cw - 2.0 * pad - 6.0 * s).max(40.0 * s);
    let mut cy = y;
    for row in cards.chunks(cols) {
        let mut row_h: f32 = 0.0;
        for c in row {
            let lh = b.layout(&c.label, Style::Small, Some(inner), false).height;
            let vh = b.layout(&c.value, Style::Title, Some(inner), false).height;
            let dh = if c.detail.is_empty() {
                0.0
            } else {
                b.layout(&c.detail, Style::Caption, Some(inner), false).height + 3.0 * s
            };
            row_h = row_h.max(pad + lh + 6.0 * s + vh + dh + pad);
        }
        for (i, c) in row.iter().enumerate() {
            let cx = x + i as f32 * (cw + gap);
            let rect = Rect::new(cx, cy, cw, row_h);
            let act = c.action.map(|a| Action::Invoke(page, a));
            let hovered = act.is_some() && f.hover == act;
            let (fg, _) = tone_colors(&th, c.tone);
            b.rect(Rect::new(rect.x, rect.y + 2.0 * s, rect.w, rect.h), th.shadow, 12.0 * s);
            outline(
                b,
                rect,
                12.0 * s,
                px,
                if hovered { th.accent } else { th.border },
                if hovered { th.hover } else { th.surface },
            );
            b.rect(
                Rect::new(cx + 1.0 * s, cy + 12.0 * s, 3.0 * s, (row_h - 24.0 * s).max(8.0 * s)),
                fg,
                1.5 * s,
            );
            let tx = cx + pad + 4.0 * s;
            let mut ty = cy + pad;
            ty += b.label(&c.label, Style::Small, tx, ty, Some(inner), th.muted) + 6.0 * s;
            ty += b.label(&c.value, Style::Title, tx, ty, Some(inner), th.text);
            if !c.detail.is_empty() {
                ty += 3.0 * s;
                b.label(&c.detail, Style::Caption, tx, ty, Some(inner), th.muted);
            }
            if let Some(a) = act {
                b.hit(rect, a);
            }
        }
        cy += row_h + gap;
    }
    (cy - gap - y).max(0.0)
}

/// 紧凑结构化列表卡片（主机簿、SSH config、最近记录、远端文件浏览）。返回高度。
fn list_rows(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    page: PageId,
    rows: &[ListRow],
    x: f32,
    y: f32,
    w: f32,
) -> f32 {
    if rows.is_empty() {
        return 0.0;
    }
    let s = b.s;
    let th = f.theme;
    let px = s.max(1.0).round();
    let pad = 16.0 * s;
    let btn_h = 30.0 * s;
    let card = Card::begin(b, &th, x, y, w);
    let mut cy = y;
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            b.line(x + pad, cy, w - 2.0 * pad, th.border);
        }
        let mut actions_w = 0.0f32;
        let btn_widths: Vec<f32> = row
            .actions
            .iter()
            .map(|(l, _, _)| b.layout(l, Style::Small, None, false).width + 22.0 * s)
            .collect();
        for (bi, bw) in btn_widths.iter().enumerate() {
            actions_w += *bw;
            if bi > 0 {
                actions_w += 8.0 * s;
            }
        }
        let badge_col = row
            .badge
            .as_ref()
            .map_or(0.0, |tg| badge_width(b, tg) + 12.0 * s);
        let inline_text_w = w - 2.0 * pad - badge_col - actions_w - 16.0 * s;
        let stack_actions = !row.actions.is_empty() && inline_text_w < 170.0 * s;
        let text_w = if stack_actions {
            (w - 2.0 * pad - badge_col).max(80.0 * s)
        } else {
            inline_text_w.max(60.0 * s)
        };
        let th_title = b.layout(&row.title, Style::Strong, Some(text_w), false).height;
        let th_detail = if row.detail.is_empty() {
            0.0
        } else {
            b.layout(&row.detail, Style::Caption, Some(text_w), false).height + 3.0 * s
        };
        let row_h = if stack_actions {
            let mut bx = x + pad;
            let mut lines = 1usize;
            for bw in &btn_widths {
                if bx > x + pad && bx + *bw > x + w - pad + 0.5 {
                    bx = x + pad;
                    lines += 1;
                }
                bx += *bw + 8.0 * s;
            }
            let btns_h = lines as f32 * btn_h + (lines.saturating_sub(1) as f32) * 8.0 * s;
            14.0 * s + (th_title + th_detail).max(22.0 * s) + 12.0 * s + btns_h + 14.0 * s
        } else {
            (th_title + th_detail).max(btn_h) + 26.0 * s
        };
        let row_rect = Rect::new(x + px, cy + px, w - 2.0 * px, row_h - px);
        // 第一个按钮悬停时轻微高亮整行。
        if let Some((_, first_act, _)) = row.actions.first()
            && f.hover == Some(Action::Invoke(page, *first_act))
        {
            b.rect(row_rect, th.hover, if rows.len() == 1 { 11.0 * s } else { 0.0 });
        }
        let mut lx = x + pad;
        let top_block_h = if stack_actions {
            (th_title + th_detail).max(22.0 * s)
        } else {
            row_h
        };
        let top_base_y = if stack_actions { cy + 14.0 * s } else { cy };
        if let Some(tg) = &row.badge {
            let bh = b.layout(&tg.text, Style::Small, None, false).height + 4.0 * s;
            badge(b, &th, tg, lx, top_base_y + (top_block_h - bh) / 2.0);
            lx += badge_col;
        }
        let ty = top_base_y + (top_block_h - th_title - th_detail) / 2.0;
        b.label(&row.title, Style::Strong, lx, ty, Some(text_w), th.text);
        if !row.detail.is_empty() {
            b.label(
                &row.detail,
                Style::Caption,
                lx,
                ty + th_title + 3.0 * s,
                Some(text_w),
                th.muted,
            );
        }
        if !row.actions.is_empty() {
            let (mut bx, mut by) = if stack_actions {
                (x + pad, cy + 14.0 * s + (th_title + th_detail).max(22.0 * s) + 12.0 * s)
            } else {
                (x + w - pad - actions_w, cy + (row_h - btn_h) / 2.0)
            };
            for ((label, act, primary), bw) in row.actions.iter().zip(btn_widths) {
                if stack_actions && bx > x + pad && bx + bw > x + w - pad + 0.5 {
                    bx = x + pad;
                    by += btn_h + 8.0 * s;
                }
                let br = Rect::new(bx, by, bw, btn_h);
                button_at(
                    b,
                    f,
                    label,
                    Some(Action::Invoke(page, *act)),
                    *primary,
                    false,
                    br,
                );
                bx += bw + 8.0 * s;
            }
        }
        cy += row_h;
    }
    card.end(b, cy)
}

/// 一组设置开关，放在同一张卡片中。返回高度。
fn toggles(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    page: PageId,
    rows: &[(&str, &str, bool, ActionId)],
    x: f32,
    y: f32,
    w: f32,
) -> f32 {
    let s = b.s;
    let th = f.theme;
    let pad = 16.0 * s;
    let (sw, sh) = (38.0 * s, 22.0 * s);
    let text_w = (w - 2.0 * pad - sw - 16.0 * s).max(40.0 * s);
    let card = Card::begin(b, &th, x, y, w);
    let mut cy = y;
    for (i, (label, detail, on, action)) in rows.iter().enumerate() {
        if i > 0 {
            b.line(x + pad, cy, w - 2.0 * pad, th.border);
        }
        let lh = b.layout(label, Style::Strong, Some(text_w), false).height;
        let dh = if detail.is_empty() {
            0.0
        } else {
            b.layout(detail, Style::Caption, Some(text_w), false).height + 3.0 * s
        };
        let row_h = (lh + dh).max(sh) + 2.0 * 13.0 * s;
        let row = Rect::new(x, cy, w, row_h);
        let act = Action::Invoke(page, *action);
        if f.hover == Some(act) {
            let inset = s.max(1.0).round();
            b.rect(
                Rect::new(
                    row.x + inset,
                    row.y + inset,
                    row.w - 2.0 * inset,
                    row.h - 2.0 * inset,
                ),
                th.hover,
                if rows.len() == 1 { 11.0 * s } else { 0.0 },
            );
        }
        let ty = cy + (row_h - lh - dh) / 2.0;
        b.label(label, Style::Strong, x + pad, ty, Some(text_w), th.text);
        if !detail.is_empty() {
            b.label(
                detail,
                Style::Caption,
                x + pad,
                ty + lh + 3.0 * s,
                Some(text_w),
                th.muted,
            );
        }
        let sx = x + w - pad - sw;
        let sy = cy + (row_h - sh) / 2.0;
        b.rect(
            Rect::new(sx, sy, sw, sh),
            if *on { th.accent } else { th.switch_off },
            sh / 2.0,
        );
        let k = sh - 4.0 * s;
        let kx = if *on {
            sx + sw - 2.0 * s - k
        } else {
            sx + 2.0 * s
        };
        // 滑块柔和微阴影 + 纯白圆形手柄。
        b.rect(
            Rect::new(kx, sy + 2.8 * s, k, k),
            [0.0, 0.0, 0.0, 0.14],
            k / 2.0,
        );
        b.rect(
            Rect::new(kx, sy + 2.0 * s, k, k),
            [1.0, 1.0, 1.0, 1.0],
            k / 2.0,
        );
        b.hit(row, act);
        cy += row_h;
    }
    card.end(b, cy)
}

/// 通知卡片。返回高度。
#[allow(clippy::too_many_arguments)]
fn notice(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    page: PageId,
    tone: Tone,
    title: &str,
    detail: &str,
    code: Option<&str>,
    actions: &[(String, ActionId, bool)],
    x: f32,
    y: f32,
    w: f32,
) -> f32 {
    let s = b.s;
    let th = f.theme;
    let (fg, soft) = tone_colors(&th, tone);
    let pad = 20.0 * s;
    let inner = (w - 2.0 * pad).max(40.0 * s);
    let bg = b.rect(Rect::new(x, y, w, 0.0), soft, 14.0 * s);
    let bar = b.rect(Rect::new(x, y, 4.0 * s, 0.0), fg, 2.0 * s);
    let mut cy = y + pad;
    cy += b.label(title, Style::Title, x + pad, cy, Some(inner), th.text);
    if !detail.is_empty() {
        cy += 6.0 * s;
        cy += b.label(detail, Style::Body, x + pad, cy, Some(inner), th.muted);
    }
    if let Some(code) = code {
        cy += 12.0 * s;
        cy += b.label(code, Style::Code, x + pad, cy, Some(inner), fg);
    }
    if !actions.is_empty() {
        cy += 16.0 * s;
        let buttons: Vec<(&str, Option<Action>, bool)> = actions
            .iter()
            .map(|(l, a, p)| (l.as_str(), Some(Action::Invoke(page, *a)), *p))
            .collect();
        cy += button_row(b, f, &buttons, true, x + pad, cy, inner);
    }
    cy += pad;
    let h = cy - y;
    b.quads[bg].rect.h = h;
    b.quads[bar].rect = Rect::new(x, y + 14.0 * s, 4.0 * s, (h - 28.0 * s).max(0.0));
    h
}

/// 渲染当前页面：标题加声明式内容块。返回内容底部的 y。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Standard,
    Immersive,
    PureFullscreen,
}

fn render_view(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    x: f32,
    y: f32,
    w: f32,
    wide: bool,
    mode: ViewMode,
) -> f32 {
    let immersive = mode != ViewMode::Standard;
    let pure_fullscreen = mode == ViewMode::PureFullscreen;
    let s = b.s;
    let th = f.theme;
    let Some(page) = f.current else {
        return y;
    };
    let gap = if immersive { 8.0 * s } else { 14.0 * s };
    let mut y = y;
    if wide && !immersive {
        let followed_by_tabs = matches!(f.view.blocks.first(), Some(Block::Tabs(_)));
        let title_gap = if followed_by_tabs { 10.0 * s } else { 16.0 * s };
        y += b.label(&page.title, Style::Display, x, y, Some(w), th.text) + title_gap;
    }
    let blocks = &f.view.blocks;
    let mut i = 0;
    while i < blocks.len() {
        match &blocks[i] {
            Block::Section(title) => {
                if i > 0 {
                    y += 8.0 * s;
                }
                y += b.label(title, Style::Label, x, y, Some(w), th.muted) + 8.0 * s;
            }
            Block::Text(text) => {
                y += b.label(text, Style::Muted, x, y, Some(w), th.muted) + gap;
            }
            Block::Button { .. } => {
                // 连续的按钮排成一行。
                let mut row = Vec::new();
                while let Some(Block::Button {
                    label,
                    action,
                    primary,
                    enabled,
                }) = blocks.get(i)
                {
                    row.push((
                        label.as_str(),
                        enabled.then_some(Action::Invoke(page.id, *action)),
                        *primary,
                    ));
                    i += 1;
                }
                y += button_row(b, f, &row, false, x, y, w) + gap;
                continue;
            }
            Block::Toggle { .. } => {
                // 连续的开关放在同一张卡片中。
                let mut rows = Vec::new();
                while let Some(Block::Toggle {
                    label,
                    detail,
                    on,
                    action,
                }) = blocks.get(i)
                {
                    rows.push((label.as_str(), detail.as_str(), *on, *action));
                    i += 1;
                }
                y += toggles(b, f, page.id, &rows, x, y, w) + gap;
                continue;
            }
            Block::Summary { badge: tag, text } => {
                let (bw, bh) = badge(b, &th, tag, x, y);
                let laid = b.layout(
                    text,
                    Style::Body,
                    Some((w - bw - 12.0 * s).max(40.0 * s)),
                    false,
                );
                let th1 = laid.height;
                // 单行时与标签垂直居中；多行时从标签顶部开始，不能向上溢出压住上一行。
                let ty = if th1 <= bh { y + (bh - th1) / 2.0 } else { y };
                b.place(laid, x + bw + 12.0 * s, ty, th.text);
                y += bh.max(th1) + 12.0 * s;
            }
            Block::Field {
                id,
                label,
                value,
                placeholder,
                secret,
                submit,
                button: attached,
                button_primary,
            } => {
                // 保密内容只显示圆点（每个字符一个，最多 32 个）。
                let masked;
                let value = if *secret {
                    masked = "•".repeat(value.chars().count().min(32));
                    masked.as_str()
                } else {
                    value.as_str()
                };
                let mut attached_btns = Vec::new();
                let mut used_w = 0.0_f32;
                if let Some(l) = attached.as_deref() {
                    used_w += button_width(b, l) + 8.0 * s;
                    attached_btns.push((
                        l,
                        submit.map(|a| Action::Invoke(page.id, a)),
                        *button_primary,
                    ));
                }
                let mut next = i + 1;
                // 无标题的“输入框 + 按钮”组合（如首页快速直连）在宽屏下吸收紧随其后的按钮到同一行，
                // 窄屏时保留足够输入宽度（>= 260dp）并自动退回下一行。
                if !attached_btns.is_empty() && label.is_empty() {
                    while let Some(Block::Button {
                        label: bl,
                        action,
                        primary,
                        enabled,
                    }) = blocks.get(next)
                    {
                        let add_w = button_width(b, bl) + 8.0 * s;
                        if w - (used_w + add_w) < 260.0 * s {
                            break;
                        }
                        used_w += add_w;
                        attached_btns.push((
                            bl.as_str(),
                            enabled.then_some(Action::Invoke(page.id, *action)),
                            *primary,
                        ));
                        next += 1;
                    }
                }
                y += field(
                    b,
                    f,
                    page.id,
                    *id,
                    label,
                    value,
                    placeholder,
                    &attached_btns,
                    x,
                    y,
                    w,
                ) + gap;
                i = next;
                continue;
            }
            Block::Tiles(items) => {
                y += tiles(b, f, page.id, items, x, y, w) + gap;
            }
            Block::Notice {
                tone,
                title,
                detail,
                code,
                actions,
            } => {
                y += notice(
                    b,
                    f,
                    page.id,
                    *tone,
                    title,
                    detail,
                    code.as_deref(),
                    actions,
                    x,
                    y,
                    w,
                ) + gap;
            }
            Block::Arrange(view) => {
                y += arrange(b, f, page.id, view, x, y, w) + gap;
            }
            Block::Video(view) => {
                y += video(b, f, page.id, view, Rect::new(x, y, w, 0.0), pure_fullscreen)
                    + if pure_fullscreen { 0.0 } else { gap };
            }
            Block::VideoGrid { tiles, style } => {
                y += video_grid(b, f, page.id, tiles, *style, x, y, w) + gap;
            }
            Block::Tabs(items) => {
                if !pure_fullscreen {
                    y += tabs(b, f, page.id, items, x, y, w) + gap;
                }
            }
            Block::Toolbar { badges, actions } => {
                if !pure_fullscreen {
                    y += toolbar(b, f, page.id, badges, actions, x, y, w) + gap;
                }
            }
            Block::Metrics(cards) => {
                y += metrics(b, f, page.id, cards, x, y, w) + gap;
            }
            Block::ListRows(rows) => {
                y += list_rows(b, f, page.id, rows, x, y, w) + gap;
            }
            Block::Terminal(term) => {
                y += terminal(b, f, page.id, term, x, y, w) + gap;
            }
            Block::Card { title, items } => {
                y += card(b, f, title.as_deref(), items, x, y, w, wide) + gap;
            }
            Block::Empty {
                title,
                detail,
                button: btn,
            } => {
                let card = Card::begin(b, &th, x, y, w);
                let pad = 32.0 * s;
                let inner = (w - 2.0 * pad).max(40.0 * s);
                let mut cy = y + pad;
                device_glyph(
                    b,
                    DeviceKind::Laptop,
                    x + (w - 44.0 * s) / 2.0,
                    cy,
                    th.muted,
                    th.surface,
                );
                cy += 32.0 * s + 16.0 * s;
                let t = b.layout(title, Style::Title, Some(inner), true);
                let t_h = t.height;
                b.place(t, x + pad, cy, th.text);
                cy += t_h + 6.0 * s;
                let d = b.layout(detail, Style::Muted, Some(inner), true);
                let d_h = d.height;
                b.place(d, x + pad, cy, th.muted);
                cy += d_h;
                if let Some((label, action)) = btn {
                    cy += 20.0 * s;
                    let bw = button_width(b, label);
                    let a = action.map(|a| Action::Invoke(page.id, a));
                    let (_, bh) = button(b, f, label, a, true, x + (w - bw) / 2.0, cy);
                    cy += bh;
                }
                y += card.end(b, cy + pad) + gap;
            }
        }
        i += 1;
    }
    y - gap
}

/// 单行输入框，返回高度。
#[allow(clippy::too_many_arguments)]
fn field(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    page: PageId,
    id: FieldId,
    label: &str,
    value: &str,
    placeholder: &str,
    attached: &[(&str, Option<Action>, bool)],
    x: f32,
    y: f32,
    w: f32,
) -> f32 {
    let s = b.s;
    let th = f.theme;
    let focused = f.focus == Some(Focus::Field(page, id));
    let lh = if label.is_empty() {
        0.0
    } else {
        b.label(label, Style::Label, x, y, Some(w), th.muted) + 6.0 * s
    };
    let top = y + lh;
    let total = if attached.is_empty() {
        w.min(720.0 * s)
    } else {
        w
    };
    let btn_gap = 8.0 * s;
    let widths: Vec<f32> = attached.iter().map(|(l, _, _)| button_width(b, l)).collect();
    let bw: f32 = widths.iter().map(|w1| w1 + btn_gap).sum();
    // 手机竖屏/窄屏下若右侧附带按钮过多导致输入框过窄，自动将按钮换行排列到输入框下方，避免右侧裁切。
    let stack_attached = !attached.is_empty() && (total - bw) < 160.0 * s;
    let bx = Rect::new(
        x,
        top,
        if stack_attached {
            total
        } else {
            (total - bw).max(80.0 * s)
        },
        40.0 * s,
    );
    let extra_btns_h = if stack_attached {
        8.0 * s + button_row(b, f, attached, false, x, bx.bottom() + 8.0 * s, total)
    } else {
        let mut rx = bx.right() + btn_gap;
        for ((l, a, primary), w1) in attached.iter().zip(widths) {
            let br = Rect::new(rx, top, w1, bx.h);
            button_at(b, f, l, *a, *primary, false, br);
            rx += w1 + btn_gap;
        }
        0.0
    };
    let t = s.max(1.0).round();
    let border = if focused { th.accent } else { th.border };
    b.rect(bx, border, 10.0 * s);
    let stroke = if focused { 2.0 * t } else { t };
    b.rect(
        Rect::new(
            bx.x + stroke,
            bx.y + stroke,
            bx.w - 2.0 * stroke,
            bx.h - 2.0 * stroke,
        ),
        th.surface,
        10.0 * s - stroke,
    );
    let inner = Rect::new(bx.x + 12.0 * s, bx.y, bx.w - 24.0 * s, bx.h);
    let (shown, color) = if value.is_empty() {
        (placeholder, th.muted)
    } else {
        (value, th.text)
    };
    let laid = if value.is_empty() {
        b.text.single_line(
            shown,
            Style::Body,
            s,
            inner.w - if focused { 6.0 * s } else { 0.0 },
        )
    } else {
        b.layout(shown, Style::Body, None, false)
    };
    let (tw, tht) = (laid.width, laid.height);
    let typed_w = if value.is_empty() { 0.0 } else { tw };
    let caret_x_rel = if !focused || value.is_empty() {
        0.0
    } else if let Some(ci) = f.field_caret {
        let prefix: String = value.chars().take(ci).collect();
        if prefix.is_empty() {
            0.0
        } else {
            b.layout(&prefix, Style::Body, None, false).width
        }
    } else {
        typed_w
    };
    // 内容超出时跟随光标位置平滑滚动。
    let shift = if caret_x_rel + 2.0 * s > inner.w {
        caret_x_rel + 2.0 * s - inner.w
    } else {
        0.0
    };
    let saved = b.clip;
    b.clip = saved.intersect(&inner);
    let placeholder_pad = if focused && value.is_empty() {
        6.0 * s
    } else {
        0.0
    };
    if focused && f.field_select_all && !value.is_empty() {
        let sel_h = (Style::Body.size_px(s) * 1.3).round();
        b.rect(
            Rect::new(
                inner.x - shift,
                bx.y + (bx.h - sel_h) / 2.0,
                typed_w.min(inner.w),
                sel_h,
            ),
            th.selection,
            4.0 * s,
        );
    }
    b.place(
        laid,
        inner.x - shift + placeholder_pad,
        bx.y + (bx.h - tht) / 2.0,
        color,
    );
    if focused && !f.field_select_all {
        let caret_h = (Style::Body.size_px(s) * 1.2).round();
        let caret_x = if value.is_empty() {
            inner.x
        } else {
            inner.x - shift + caret_x_rel + s
        };
        b.rect(
            Rect::new(
                caret_x,
                bx.y + (bx.h - caret_h) / 2.0,
                2.0 * t,
                caret_h,
            ),
            th.accent,
            0.0,
        );
    }
    b.clip = saved;
    b.focus_area(bx, Focus::Field(page, id));
    lh + bx.h + extra_btns_h
}

/// 根据旋转角度与铺满/适应模式计算视频在舞台内的最终矩形与 UV 裁切比例。
fn fit_video_rect(
    stage: Rect,
    width: u32,
    height: u32,
    fit: bool,
    adjust: VideoAdjust,
) -> (Rect, (f32, f32)) {
    let swapped = (adjust.rotation_deg / 90) % 2 == 1;
    let (src_w, src_h) = if swapped {
        (height, width)
    } else {
        (width, height)
    };
    if adjust.fill && src_w > 0 && src_h > 0 {
        let stage_aspect = stage.w / stage.h.max(1.0);
        let vid_aspect = src_w as f32 / src_h as f32;
        let uv_scale = if vid_aspect > stage_aspect {
            ((stage_aspect / vid_aspect).clamp(0.1, 1.0), 1.0)
        } else {
            (1.0, (vid_aspect / stage_aspect).clamp(0.1, 1.0))
        };
        return (stage, uv_scale);
    }
    let aspect = if src_w > 0 && src_h > 0 {
        src_h as f32 / src_w as f32
    } else {
        9.0 / 16.0
    };
    let (mut vw, mut vh) = if !fit && src_w > 0 && src_h > 0 {
        let nat_w = (src_w as f32).min(stage.w);
        (nat_w, nat_w * aspect)
    } else {
        (stage.w, stage.w * aspect)
    };
    if fit && vh > stage.h {
        vh = stage.h;
        vw = vh / aspect;
    }
    let rect = Rect::new(
        (stage.x + (stage.w - vw) / 2.0).round(),
        (stage.y + (stage.h - vh).max(0.0) / 2.0).round(),
        vw.round().max(1.0),
        vh.round().max(1.0),
    );
    (rect, (1.0, 1.0))
}

/// 视频画面：按比例或铺满放进可用区域，支持实时色彩/护眼/锐化/旋转/缩放/环幕属性。返回高度。
fn video(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    page: PageId,
    view: &VideoView,
    area: Rect,
    pure_fullscreen: bool,
) -> f32 {
    let (x, y, w) = (area.x, area.y, area.w);
    let s = b.s;
    let th = f.theme;
    let avail_h = (b.content_bottom - y).max(240.0 * s);
    let stage = Rect::new(x.round(), y.round(), w.round(), avail_h.round());
    let (rect, uv_scale) = fit_video_rect(stage, view.width, view.height, view.fit, view.adjust);
    let stage = if !view.fit && rect.h > stage.h {
        Rect::new(stage.x, stage.y, stage.w, rect.h.round())
    } else {
        stage
    };
    let bg_color = if pure_fullscreen || view.backdrop_dim >= 0.85 {
        [0.0, 0.0, 0.0, 1.0]
    } else if view.backdrop_dim >= 0.3 {
        [0.02, 0.025, 0.04, 1.0]
    } else {
        [0.04, 0.05, 0.08, 1.0]
    };
    if pure_fullscreen {
        b.rect(stage, [0.0, 0.0, 0.0, 1.0], 0.0);
    } else {
        let t = s.max(1.0).round();
        outline(b, stage, 8.0 * s, t, th.border, bg_color);
    }
    if view.width == 0 {
        let placeholder = if view.trackpad_mode {
            "无线触控板已就绪 · 单指滑动移光标 · 轻点左键 · 双指滚轮/右键"
        } else {
            "正在等待画面…"
        };
        let laid = b.layout(placeholder, Style::Muted, Some((rect.w - 32.0 * s).max(120.0 * s)), true);
        let (lw, lh) = (laid.width, laid.height);
        b.place(
            laid,
            rect.x + (rect.w - lw) / 2.0,
            rect.y + (rect.h - lh) / 2.0,
            th.term_fg,
        );
    } else {
        b.images.push(ImageQuad {
            rect,
            clip: b.clip.intersect(&stage),
            surface: view.surface.clone(),
            opaque: true,
            adjust: view.adjust,
            uv_scale,
        });
    }
    b.focus_area(rect, Focus::Video(page));
    let clip = b.clip.intersect(&stage);
    let hide_local_cursor =
        view.width > 0 && view.height > 0 && view.interactive && view.hide_local_cursor;
    b.videos.push(RawVideoArea {
        rect,
        page,
        clip,
        hide_local_cursor,
        trackpad_mode: view.trackpad_mode,
        adjust: view.adjust,
        uv_scale,
    });
    stage.h
}

/// 计算多屏工作区中每个屏幕的位置与尺寸（支持 7 种布局模式并占满可视高度）。
fn compute_grid_rects(
    count: usize,
    layout: GridLayout,
    bounds: Rect,
    gap: f32,
    s: f32,
) -> (Vec<Rect>, f32) {
    if count == 0 {
        return (Vec::new(), 0.0);
    }
    let (x, y, w, avail_h) = (bounds.x, bounds.y, bounds.w, bounds.h);
    let narrow = w < 520.0 * s;
    let effective = match layout {
        GridLayout::Auto => {
            if count == 1 {
                GridLayout::SideBySide
            } else if narrow {
                GridLayout::Stacked
            } else if count == 2 {
                GridLayout::SideBySide
            } else if count == 3 {
                if w >= 860.0 * s {
                    GridLayout::Triptych
                } else {
                    GridLayout::FocusSide
                }
            } else if count == 4 {
                GridLayout::Grid2x2
            } else {
                GridLayout::Grid3x2
            }
        }
        other => other,
    };

    if effective == GridLayout::FocusSide && count >= 2 && w >= 540.0 * s {
        let side_n = count - 1;
        let main_w = ((w - gap) * 0.66).floor().max(180.0 * s);
        let side_w = (w - gap - main_w).floor().max(120.0 * s);
        let total_h = avail_h.max((side_n as f32) * 150.0 * s + gap * (side_n - 1) as f32);
        let side_h = ((total_h - gap * (side_n - 1) as f32) / side_n as f32).floor();
        let mut out = Vec::with_capacity(count);
        out.push(Rect::new(x, y, main_w, total_h));
        for i in 0..side_n {
            out.push(Rect::new(
                x + main_w + gap,
                y + i as f32 * (side_h + gap),
                side_w,
                side_h,
            ));
        }
        return (out, total_h);
    }

    let cols = match effective {
        GridLayout::Stacked => 1,
        GridLayout::SideBySide => 2.min(count),
        GridLayout::Triptych => 3.min(count),
        GridLayout::Grid2x2 => 2.min(count),
        GridLayout::Grid3x2 => 3.min(count),
        GridLayout::FocusSide | GridLayout::Auto => 1,
    };
    let rows = count.div_ceil(cols);
    let cell_w = ((w - gap * (cols.saturating_sub(1)) as f32) / cols as f32)
        .floor()
        .max(100.0 * s);
    let cell_h = if effective == GridLayout::Stacked {
        (cell_w * 9.0 / 16.0)
            .clamp(210.0 * s, (avail_h * 0.72).max(260.0 * s))
            .round()
    } else {
        ((avail_h - gap * (rows.saturating_sub(1)) as f32) / rows as f32)
            .floor()
            .max(190.0 * s)
    };
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let col = idx % cols;
        let row = idx / cols;
        out.push(Rect::new(
            x + col as f32 * (cell_w + gap),
            y + row as f32 * (cell_h + gap),
            cell_w,
            cell_h,
        ));
    }
    let total_h = rows as f32 * cell_h + (rows.saturating_sub(1)) as f32 * gap;
    (out, total_h)
}

/// 多设备/多显示器全景视频工作区：支持 7 种专业布局、最高 6 块实时屏幕与独立 GPU 调校属性。
#[allow(clippy::too_many_arguments)]
fn video_grid(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    page: PageId,
    tiles: &[VideoGridTile],
    style: VideoGridStyle,
    x: f32,
    y: f32,
    w: f32,
) -> f32 {
    if tiles.is_empty() {
        return 0.0;
    }
    let s = b.s;
    let th = f.theme;
    let gap = style.gap.clamp(0.0, 24.0) * s;
    let avail_h = (b.content_bottom - y).max(300.0 * s);
    let (rects, total_h) = compute_grid_rects(
        tiles.len(),
        style.layout,
        Rect::new(x, y, w, avail_h),
        gap,
        s,
    );
    let clip = b.clip;

    let cinema_mode = style.backdrop_dim >= 0.25;
    if cinema_mode {
        let bg = if style.backdrop_dim >= 0.85 {
            [0.0, 0.0, 0.0, 1.0]
        } else {
            [0.02, 0.025, 0.04, 1.0]
        };
        b.rect(Rect::new(x, y, w, total_h), bg, 8.0 * s);
    }

    let header_h = if style.show_headers { 26.0 * s } else { 0.0 };
    let inner_pad = if style.gap <= 1.0 { 0.0 } else { 3.0 * s };
    let radius = if style.gap <= 1.0 { 2.0 * s } else { 7.0 * s };

    for (tile, card_rect) in tiles.iter().zip(rects) {
        let focused = tile.active && f.focus == Some(Focus::Video(page));
        let border_w = if tile.active {
            2.0 * s
        } else {
            s.max(1.0).round()
        };
        let border_color = if focused || tile.active {
            th.accent
        } else if cinema_mode {
            [0.16, 0.19, 0.26, 1.0]
        } else {
            th.border
        };
        let card_bg = if cinema_mode {
            [0.03, 0.04, 0.06, 1.0]
        } else {
            th.surface
        };
        outline(b, card_rect, radius, border_w, border_color, card_bg);

        if style.show_headers {
            let pad_x = 10.0 * s;
            let dot_sz = 6.5 * s;
            let mut tx = card_rect.x + pad_x;
            if tile.active {
                b.rect(
                    Rect::new(
                        tx,
                        card_rect.y + (header_h - dot_sz) / 2.0,
                        dot_sz,
                        dot_sz,
                    ),
                    th.success,
                    dot_sz / 2.0,
                );
                tx += dot_sz + 6.0 * s;
            }
            let title_text = if tile.subtitle.is_empty() {
                tile.title.clone()
            } else {
                format!("{} · {}", tile.title, tile.subtitle)
            };
            let title = b.layout(
                &title_text,
                Style::Small,
                Some((card_rect.right() - tx - pad_x).max(40.0 * s)),
                false,
            );
            let ty = card_rect.y + ((header_h - title.height) / 2.0).max(2.0 * s);
            let title_color = if tile.active {
                th.accent
            } else if cinema_mode {
                [0.78, 0.82, 0.88, 1.0]
            } else {
                th.muted
            };
            b.place(title, tx, ty, title_color);
        }

        let inset = border_w + inner_pad;
        let v_box = Rect::new(
            card_rect.x + inset,
            card_rect.y + header_h.max(inset),
            (card_rect.w - 2.0 * inset).max(16.0),
            (card_rect.h - header_h.max(inset) - inset).max(16.0),
        );
        let stage_bg = if style.backdrop_dim >= 0.85 {
            [0.0, 0.0, 0.0, 1.0]
        } else {
            [0.03, 0.04, 0.07, 1.0]
        };
        b.rect(v_box, stage_bg, if style.gap <= 1.0 { 0.0 } else { 3.0 * s });

        let (img_rect, uv_scale) = fit_video_rect(v_box, tile.width, tile.height, true, tile.adjust);
        let tile_clip = clip.intersect(&v_box);
        if tile.width == 0 {
            let waiting = b.layout("等待画面…", Style::Small, None, false);
            let (lw, lh) = (waiting.width, waiting.height);
            b.place(
                waiting,
                v_box.x + (v_box.w - lw) / 2.0,
                v_box.y + (v_box.h - lh) / 2.0,
                th.term_fg,
            );
        } else {
            b.images.push(ImageQuad {
                rect: img_rect,
                clip: tile_clip,
                surface: tile.surface.clone(),
                opaque: true,
                adjust: tile.adjust,
                uv_scale,
            });
        }

        if tile.active {
            b.focus_area(img_rect, Focus::Video(page));
            let hide_local_cursor =
                tile.width > 0 && tile.height > 0 && tile.interactive && tile.hide_local_cursor;
            b.videos.push(RawVideoArea {
                rect: img_rect,
                page,
                clip: tile_clip,
                hide_local_cursor,
                trackpad_mode: tile.trackpad_mode,
                adjust: tile.adjust,
                uv_scale,
            });
        } else {
            b.hit(card_rect, Action::Invoke(page, tile.select));
        }
    }

    total_h + 2.0 * s
}

/// 屏幕排列工作台：按比例画出全部屏幕，支持当前活动屏高亮、实时光标点与拖拽吸附。返回高度。
fn arrange(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    page: PageId,
    view: &ArrangeView,
    x: f32,
    y: f32,
    w: f32,
) -> f32 {
    let s = b.s;
    let th = f.theme;
    let (bx, by, bw, bh) = view.bounds;
    if bw <= 0.0 || bh <= 0.0 || view.screens.is_empty() {
        return 0.0;
    }
    let pad = 16.0 * s;
    let max_h = 248.0 * s;
    let scale = ((w - 2.0 * pad) / bw as f32).min((max_h - 2.0 * pad) / bh as f32);
    let area_h = (bh as f32 * scale + 2.0 * pad).max(176.0 * s);
    let px = s.max(1.0).round();
    let is_dark = th.bg[0] < 0.5;
    let canvas_bg = if is_dark { th.term_bg } else { th.sidebar };
    let dot_color = if is_dark {
        th.border
    } else {
        [0.64, 0.70, 0.79, 0.60]
    };
    outline(b, Rect::new(x, y, w, area_h), 12.0 * s, px, th.border, canvas_bg);
    // 绘制微妙的对齐点阵背景，强化空间感。
    let grid_step = 24.0 * s;
    let dot_sz = (2.0 * s).max(1.5);
    let mut gx = x + grid_step;
    while gx < x + w - 12.0 * s {
        let mut gy = y + grid_step;
        while gy < y + area_h - 12.0 * s {
            b.rect(Rect::new(gx, gy, dot_sz, dot_sz), dot_color, dot_sz / 2.0);
            gy += grid_step;
        }
        gx += grid_step;
    }
    let ox = x + pad + ((w - 2.0 * pad) - bw as f32 * scale) / 2.0;
    let oy = y + (area_h - bh as f32 * scale) / 2.0;
    let t = s.max(1.0).round();
    for screen in &view.screens {
        let r = Rect::new(
            ox + (screen.x - bx) as f32 * scale,
            oy + (screen.y - by) as f32 * scale,
            screen.width as f32 * scale,
            screen.height as f32 * scale,
        );
        let is_active = view.active_group == Some(screen.group);
        let (fill, border, color) = if is_active {
            (th.accent_soft, th.accent, th.text)
        } else if screen.movable {
            (th.surface, th.muted, th.text)
        } else {
            (th.surface, th.border, th.text)
        };
        let stroke = if is_active { 2.0 * t } else { 1.25 * t };
        let inner = Rect::new(
            r.x + t,
            r.y + t,
            (r.w - 2.0 * t).max(1.0),
            (r.h - 2.0 * t).max(1.0),
        );
        b.rect(
            Rect::new(inner.x, inner.y + 2.0 * s, inner.w, inner.h),
            th.shadow,
            8.0 * s,
        );
        b.rect(inner, border, 8.0 * s);
        b.rect(
            Rect::new(
                inner.x + stroke,
                inner.y + stroke,
                (inner.w - 2.0 * stroke).max(1.0),
                (inner.h - 2.0 * stroke).max(1.0),
            ),
            fill,
            6.0 * s,
        );
        // 活动屏左上角发光绿色状态点。
        if is_active && inner.w > 32.0 * s && inner.h > 24.0 * s {
            let d = 6.5 * s;
            b.rect(
                Rect::new(inner.x + 8.0 * s, inner.y + 8.0 * s, d, d),
                th.success,
                d / 2.0,
            );
        }
        // 在文字下方绘制柔和的实时光标指示点，避免遮挡屏幕名称。
        if let Some((cx, cy)) = view.cursor {
            let px_c = ox + (cx - bx) as f32 * scale;
            let py_c = oy + (cy - by) as f32 * scale;
            if inner.contains(px_c, py_c) {
                let halo = 12.0 * s;
                let dot = 5.0 * s;
                b.rect(
                    Rect::new(px_c - halo / 2.0, py_c - halo / 2.0, halo, halo),
                    [th.success[0], th.success[1], th.success[2], 0.22],
                    halo / 2.0,
                );
                b.rect(
                    Rect::new(px_c - dot / 2.0, py_c - dot / 2.0, dot, dot),
                    [th.success[0], th.success[1], th.success[2], 0.72],
                    dot / 2.0,
                );
            }
        }
        let laid = b.layout(
            &screen.label,
            Style::Strong,
            Some((inner.w - 10.0 * s).max(20.0 * s)),
            true,
        );
        let res = format!("{}×{}", screen.width.round() as u32, screen.height.round() as u32);
        let res_laid = b.layout(
            &res,
            Style::Small,
            Some((inner.w - 10.0 * s).max(20.0 * s)),
            true,
        );
        let total_text_h = laid.height + 2.0 * s + res_laid.height;
        if total_text_h + 12.0 * s < inner.h {
            let top_y = inner.y + (inner.h - total_text_h) / 2.0;
            let lh = laid.height;
            b.place(laid, inner.x + 5.0 * s, top_y, color);
            b.place(res_laid, inner.x + 5.0 * s, top_y + lh + 2.0 * s, th.muted);
        } else if laid.height < inner.h {
            let lh = laid.height;
            b.place(laid, inner.x + 5.0 * s, inner.y + (inner.h - lh) / 2.0, color);
        }
        if screen.movable {
            b.drag_area(r, page, screen.group, scale);
        }
    }
    area_h
}

fn term_color(c: Option<[u8; 3]>, default: Rgba) -> Rgba {
    match c {
        Some([r, g, bl]) => [
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(bl) / 255.0,
            1.0,
        ],
        None => default,
    }
}

/// 终端：按单元格网格绘制，并根据可用空间算出插件应使用的行列数。返回高度。
fn terminal(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    page: PageId,
    term: &TerminalView,
    x: f32,
    y: f32,
    w: f32,
) -> f32 {
    let s = b.s;
    let th = f.theme;
    let (cell_w, cell_h) = b.text.mono_cell(s);
    let pad = 10.0 * s;
    // 占满到内容区底部，至少 6 行。
    let avail_h = (b.content_bottom - y - 2.0 * pad).max(6.0 * cell_h);
    let want_cols = ((w - 2.0 * pad) / cell_w).floor().clamp(20.0, 500.0) as u16;
    let want_rows = (avail_h / cell_h).floor().clamp(6.0, 200.0) as u16;
    b.terminal_size = Some((page, want_cols, want_rows));

    let rows = want_rows.max(term.rows);
    let h = f32::from(rows) * cell_h + 2.0 * pad;
    let area = Rect::new(x, y, w, h);
    let focused = f.focus == Some(Focus::Terminal(page));
    let t = s.max(1.0).round();
    b.rect(area, if focused { th.accent } else { th.border }, 8.0 * s);
    b.rect(
        Rect::new(area.x + t, area.y + t, area.w - 2.0 * t, area.h - 2.0 * t),
        th.term_bg,
        8.0 * s - t,
    );
    let ox = x + pad;
    let oy = y + pad;
    let saved = b.clip;
    // 页面滚动在排版之后统一平移。纵向裁剪必须保留视口坐标，避免滚动后末行消失。
    b.clip = saved.intersect(&Rect::new(ox, saved.y, w - 2.0 * pad, saved.h));
    for (row, runs) in term.lines.iter().enumerate() {
        let ry = oy + row as f32 * cell_h;
        if ry >= b.clip.bottom() + f.scroll.max(0.0) {
            break;
        }
        if ry + cell_h <= b.clip.y {
            continue;
        }
        for run in runs {
            let rx = ox + f32::from(run.col) * cell_w;
            if rx >= b.clip.right() {
                break;
            }
            let rw = f32::from(run.width) * cell_w;
            let mut fg = term_color(run.fg, th.term_fg);
            let mut bg = run.bg.map(|c| term_color(Some(c), th.term_bg));
            if run.inverse {
                let back = bg.unwrap_or(th.term_bg);
                bg = Some(fg);
                fg = back;
            }
            if let Some(bg) = bg {
                b.rect(Rect::new(rx, ry, rw, cell_h), bg, 0.0);
            }
            if run.underline {
                b.rect(Rect::new(rx, ry + cell_h - 2.0 * t, rw, t), fg, 0.0);
            }
            if !run.text.trim().is_empty() {
                let style = if run.bold {
                    Style::MonoBold
                } else {
                    Style::Mono
                };
                let laid = b.layout(&run.text, style, None, false);
                let th1 = laid.height;
                b.place(laid, rx, ry + (cell_h - th1) / 2.0, fg);
            }
        }
    }
    if let Some((row, col)) = term.cursor
        && row < rows
        && col < term.cols.max(1)
    {
        let cx = ox + f32::from(col) * cell_w;
        let cy = oy + f32::from(row) * cell_h;
        if focused {
            b.rect(Rect::new(cx, cy, cell_w, cell_h), th.term_cursor, 0.0);
        } else {
            // 未获得焦点：空心光标。
            b.rect(Rect::new(cx, cy, cell_w, t), th.term_cursor, 0.0);
            b.rect(
                Rect::new(cx, cy + cell_h - t, cell_w, t),
                th.term_cursor,
                0.0,
            );
            b.rect(Rect::new(cx, cy, t, cell_h), th.term_cursor, 0.0);
            b.rect(
                Rect::new(cx + cell_w - t, cy, t, cell_h),
                th.term_cursor,
                0.0,
            );
        }
    }
    b.clip = saved;
    b.focus_area(area, Focus::Terminal(page));
    h
}

/// 卡片，返回高度。
#[allow(clippy::too_many_arguments)]
fn card(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    title: Option<&str>,
    items: &[Item],
    x: f32,
    y: f32,
    w: f32,
    wide: bool,
) -> f32 {
    let s = b.s;
    let th = f.theme;
    let pad = if wide { 18.0 * s } else { 15.0 * s };
    let inner = (w - 2.0 * pad).max(40.0 * s);
    let card = Card::begin(b, &th, x, y, w);
    let mut cy = y + pad;
    if let Some(title) = title {
        cy += b.label(title, Style::Title, x + pad, cy, Some(inner), th.text) + 10.0 * s;
        if !items.is_empty() {
            b.line(x + pad, cy, inner, th.border);
            cy += 11.0 * s;
        }
    }
    let label_w = if wide { 128.0 * s } else { 96.0 * s };
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            b.line(x + pad, cy, inner, th.border);
            cy += 11.0 * s;
        }
        match item {
            Item::Field { label, value } => {
                let value_w = (inner - label_w).max(40.0 * s);
                let lh = b.label(
                    label,
                    Style::Muted,
                    x + pad,
                    cy,
                    Some(label_w - 8.0 * s),
                    th.muted,
                );
                let vh = b.label(
                    value,
                    Style::Body,
                    x + pad + label_w,
                    cy,
                    Some(value_w),
                    th.text,
                );
                cy += lh.max(vh) + 11.0 * s;
            }
            Item::Status {
                title,
                badge: tag,
                detail,
            } => {
                let bw = badge_width(b, tag);
                let name_w = (inner - bw - 12.0 * s).max(40.0 * s);
                let nh = b.label(title, Style::Strong, x + pad, cy, Some(name_w), th.text);
                badge(b, &th, tag, x + w - pad - bw, cy);
                cy += nh + 3.0 * s;
                cy += b.label(detail, Style::Caption, x + pad, cy, Some(inner), th.muted) + 11.0 * s;
            }
            Item::Check {
                badge: tag,
                title,
                detail,
            } => {
                let col = badge_width(b, tag) + 12.0 * s;
                let text_w = (inner - col).max(40.0 * s);
                badge(b, &th, tag, x + pad, cy + s);
                let tx = x + pad + col;
                cy += b.label(title, Style::Strong, tx, cy, Some(text_w), th.text) + 3.0 * s;
                cy += b.label(detail, Style::Caption, tx, cy, Some(text_w), th.muted) + 11.0 * s;
            }
        }
    }
    card.end(b, cy + pad - 11.0 * s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rf_ui_core::{ActionId, PageId};

    const RUN: ActionId = ActionId("run");

    fn pages() -> Vec<PageSpec> {
        ["概览", "设备", "自检"]
            .iter()
            .zip(["a", "b", "c"])
            .enumerate()
            .map(|(i, (title, id))| PageSpec {
                id: PageId(id),
                title: (*title).to_owned(),
                order: i as i32,
                icon: PageIcon::Generic,
            })
            .collect()
    }

    fn long_view() -> View {
        let items = (0..12)
            .map(|i| Item::Check {
                badge: Badge::new("通过", Tone::Positive),
                title: format!("检查 {i}"),
                detail: "说明".repeat(i + 1),
            })
            .collect();
        View::new()
            .text("说明文字")
            .button("运行", RUN, true)
            .summary(Badge::new("全部通过", Tone::Positive), "12/12")
            .card(Some("结果"), items)
            .empty("空", "没有内容", Some(("添加".into(), None)))
    }

    fn frame<'a>(
        pages: &'a [PageSpec],
        current: usize,
        view: &'a View,
        w: f32,
        h: f32,
        scroll: f32,
    ) -> Frame<'a> {
        Frame {
            product: "RustFlows",
            version: "0.0.0",
            pages,
            current: pages.get(current),
            view,
            theme: Theme::LIGHT,
            theme_mode: ThemeMode::System,
            toast: None,
            width: w,
            height: h,
            scale: 1.0,
            scroll,
            hover: None,
            pressed: None,
            focus: None,
            field_caret: None,
            field_select_all: false,
            fullscreen: false,
            float_window: false,
            float_always_on_top: true,
            trackpad_cursor: None,
            fullscreen_drawer: false,
        }
    }

    #[test]
    fn scrolling_a_short_window_reveals_the_last_terminal_line() {
        let mut text = TextEngine::new();
        let pages = pages();
        let mut term = TerminalView { cols: 40, rows: 24, lines: vec![vec![]; 24], cursor: None };
        term.lines[23].push(rf_ui_core::TermRun {
            col: 0, width: 4, text: "last".to_owned(), fg: None, bg: None,
            bold: false, underline: false, inverse: false,
        });
        let view = View::new().terminal(term);
        let before = build(&frame(&pages, 0, &view, 320.0, 290.0, 0.0), &mut text);
        let end = build(&frame(&pages, 0, &view, 320.0, 290.0, 5000.0), &mut text);
        assert_eq!(end.texts.len(), before.texts.len() + 1);
        assert!(end.texts.iter().any(|t| {
            t.laid.buffer.lines.first().is_some_and(|l| l.text() == "last") && t.clip.contains(t.x, t.y)
        }));
    }

    #[test]
    fn long_tabs_keep_labels_and_close_buttons_separate_across_screen_sizes() {
        let mut text = TextEngine::new();
        let pages = pages();
        let close = ActionId("close-tab");
        let view = View::new().tabs(vec![TabItem {
            label: "开发设备非常长的名称🚀-build-user@workstation.local".repeat(3),
            action: RUN,
            active: true,
            close: Some(close),
            badge: Some(Badge::new("内置 PTY", Tone::Positive)),
        }]);
        for (width, scale) in [(280.0, 1.0), (360.0, 2.0), (1024.0, 1.25), (1366.0, 1.0)] {
            let mut f = frame(&pages, 0, &view, width * scale, 740.0 * scale, 0.0);
            f.scale = scale;
            let scene = build(&f, &mut text);
            let hit = |id| {
                scene
                    .hits
                    .iter()
                    .find(|h| h.action == Action::Invoke(pages[0].id, id))
                    .unwrap()
                    .rect
            };
            let body = hit(RUN);
            let button = hit(close);
            assert!(body.right() <= button.x + 0.1 && button.right() <= f.width);
            assert!(scene.texts.iter().any(|t| body.contains(t.x, t.y)));
            for t in &scene.texts {
                if body.contains(t.x, t.y) {
                    assert!(t.x + t.laid.width <= button.x + 0.5);
                }
            }
        }
    }

    #[test]
    fn borderless_float_window_hides_chrome_and_wraps_narrow_hud() {
        let mut text = TextEngine::new();
        let pages = pages();
        let surface = VideoSurface::new();
        {
            let mut g = surface.lock();
            g.width = 1280;
            g.height = 2772;
            g.pixels = vec![255; 1280 * 2772 * 4];
            g.seq = 1;
        }
        let view = View::new()
            .toolbar(
                vec![Badge::new("REDMI · USB", Tone::Positive)],
                vec![
                    ToolbarAction::new("返回", ActionId("nav-back")),
                    ToolbarAction::new("主页", ActionId("nav-home")),
                    ToolbarAction::new("多任务", ActionId("nav-recents")),
                    ToolbarAction::new("防窥", ActionId("privacy")),
                    ToolbarAction::new("浮窗", TOGGLE_FLOAT_WINDOW),
                    ToolbarAction::primary("全屏", TOGGLE_FULLSCREEN),
                    ToolbarAction::danger("断开", ActionId("disconnect")),
                ],
            )
            .video_with_options(surface, true, true)
            .with_video_hide_cursor(false);

        let mut f = frame(&pages, 0, &view, 388.0, 840.0, 0.0);
        f.float_window = true;
        f.fullscreen_drawer = false;
        let clean = build(&f, &mut text);
        assert_eq!(clean.clear, [0.0, 0.0, 0.0, 1.0]);
        assert!(clean.hits.is_empty(), "无边框浮窗未触顶时不应存在常驻按钮");
        assert_eq!(clean.images.len(), 1);
        assert_eq!(clean.images[0].rect, Rect::new(0.0, 0.0, 388.0, 840.0));
        assert!(!clean.video_areas[0].hide_local_cursor, "Android 无光标画面必须保留本机光标");

        f.fullscreen_drawer = true;
        let with_hud = build(&f, &mut text);
        for required in [
            DRAG_WINDOW,
            TOGGLE_FLOAT_PIN,
            TOGGLE_FLOAT_WINDOW,
            TOGGLE_FULLSCREEN,
            ActionId("disconnect"),
        ] {
            assert!(
                with_hud
                    .hits
                    .iter()
                    .any(|h| h.action == Action::Invoke(pages[0].id, required)),
                "窄屏手机浮窗悬浮栏缺少关键操作 {:?}",
                required
            );
        }
    }

    #[test]
    fn pure_fullscreen_hides_chrome_and_shows_drawer_only_on_hover() {
        let mut text = TextEngine::new();
        let pages = pages();
        let surface = VideoSurface::new();
        {
            let mut g = surface.lock();
            g.width = 1920;
            g.height = 1080;
            g.pixels = vec![255; 1920 * 1080 * 4];
            g.seq = 1;
        }
        let view = View::new()
            .toolbar(
                vec![Badge::new("MSI2024 · 直连", Tone::Positive)],
                vec![ToolbarAction::primary("全屏", TOGGLE_FULLSCREEN)],
            )
            .video_with_options(surface, true, true);

        let mut f = frame(&pages, 0, &view, 1920.0, 1080.0, 0.0);
        f.fullscreen = true;
        f.fullscreen_drawer = false;
        let clean = build(&f, &mut text);
        assert_eq!(clean.clear, [0.0, 0.0, 0.0, 1.0]);
        assert!(clean.hits.is_empty(), "纯净全屏未触顶时不应存在顶部工具栏控件");
        assert_eq!(clean.images.len(), 1);
        assert_eq!(clean.images[0].rect, Rect::new(0.0, 0.0, 1920.0, 1080.0));

        f.fullscreen_drawer = true;
        let with_drawer = build(&f, &mut text);
        assert!(
            with_drawer
                .hits
                .iter()
                .any(|h| h.action == Action::Invoke(pages[0].id, TOGGLE_FULLSCREEN)),
            "触顶悬浮胶囊应提供退出全屏按钮"
        );
        assert!(with_drawer.quads.len() > with_drawer.overlay_quad_start);
    }

    #[test]
    fn wide_and_narrow_layouts_expose_all_pages() {
        let mut text = TextEngine::new();
        let pages = pages();
        let view = long_view();
        for (w, h) in [(960.0, 640.0), (390.0, 844.0)] {
            let scene = build(&frame(&pages, 0, &view, w, h, 0.0), &mut text);
            for page in &pages {
                assert!(
                    scene
                        .hits
                        .iter()
                        .any(|hit| hit.action == Action::Select(page.id)),
                    "{w}x{h} 缺少 {:?} 导航",
                    page.id
                );
            }
            for hit in &scene.hits {
                assert!(hit.rect.right() <= w + 0.5 && hit.rect.bottom() <= h + 0.5);
            }
        }
    }

    #[test]
    fn buttons_invoke_on_their_page_and_disabled_buttons_do_not() {
        let mut text = TextEngine::new();
        let pages = pages();
        let view = long_view();
        let scene = build(&frame(&pages, 2, &view, 960.0, 2000.0, 0.0), &mut text);
        let invokes: Vec<_> = scene
            .hits
            .iter()
            .filter_map(|h| match h.action {
                Action::Invoke(p, a) => Some((p, a)),
                Action::Select(_) | Action::ToggleTheme => None,
            })
            .collect();
        assert_eq!(invokes, vec![(PageId("c"), RUN)]);
    }

    #[test]
    fn scroll_is_clamped_and_hidden_buttons_are_not_clickable() {
        let mut text = TextEngine::new();
        let pages = pages();
        let view = long_view();
        let scene = build(&frame(&pages, 2, &view, 390.0, 400.0, 1.0e6), &mut text);
        assert!(scene.max_scroll > 0.0);
        assert_eq!(scene.scroll, scene.max_scroll);
        // 滚到底部时“运行”按钮已移出可视区域。
        assert!(
            !scene
                .hits
                .iter()
                .any(|h| matches!(h.action, Action::Invoke(..)))
        );
        let top = build(&frame(&pages, 2, &view, 390.0, 400.0, 0.0), &mut text);
        assert!(
            top.hits
                .iter()
                .any(|h| matches!(h.action, Action::Invoke(..)))
        );
    }

    #[test]
    fn video_area_normalize_respects_zoom_pan_and_rotation() {
        let mut area = VideoArea {
            rect: Rect::new(0.0, 0.0, 200.0, 100.0),
            visible: Rect::new(0.0, 0.0, 200.0, 100.0),
            page: PageId("desktop"),
            hide_local_cursor: true,
            trackpad_mode: false,
            adjust: VideoAdjust {
                zoom: 2.0,
                pan_x: 0.1,
                pan_y: 0.0,
                ..VideoAdjust::default()
            },
            uv_scale: (1.0, 1.0),
        };
        let (x, y) = area.normalize(100.0, 50.0);
        assert!((x - 0.6).abs() < 1e-4 && (y - 0.5).abs() < 1e-4);

        area.adjust.zoom = 1.0;
        area.adjust.pan_x = 0.0;
        area.adjust.rotation_deg = 90;
        // 顺时针 90° 后，屏幕右上角 (200, 0) 对应原图左上角 (0, 0)。
        let (rx, ry) = area.normalize(200.0, 0.0);
        assert!(rx.abs() < 1e-4 && ry.abs() < 1e-4);
    }

    #[test]
    fn multi_screen_grid_layouts_fill_height_without_clamp() {
        let mut text = TextEngine::new();
        let pages = pages();
        let make_tile = |i: usize| {
            let surf = VideoSurface::new();
            {
                let mut b = surf.lock();
                b.width = 1920;
                b.height = 1080;
                b.pixels = vec![0; 1920 * 1080 * 4];
                b.seq = 1;
            }
            VideoGridTile::new(format!("PC-{i}"), "直连", surf, i == 0, RUN)
        };
        let tiles = vec![make_tile(0), make_tile(1), make_tile(2)];
        let style = VideoGridStyle {
            layout: GridLayout::FocusSide,
            gap: 8.0,
            show_headers: true,
            backdrop_dim: 0.65,
        };
        let view = View::new().video_grid_styled(tiles, style);
        let scene = build(&frame(&pages, 0, &view, 1440.0, 860.0, 0.0), &mut text);
        // 主副焦点：render_view 在侧栏之前绘制，scene.images[0] 为左主屏，宽度约 66% 且高度突破旧 320px 上限（> 450px）。
        let main_img = &scene.images[0];
        let side_img = &scene.images[1];
        assert!(
            main_img.rect.h > 450.0,
            "主屏高度应充分利用画布：{}",
            main_img.rect.h
        );
        assert!(
            main_img.rect.w > side_img.rect.w,
            "主副焦点主屏应宽于副屏：main={} side={}",
            main_img.rect.w,
            side_img.rect.w
        );
    }
}
