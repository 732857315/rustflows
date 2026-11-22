//! 场景构建：把页面列表和当前页面的声明式内容布局成矩形、文字和可点击区域。
//! 所有坐标为物理像素。
//!
//! 本模块只认识通用积木（文字、按钮、摘要、卡片、空状态），不包含任何业务页面；
//! 页面内容全部来自插件宿主。同一套布局适配所有平台：逻辑宽度不小于
//! [`WIDE_BREAKPOINT`] 时用左侧导航，否则（手机竖屏等）用底部标签栏。

use rf_ui_core::{
    Action, ArrangeView, Badge, Block, FieldId, Item, PageId, PageSpec, TerminalView, Tone, View,
};

use crate::text::{Laid, Style, TextEngine};
use crate::theme::{Rgba, Theme};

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
}

/// 页面默认焦点：优先终端，其次第一个输入框。
pub(crate) fn default_focus(page: PageId, view: &View) -> Option<Focus> {
    let mut first_field = None;
    for b in &view.blocks {
        match b {
            Block::Terminal(_) => return Some(Focus::Terminal(page)),
            Block::Field { id, .. } if first_field.is_none() => {
                first_field = Some(Focus::Field(page, *id));
            }
            _ => {}
        }
    }
    first_field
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

/// 一帧的绘制内容。
#[derive(Debug)]
pub(crate) struct Scene {
    pub(crate) clear: Rgba,
    pub(crate) quads: Vec<Quad>,
    pub(crate) texts: Vec<TextItem>,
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
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) scale: f32,
    pub(crate) scroll: f32,
    pub(crate) hover: Option<Action>,
    pub(crate) pressed: Option<Action>,
    pub(crate) focus: Option<Focus>,
}

struct Builder<'a> {
    quads: Vec<Quad>,
    texts: Vec<TextItem>,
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
        let border = b.rect(Rect::new(x, y, w, 0.0), theme.border, r);
        let fill = b.rect(
            Rect::new(x + t, y + t, w - 2.0 * t, 0.0),
            theme.surface,
            r - t,
        );
        Card {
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
    let top_h = (56.0 * s).round();
    let nav_w = if wide { (216.0 * s).round() } else { 0.0 };
    let tab_h = if wide { 0.0 } else { (64.0 * s).round() };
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
        hits: Vec::new(),
        text,
        s,
        clip: content,
        terminal_size: None,
        content_bottom: 0.0,
    };

    // 内容先按滚动 0 排版，算出总高度后再整体平移。
    let pad = if wide { 32.0 * s } else { 16.0 * s };
    let col_w = (content.w - 2.0 * pad).min(760.0 * s).max(0.0);
    let col_x = content.x + pad;
    let start = (b.quads.len(), b.texts.len(), b.hits.len());
    let y0 = content.y + pad;
    b.content_bottom = content.bottom() - pad;
    let end_y = render_view(&mut b, f, col_x, y0, col_w, wide);
    let total = end_y + pad - content.y;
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

    // 外框：顶栏与导航，画在内容之后，不受滚动影响。
    b.clip = full;
    b.rect(Rect::new(0.0, 0.0, w, top_h), th.surface, 0.0);
    b.line(0.0, top_h - s.max(1.0).round(), w, th.border);
    let mark = 28.0 * s;
    let mark_x = if wide { 20.0 * s } else { 16.0 * s };
    let mark_y = (top_h - mark) / 2.0;
    b.rect(Rect::new(mark_x, mark_y, mark, mark), th.accent, 7.0 * s);
    let rf = b.layout("RF", Style::Small, None, false);
    let (rw, rh) = (rf.width, rf.height);
    b.place(
        rf,
        mark_x + (mark - rw) / 2.0,
        mark_y + (mark - rh) / 2.0,
        th.on_accent,
    );
    let brand = b.layout(f.product, Style::Brand, None, false);
    let bh = brand.height;
    b.place(brand, mark_x + mark + 12.0 * s, (top_h - bh) / 2.0, th.text);
    let ver = b.layout(f.version, Style::Muted, None, false);
    let (vw, vh) = (ver.width, ver.height);
    b.place(ver, w - vw - mark_x, (top_h - vh) / 2.0, th.muted);

    if wide {
        b.rect(Rect::new(0.0, top_h, nav_w, h - top_h), th.surface, 0.0);
        b.rect(
            Rect::new(
                nav_w - s.max(1.0).round(),
                top_h,
                s.max(1.0).round(),
                h - top_h,
            ),
            th.border,
            0.0,
        );
        for (i, page) in f.pages.iter().enumerate() {
            let item = Rect::new(
                12.0 * s,
                top_h + 12.0 * s + i as f32 * 44.0 * s,
                nav_w - 24.0 * s,
                40.0 * s,
            );
            let action = Action::Select(page.id);
            let selected = f.current.is_some_and(|c| c.id == page.id);
            if selected {
                b.rect(item, th.accent_soft, 8.0 * s);
            } else if f.hover == Some(action) {
                b.rect(item, th.hover, 8.0 * s);
            }
            let laid = b.layout(&page.title, Style::Strong, None, false);
            let lh = laid.height;
            let color = if selected { th.accent } else { th.text };
            b.place(laid, item.x + 14.0 * s, item.y + (item.h - lh) / 2.0, color);
            b.hit(item, action);
        }
    } else {
        let bar = Rect::new(0.0, h - tab_h, w, tab_h);
        b.rect(bar, th.surface, 0.0);
        b.line(0.0, bar.y, w, th.border);
        let tab_w = w / f.pages.len().max(1) as f32;
        for (i, page) in f.pages.iter().enumerate() {
            let item = Rect::new(i as f32 * tab_w, bar.y, tab_w, tab_h);
            let action = Action::Select(page.id);
            let selected = f.current.is_some_and(|c| c.id == page.id);
            if !selected && f.hover == Some(action) {
                b.rect(item, th.hover, 0.0);
            }
            let laid = b.layout(&page.title, Style::Strong, None, false);
            let (lw, lh) = (laid.width, laid.height);
            let color = if selected { th.accent } else { th.muted };
            let ly = item.y + (item.h - lh) / 2.0 - 2.0 * s;
            b.place(laid, item.x + (tab_w - lw) / 2.0, ly, color);
            if selected {
                let iw = 24.0 * s;
                b.rect(
                    Rect::new(item.x + (tab_w - iw) / 2.0, ly + lh + 4.0 * s, iw, 3.0 * s),
                    th.accent,
                    1.5 * s,
                );
            }
            b.hit(item, action);
        }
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
    Scene {
        clear: th.bg,
        quads: b.quads,
        texts: b.texts,
        hits,
        focus_areas,
        drag_areas,
        terminal_size: b.terminal_size,
        scroll,
        max_scroll,
    }
}

fn tone_colors(th: &Theme, tone: Tone) -> (Rgba, Rgba) {
    match tone {
        Tone::Positive => (th.success, th.success_soft),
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

/// 按钮，返回高度。`action` 为 None 时显示为不可用且不注册点击区域。
fn button(
    b: &mut Builder<'_>,
    f: &Frame<'_>,
    label: &str,
    action: Option<Action>,
    primary: bool,
    x: f32,
    y: f32,
) -> (f32, f32) {
    let s = b.s;
    let th = f.theme;
    let laid = b.layout(label, Style::Button, None, false);
    let (lw, lh) = (laid.width, laid.height);
    let rect = Rect::new(x, y, lw + 40.0 * s, 40.0 * s);
    let hovered = action.is_some() && f.hover == action;
    let pressed = action.is_some() && f.pressed == action;
    let (bg, fg) = match (action.is_some(), primary) {
        (false, _) => (th.neutral_soft, th.muted),
        (true, true) if pressed => (th.accent_pressed, th.on_accent),
        (true, true) if hovered => (th.accent_hover, th.on_accent),
        (true, true) => (th.accent, th.on_accent),
        (true, false) if hovered || pressed => (th.border, th.text),
        (true, false) => (th.neutral_soft, th.text),
    };
    b.rect(rect, bg, 8.0 * s);
    b.place(laid, rect.x + 20.0 * s, rect.y + (rect.h - lh) / 2.0, fg);
    if let Some(a) = action {
        b.hit(rect, a);
    }
    (rect.w, rect.h)
}

/// 渲染当前页面：标题加声明式内容块。返回内容底部的 y。
fn render_view(b: &mut Builder<'_>, f: &Frame<'_>, x: f32, y: f32, w: f32, wide: bool) -> f32 {
    let s = b.s;
    let th = f.theme;
    let Some(page) = f.current else {
        return y;
    };
    let gap = 16.0 * s;
    let mut y = y + b.label(&page.title, Style::Heading, x, y, Some(w), th.text) + gap;
    for block in &f.view.blocks {
        match block {
            Block::Section(title) => {
                y += 8.0 * s;
                y += b.label(title, Style::Title, x, y, Some(w), th.text) + 10.0 * s;
            }
            Block::Text(text) => {
                y += b.label(text, Style::Muted, x, y, Some(w), th.muted) + gap;
            }
            Block::Button {
                label,
                action,
                primary,
                enabled,
            } => {
                let a = enabled.then_some(Action::Invoke(page.id, *action));
                let (_, bh) = button(b, f, label, a, *primary, x, y);
                y += bh + gap;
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
                ..
            } => {
                // 保密内容只显示圆点（每个字符一个，最多 32 个）。
                let masked;
                let value = if *secret {
                    masked = "•".repeat(value.chars().count().min(32));
                    masked.as_str()
                } else {
                    value.as_str()
                };
                y += field(b, f, page.id, *id, label, value, placeholder, x, y, w) + gap;
            }
            Block::Arrange(view) => {
                y += arrange(b, f, page.id, view, x, y, w) + gap;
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
                let pad = 28.0 * s;
                let inner = (w - 2.0 * pad).max(40.0 * s);
                let mut cy = y + pad;
                let t = b.layout(title, Style::Title, Some(inner), true);
                let t_h = t.height;
                b.place(t, x + pad, cy, th.text);
                cy += t_h + 8.0 * s;
                let d = b.layout(detail, Style::Muted, Some(inner), true);
                let d_h = d.height;
                b.place(d, x + pad, cy, th.muted);
                cy += d_h;
                if let Some((label, action)) = btn {
                    cy += 20.0 * s;
                    let probe = b.layout(label, Style::Button, None, false);
                    let bw = probe.width + 40.0 * s;
                    let a = action.map(|a| Action::Invoke(page.id, a));
                    let (_, bh) = button(b, f, label, a, true, x + (w - bw) / 2.0, cy);
                    cy += bh;
                }
                y += card.end(b, cy + pad) + gap;
            }
        }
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
    x: f32,
    y: f32,
    w: f32,
) -> f32 {
    let s = b.s;
    let th = f.theme;
    let focused = f.focus == Some(Focus::Field(page, id));
    let lh = b.label(label, Style::Small, x, y, Some(w), th.muted);
    let top = y + lh + 6.0 * s;
    let bx = Rect::new(x, top, w.min(520.0 * s), 40.0 * s);
    let t = s.max(1.0).round();
    let border = if focused { th.accent } else { th.border };
    b.rect(bx, border, 8.0 * s);
    let stroke = if focused { 2.0 * t } else { t };
    b.rect(
        Rect::new(
            bx.x + stroke,
            bx.y + stroke,
            bx.w - 2.0 * stroke,
            bx.h - 2.0 * stroke,
        ),
        th.surface,
        8.0 * s - stroke,
    );
    let inner = Rect::new(bx.x + 12.0 * s, bx.y, bx.w - 24.0 * s, bx.h);
    let (shown, color) = if value.is_empty() {
        (placeholder, th.muted)
    } else {
        (value, th.text)
    };
    let laid = b.layout(shown, Style::Body, None, false);
    let (tw, tht) = (laid.width, laid.height);
    let typed_w = if value.is_empty() { 0.0 } else { tw };
    // 内容超出时显示末尾。
    let shift = (typed_w + 2.0 * s - inner.w).max(0.0);
    let saved = b.clip;
    b.clip = saved.intersect(&inner);
    b.place(laid, inner.x - shift, bx.y + (bx.h - tht) / 2.0, color);
    if focused {
        let caret_h = (Style::Body.size_px(s) * 1.2).round();
        b.rect(
            Rect::new(
                inner.x - shift + typed_w + s,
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
    lh + 6.0 * s + bx.h
}

/// 屏幕排列：按比例画出全部屏幕，可拖动的组注册拖动区域。返回高度。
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
    let pad = 14.0 * s;
    let max_h = 300.0 * s;
    let scale = ((w - 2.0 * pad) / bw as f32).min((max_h - 2.0 * pad) / bh as f32);
    let area_h = bh as f32 * scale + 2.0 * pad;
    b.rect(Rect::new(x, y, w, area_h), th.neutral_soft, 10.0 * s);
    let ox = x + pad + ((w - 2.0 * pad) - bw as f32 * scale) / 2.0;
    let oy = y + pad;
    let t = s.max(1.0).round();
    for screen in &view.screens {
        let r = Rect::new(
            ox + (screen.x - bx) as f32 * scale,
            oy + (screen.y - by) as f32 * scale,
            screen.width as f32 * scale,
            screen.height as f32 * scale,
        );
        let (fill, border, color) = if screen.movable {
            (th.accent_soft, th.accent, th.accent)
        } else {
            (th.surface, th.border, th.text)
        };
        // 相邻屏幕之间留一条细缝，便于分辨。
        let inner = Rect::new(
            r.x + t,
            r.y + t,
            (r.w - 2.0 * t).max(1.0),
            (r.h - 2.0 * t).max(1.0),
        );
        b.rect(inner, border, 5.0 * s);
        b.rect(
            Rect::new(
                inner.x + 2.0 * t,
                inner.y + 2.0 * t,
                (inner.w - 4.0 * t).max(1.0),
                (inner.h - 4.0 * t).max(1.0),
            ),
            fill,
            4.0 * s,
        );
        let laid = b.layout(
            &screen.label,
            Style::Small,
            Some(inner.w.max(20.0 * s)),
            true,
        );
        let lh = laid.height;
        if lh < inner.h {
            b.place(laid, inner.x, inner.y + (inner.h - lh) / 2.0, color);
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
    b.clip = saved.intersect(&Rect::new(ox, oy, w - 2.0 * pad, f32::from(rows) * cell_h));
    for (row, runs) in term.lines.iter().enumerate() {
        let ry = oy + row as f32 * cell_h;
        for run in runs {
            let rx = ox + f32::from(run.col) * cell_w;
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
    let pad = if wide { 20.0 * s } else { 16.0 * s };
    let inner = (w - 2.0 * pad).max(40.0 * s);
    let card = Card::begin(b, &th, x, y, w);
    let mut cy = y + pad;
    if let Some(title) = title {
        cy += b.label(title, Style::Title, x + pad, cy, Some(inner), th.text) + 12.0 * s;
    }
    let label_w = if wide { 140.0 * s } else { 104.0 * s };
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            b.line(x + pad, cy, inner, th.border);
            cy += 12.0 * s;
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
                cy += lh.max(vh) + 12.0 * s;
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
                cy += nh + 2.0 * s;
                cy += b.label(detail, Style::Muted, x + pad, cy, Some(inner), th.muted) + 12.0 * s;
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
                cy += b.label(title, Style::Strong, tx, cy, Some(text_w), th.text) + 2.0 * s;
                cy += b.label(detail, Style::Muted, tx, cy, Some(text_w), th.muted) + 12.0 * s;
            }
        }
    }
    card.end(b, cy + pad - 12.0 * s)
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
            width: w,
            height: h,
            scale: 1.0,
            scroll,
            hover: None,
            pressed: None,
            focus: None,
        }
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
                Action::Select(_) => None,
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
}
