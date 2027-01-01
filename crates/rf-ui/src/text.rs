//! 文字排版。所有尺寸为物理像素。

use std::collections::HashMap;
use std::sync::Arc;

use glyphon::cosmic_text::{Align, Ellipsize, EllipsizeHeightLimit, Wrap};
use glyphon::{Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Weight};

/// 排版缓存最大条目数：控制常驻内存上限，同时覆盖一整页所有文本与重绘热点。
const MAX_LAYOUT_CACHE: usize = 512;

/// 文字样式（逻辑像素字号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Style {
    /// 顶栏产品名。
    Brand,
    /// 卡片标题。
    Title,
    /// 正文。
    Body,
    /// 加粗正文。
    Strong,
    /// 次要文字。
    Muted,
    /// 小号文字（标记）。
    Small,
    /// 按钮。
    Button,
    /// 页面大标题。
    Display,
    /// 小节标签。
    Label,
    /// 说明性小字。
    Caption,
    /// 大号代码（验证码）。
    Code,
    /// 终端等宽文字。
    Mono,
    /// 终端等宽粗体。
    MonoBold,
}

impl Style {
    /// 物理像素字号。
    pub(crate) fn size_px(self, scale: f32) -> f32 {
        self.size() * scale
    }

    fn size(self) -> f32 {
        match self {
            Style::Brand => 15.5,
            Style::Display => 23.0,
            Style::Label => 12.5,
            Style::Caption => 12.0,
            Style::Code => 28.0,
            Style::Title => 15.5,
            Style::Body | Style::Strong => 14.0,
            Style::Button => 13.5,
            Style::Muted => 13.5,
            Style::Small => 12.0,
            Style::Mono | Style::MonoBold => 13.0,
        }
    }

    fn weight(self) -> Weight {
        match self {
            Style::Brand | Style::Display => Weight::BOLD,
            Style::Title | Style::Strong | Style::Button | Style::Small | Style::Label => {
                Weight::SEMIBOLD
            }
            Style::Code => Weight::SEMIBOLD,
            Style::Body | Style::Muted | Style::Mono | Style::Caption => Weight::NORMAL,
            Style::MonoBold => Weight::BOLD,
        }
    }
}

/// 排好版的一段文字（内部共享 `Arc<Buffer>`，供跨帧排版缓存零拷贝复用）。
#[derive(Debug, Clone)]
pub(crate) struct Laid {
    pub(crate) buffer: Arc<Buffer>,
    pub(crate) width: f32,
    pub(crate) height: f32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LayoutKey {
    style: Style,
    single_line: bool,
    max_w_tenth: Option<u32>,
    center: bool,
}

/// 字体与排版引擎。创建时加载系统字体，开销较大，整个程序只创建一次。
#[derive(Debug)]
pub(crate) struct TextEngine {
    pub(crate) fonts: FontSystem,
    family: Option<String>,
    mono_family: Option<String>,
    /// 缓存的等宽单元格宽度：(缩放 × 1000, 宽度)。
    mono_cell: Option<(u32, f32)>,
    /// 有界文本排版缓存：消除同帧「测量+绘制」重复排版与跨帧重绘时的 CPU 开销。
    cache: HashMap<LayoutKey, HashMap<String, Laid>>,
    cache_len: usize,
    cache_scale: u32,
}

/// 各平台优先使用的等宽字体。中文等字符由排版引擎回退到系统中文字体。
const MONO_FAMILIES: &[&str] = &[
    "Menlo",
    "SF Mono",
    "Monaco",
    "Cascadia Mono",
    "Consolas",
    "DejaVu Sans Mono",
    "Noto Sans Mono",
    "Liberation Mono",
    "Droid Sans Mono",
    "Roboto Mono",
    "Courier New",
];

/// 各平台优先使用的中文字体（均包含拉丁字母）。找不到时回退到无衬线默认字体。
const PREFERRED_FAMILIES: &[&str] = &[
    "PingFang SC",
    "Hiragino Sans GB",
    "Microsoft YaHei UI",
    "Microsoft YaHei",
    "微软雅黑 UI",
    "微软雅黑",
    "SimHei",
    "黑体",
    "MiSans",
    "HarmonyOS Sans SC",
    "Noto Sans CJK SC",
    "Noto Sans SC",
    "Source Han Sans SC",
    "Noto Sans CJK JP",
    "WenQuanYi Micro Hei",
    "Droid Sans Fallback",
    "STHeiti",
    "Roboto",
    "Segoe UI",
];

impl TextEngine {
    pub(crate) fn new() -> Self {
        #[cfg_attr(not(any(target_os = "android", target_os = "ios")), allow(unused_mut))]
        let mut fonts = FontSystem::new();
        // fontdb 只自动加载 Windows、macOS 和桌面 Linux 的系统字体。
        #[cfg(target_os = "android")]
        for dir in ["/system/fonts", "/product/fonts", "/system_ext/fonts"] {
            if std::path::Path::new(dir).is_dir() {
                fonts.db_mut().load_fonts_dir(dir);
            }
        }
        #[cfg(target_os = "ios")]
        fonts.db_mut().load_fonts_dir("/System/Library/Fonts");
        let find = |names: &[&str]| {
            names
                .iter()
                .find(|name| {
                    fonts
                        .db()
                        .faces()
                        .any(|f| f.families.iter().any(|(n, _)| n == *name))
                })
                .map(|s| (*s).to_owned())
        };
        let family = find(PREFERRED_FAMILIES);
        let mono_family = find(MONO_FAMILIES);
        Self {
            fonts,
            family,
            mono_family,
            mono_cell: None,
            cache: HashMap::new(),
            cache_scale: 0,
            cache_len: 0,
        }
    }

    /// 当前使用的字体族。
    pub(crate) fn family(&self) -> &str {
        self.family.as_deref().unwrap_or("sans-serif")
    }

    /// 终端单元格尺寸（宽、高，物理像素）。
    pub(crate) fn mono_cell(&mut self, scale: f32) -> (f32, f32) {
        let key = (scale * 1000.0).round() as u32;
        let width = match self.mono_cell {
            Some((k, w)) if k == key => w,
            _ => {
                // 用 10 个字符取平均，减少取整误差。
                let w = self
                    .layout("MMMMMMMMMM", Style::Mono, scale, None, false)
                    .width
                    / 10.0;
                self.mono_cell = Some((key, w));
                w
            }
        };
        (width, (Style::Mono.size() * scale * 1.3).ceil())
    }

    /// 排版。`max_width` 为 None 时不换行。短文本自动命中排版缓存。
    pub(crate) fn layout(
        &mut self,
        text: &str,
        style: Style,
        scale: f32,
        max_width: Option<f32>,
        center: bool,
    ) -> Laid {
        self.cached(text, style, scale, max_width, center, false)
    }

    /// 受限宽度的单行标签。使用字体引擎的省略号处理宽字符和组合字符。
    pub(crate) fn single_line(&mut self, text: &str, style: Style, scale: f32, width: f32) -> Laid {
        self.cached(
            text.lines().next().unwrap_or(""),
            style,
            scale,
            Some(width.max(1.0)),
            false,
            true,
        )
    }

    fn cached(
        &mut self,
        text: &str,
        style: Style,
        scale: f32,
        max_width: Option<f32>,
        center: bool,
        single_line: bool,
    ) -> Laid {
        let scale_milli = (scale * 1000.0).round().max(1.0) as u32;
        if self.cache_scale != scale_milli {
            self.cache.clear();
            self.cache_len = 0;
            self.cache_scale = scale_milli;
        }
        let key = LayoutKey {
            style,
            max_w_tenth: max_width.map(|w| (w * 10.0).round().max(0.0) as u32),
            center,
            single_line,
        };
        let cacheable = text.len() <= 512;
        // 最常见的命中路径直接用 &str 查询，避免每次测量或绘制都分配字符串。
        if cacheable && let Some(hit) = self.cache.get(&key).and_then(|group| group.get(text)) {
            return hit.clone();
        }
        let laid = self.layout_uncached(text, style, scale, max_width, center, single_line);
        if cacheable {
            if self.cache_len >= MAX_LAYOUT_CACHE {
                self.cache.clear();
                self.cache_len = 0;
            }
            self.cache
                .entry(key)
                .or_default()
                .insert(text.to_owned(), laid.clone());
            self.cache_len += 1;
        }
        laid
    }

    fn layout_uncached(
        &mut self,
        text: &str,
        style: Style,
        scale: f32,
        max_width: Option<f32>,
        center: bool,
        single_line: bool,
    ) -> Laid {
        let size = style.size() * scale;
        let mono = matches!(style, Style::Mono | Style::MonoBold | Style::Code);
        let line_height = if mono { size * 1.3 } else { size * 1.45 };
        let mut buffer = Buffer::new(&mut self.fonts, Metrics::new(size, line_height.ceil()));
        buffer.set_wrap(if mono { Wrap::None } else { Wrap::WordOrGlyph });
        if single_line {
            buffer.set_ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)));
        }
        buffer.set_size(max_width, None);
        let family = match (mono, &self.family, &self.mono_family) {
            (true, _, Some(name)) => Family::Name(name),
            (true, _, None) => Family::Monospace,
            (false, Some(name), _) => Family::Name(name),
            (false, None, _) => Family::SansSerif,
        };
        let attrs = Attrs::new().family(family).weight(style.weight());
        let align = if center { Some(Align::Center) } else { None };
        buffer.set_text(text, &attrs, Shaping::Advanced, align);
        buffer.shape_until_scroll(&mut self.fonts, false);
        let (mut width, mut height) = (0.0f32, 0.0f32);
        for run in buffer.layout_runs() {
            width = width.max(run.line_w);
            height = height.max(run.line_top + run.line_height);
        }
        Laid {
            buffer: Arc::new(buffer),
            width,
            height,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_line_layout_cache_separates_wrapping_and_respects_scale() {
        let mut engine = TextEngine::new();
        let text = "Long terminal name 开发设备".repeat(3);
        let one = engine.single_line(&text, Style::Body, 1.0, 90.0);
        let again = engine.single_line(&text, Style::Body, 1.0, 90.0);
        assert!(Arc::ptr_eq(&one.buffer, &again.buffer));
        assert!(one.width <= 90.5 && one.height <= 21.0);
        let wrapped = engine.layout(&text, Style::Body, 1.0, Some(90.0), false);
        assert!(wrapped.height > one.height);
        assert_eq!(engine.cache_len, 2);
        let zoom = engine.single_line(&text, Style::Body, 1.25, 90.0);
        assert!(!Arc::ptr_eq(&zoom.buffer, &one.buffer));
        assert_eq!(engine.cache_len, 1);
    }
}
