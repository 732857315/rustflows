//! 与 UI 框架无关的界面模型（README §4.1）。
//!
//! 页面内容由宿主和插件用声明式的 [`View`] 描述（文字、按钮、卡片、状态项等通用积木），
//! 统一 UI（`rf-ui`）只负责把这些积木画出来并把输入转换成 [`Action`]。
//! 因此插件不依赖任何 UI 框架，同一个插件的页面在所有平台上外观一致。

/// 页面标识，由宿主或插件定义，全局唯一。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PageId(pub &'static str);

/// 页面内操作的标识，在所属页面内唯一。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ActionId(pub &'static str);

/// 页面内输入框的标识，在所属页面内唯一。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FieldId(pub &'static str);

/// 插件有新内容要显示时调用，唤醒界面重绘。可以从任意线程调用。
pub type Waker = std::sync::Arc<dyn Fn() + Send + Sync>;

/// 终端中一段相同样式的文字。颜色为 sRGB；`None` 表示使用界面主题的默认颜色。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermRun {
    /// 起始列。
    pub col: u16,
    /// 占用的列数（双宽字符计 2）。
    pub width: u16,
    /// 文字。
    pub text: String,
    /// 前景色。
    pub fg: Option<[u8; 3]>,
    /// 背景色。
    pub bg: Option<[u8; 3]>,
    /// 粗体。
    pub bold: bool,
    /// 下划线。
    pub underline: bool,
    /// 反显：前景与背景互换（对默认色使用界面主题的颜色）。
    pub inverse: bool,
}

/// 终端屏幕快照。界面按单元格网格绘制，每个 [`TermRun`] 从自己的起始列对齐。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalView {
    /// 列数。
    pub cols: u16,
    /// 行数。
    pub rows: u16,
    /// 每行的文字段，按列排序，不重叠。
    pub lines: Vec<Vec<TermRun>>,
    /// 光标位置（行、列）；隐藏时为 None。
    pub cursor: Option<(u16, u16)>,
}

/// 排列视图中的一块屏幕（统一桌面坐标，逻辑点）。
#[derive(Debug, Clone, PartialEq)]
pub struct ArrangeScreen {
    /// 显示的名称。
    pub label: String,
    /// 左上角 x。
    pub x: f64,
    /// 左上角 y。
    pub y: f64,
    /// 宽。
    pub width: f64,
    /// 高。
    pub height: f64,
    /// 所属分组：同组的屏幕一起拖动（例如同一台设备的全部屏幕）。
    pub group: u32,
    /// 该组能否拖动。
    pub movable: bool,
}

/// 屏幕排列视图：像系统“显示器排列”一样按比例画出多台设备的屏幕，可拖动的组通过
/// [`UiHost::arrange_drag`] / [`UiHost::arrange_drop`] 告知插件。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArrangeView {
    /// 全部屏幕。
    pub screens: Vec<ArrangeScreen>,
    /// 画面需要容纳的区域（逻辑点）：在拖动过程中保持不变，避免缩放比例跳动。
    pub bounds: (f64, f64, f64, f64),
}

/// 键盘修饰键。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    /// Ctrl。
    pub ctrl: bool,
    /// Alt / Option。
    pub alt: bool,
    /// Shift。
    pub shift: bool,
    /// Command / Windows 键。
    pub meta: bool,
}

/// 非文字按键。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    /// 回车。
    Enter,
    /// 退格。
    Backspace,
    /// Tab。
    Tab,
    /// Esc。
    Escape,
    /// 上。
    Up,
    /// 下。
    Down,
    /// 左。
    Left,
    /// 右。
    Right,
    /// Home。
    Home,
    /// End。
    End,
    /// Page Up。
    PageUp,
    /// Page Down。
    PageDown,
    /// Delete。
    Delete,
    /// Insert。
    Insert,
    /// 功能键 F1..=F12。
    F(u8),
    /// 与 Ctrl/Alt 组合的字符键，例如 Ctrl+C。
    Char(char),
}

/// 键盘输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyInput {
    /// 输入的文字（含输入法提交的中文）。
    Text(String),
    /// 按键。
    Key {
        /// 键。
        key: Key,
        /// 修饰键。
        mods: Modifiers,
    },
}

/// 导航中的一个页面。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageSpec {
    /// 标识。
    pub id: PageId,
    /// 标题。
    pub title: String,
    /// 导航顺序，小的在前。
    pub order: i32,
}

/// 标记的语气，决定配色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// 正常、通过。
    Positive,
    /// 失败、错误。
    Negative,
    /// 中性、未实现。
    Neutral,
    /// 强调。
    Accent,
}

/// 小标记。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Badge {
    /// 文字。
    pub text: String,
    /// 语气。
    pub tone: Tone,
}

impl Badge {
    /// 构造标记。
    pub fn new(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
        }
    }
}

/// 卡片中的一项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// 名称与值，两列排列。
    Field {
        /// 名称。
        label: String,
        /// 值。
        value: String,
    },
    /// 标题、右侧标记和下方说明。
    Status {
        /// 标题。
        title: String,
        /// 标记。
        badge: Badge,
        /// 说明。
        detail: String,
    },
    /// 左侧标记、标题和说明。
    Check {
        /// 标记。
        badge: Badge,
        /// 标题。
        title: String,
        /// 说明。
        detail: String,
    },
}

/// 页面中的一块内容。
#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    /// 小节标题。
    Section(String),
    /// 说明文字。
    Text(String),
    /// 按钮。`enabled` 为 false 时显示为不可用且不响应点击。
    Button {
        /// 文字。
        label: String,
        /// 点击后触发的操作。
        action: ActionId,
        /// 主要按钮（强调色）。
        primary: bool,
        /// 是否可用。
        enabled: bool,
    },
    /// 一行摘要：标记加文字。
    Summary {
        /// 标记。
        badge: Badge,
        /// 文字。
        text: String,
    },
    /// 卡片。
    Card {
        /// 标题。
        title: Option<String>,
        /// 各项，之间有分隔线。
        items: Vec<Item>,
    },
    /// 居中的空状态，可带一个按钮（无操作时显示为不可用）。
    Empty {
        /// 标题。
        title: String,
        /// 说明。
        detail: String,
        /// 按钮文字与操作。
        button: Option<(String, Option<ActionId>)>,
    },
    /// 单行输入框。编辑结果通过 [`UiHost::field_changed`] 送回，回车触发 `submit`。
    Field {
        /// 标识。
        id: FieldId,
        /// 标签。
        label: String,
        /// 当前值。
        value: String,
        /// 为空时显示的提示。
        placeholder: String,
        /// 回车时触发的操作。
        submit: Option<ActionId>,
        /// 内容是否保密（令牌、密码）：界面只显示圆点。
        secret: bool,
    },
    /// 终端。界面把可用空间换算成行列数，通过 [`UiHost::terminal_resize`] 告知插件；
    /// 获得焦点时键盘输入通过 [`UiHost::key_input`] 送给插件。每页最多一个。
    Terminal(TerminalView),
    /// 屏幕排列。每页最多一个。
    Arrange(ArrangeView),
}

/// 一个页面的内容。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct View {
    /// 自上而下的内容块。
    pub blocks: Vec<Block>,
}

impl View {
    /// 空页面。
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加小节标题。
    #[must_use]
    pub fn section(mut self, title: impl Into<String>) -> Self {
        self.blocks.push(Block::Section(title.into()));
        self
    }

    /// 追加说明文字。
    #[must_use]
    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.blocks.push(Block::Text(text.into()));
        self
    }

    /// 追加按钮。
    #[must_use]
    pub fn button(mut self, label: impl Into<String>, action: ActionId, primary: bool) -> Self {
        self.blocks.push(Block::Button {
            label: label.into(),
            action,
            primary,
            enabled: true,
        });
        self
    }

    /// 追加摘要。
    #[must_use]
    pub fn summary(mut self, badge: Badge, text: impl Into<String>) -> Self {
        self.blocks.push(Block::Summary {
            badge,
            text: text.into(),
        });
        self
    }

    /// 追加卡片。
    #[must_use]
    pub fn card(mut self, title: Option<&str>, items: Vec<Item>) -> Self {
        self.blocks.push(Block::Card {
            title: title.map(str::to_owned),
            items,
        });
        self
    }

    /// 追加空状态。
    #[must_use]
    pub fn empty(
        mut self,
        title: impl Into<String>,
        detail: impl Into<String>,
        button: Option<(String, Option<ActionId>)>,
    ) -> Self {
        self.blocks.push(Block::Empty {
            title: title.into(),
            detail: detail.into(),
            button,
        });
        self
    }

    /// 追加输入框。
    #[must_use]
    pub fn field(
        mut self,
        id: FieldId,
        label: impl Into<String>,
        value: impl Into<String>,
        placeholder: impl Into<String>,
        submit: Option<ActionId>,
    ) -> Self {
        self.blocks.push(Block::Field {
            id,
            label: label.into(),
            value: value.into(),
            placeholder: placeholder.into(),
            submit,
            secret: false,
        });
        self
    }

    /// 追加保密输入框（令牌、密码）：界面只显示圆点。
    #[must_use]
    pub fn secret_field(
        mut self,
        id: FieldId,
        label: impl Into<String>,
        value: impl Into<String>,
        placeholder: impl Into<String>,
        submit: Option<ActionId>,
    ) -> Self {
        self.blocks.push(Block::Field {
            id,
            label: label.into(),
            value: value.into(),
            placeholder: placeholder.into(),
            submit,
            secret: true,
        });
        self
    }

    /// 追加屏幕排列。
    #[must_use]
    pub fn arrange(mut self, view: ArrangeView) -> Self {
        self.blocks.push(Block::Arrange(view));
        self
    }

    /// 追加终端。
    #[must_use]
    pub fn terminal(mut self, view: TerminalView) -> Self {
        self.blocks.push(Block::Terminal(view));
        self
    }

    /// 页面中所有可用按钮的操作。
    pub fn actions(&self) -> Vec<ActionId> {
        self.blocks
            .iter()
            .filter_map(|b| match b {
                Block::Button {
                    action,
                    enabled: true,
                    ..
                } => Some(*action),
                Block::Empty {
                    button: Some((_, Some(action))),
                    ..
                } => Some(*action),
                _ => None,
            })
            .collect()
    }
}

/// 统一 UI 的数据来源：插件宿主实现这个接口。
pub trait UiHost {
    /// 产品名称。
    fn product(&self) -> String;
    /// 顶栏右侧显示的版本与平台。
    fn version(&self) -> String;
    /// 导航页面，已按顺序排列。
    fn pages(&self) -> Vec<PageSpec>;
    /// 页面内容。
    fn view(&mut self, page: PageId) -> View;
    /// 执行页面内的操作。
    fn act(&mut self, page: PageId, action: ActionId);
    /// 定期驱动（约 100 毫秒一次，也会在唤醒时调用）。
    fn tick(&mut self, _now_ms: u64) {}
    /// 输入框内容被编辑。
    fn field_changed(&mut self, _page: PageId, _field: FieldId, _value: String) {}
    /// 页面中的终端获得焦点时收到的键盘输入。
    fn key_input(&mut self, _page: PageId, _input: KeyInput) {}
    /// 页面中的终端可显示的行列数变化。
    fn terminal_resize(&mut self, _page: PageId, _cols: u16, _rows: u16) {}
    /// 界面启动时提供唤醒器。
    fn set_waker(&mut self, _waker: Waker) {}
    /// 屏幕排列中拖动一组屏幕，位移为逻辑点。
    fn arrange_drag(&mut self, _page: PageId, _group: u32, _dx: f64, _dy: f64) {}
    /// 屏幕排列中松开拖动的组。
    fn arrange_drop(&mut self, _page: PageId, _group: u32) {}
    /// 需要用户立即处理的页面（例如有设备请求控制本机）。界面会切换到该页面并请求关注。
    fn attention(&mut self) -> Option<PageId> {
        None
    }
}

/// 用户操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// 切换页面。
    Select(PageId),
    /// 触发页面内的操作。
    Invoke(PageId, ActionId),
}

/// 导航状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppState {
    pages: Vec<PageSpec>,
    current: usize,
}

impl AppState {
    /// 从宿主读取页面列表，停在第一页。
    pub fn new(host: &dyn UiHost) -> Self {
        Self {
            pages: host.pages(),
            current: 0,
        }
    }

    /// 全部页面。
    pub fn pages(&self) -> &[PageSpec] {
        &self.pages
    }

    /// 当前页面。没有任何页面时为 None。
    pub fn current(&self) -> Option<&PageSpec> {
        self.pages.get(self.current)
    }

    /// 执行操作。返回当前页面是否改变（调用方据此把滚动位置归零）。
    pub fn apply(&mut self, action: Action, host: &mut dyn UiHost) -> bool {
        match action {
            Action::Select(id) => match self.pages.iter().position(|p| p.id == id) {
                Some(i) if i != self.current => {
                    self.current = i;
                    true
                }
                _ => false,
            },
            Action::Invoke(page, action) => {
                // 只接受当前页面上的操作。
                if self.current().is_some_and(|p| p.id == page) {
                    host.act(page, action);
                }
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: PageId = PageId("a");
    const B: PageId = PageId("b");
    const RUN: ActionId = ActionId("run");

    struct Fake {
        runs: Vec<(PageId, ActionId)>,
    }

    impl UiHost for Fake {
        fn product(&self) -> String {
            "RustFlows".into()
        }
        fn version(&self) -> String {
            "0.0.0".into()
        }
        fn pages(&self) -> Vec<PageSpec> {
            vec![
                PageSpec {
                    id: A,
                    title: "甲".into(),
                    order: 0,
                },
                PageSpec {
                    id: B,
                    title: "乙".into(),
                    order: 1,
                },
            ]
        }
        fn view(&mut self, _page: PageId) -> View {
            View::new().button("运行", RUN, true)
        }
        fn act(&mut self, page: PageId, action: ActionId) {
            self.runs.push((page, action));
        }
    }

    #[test]
    fn navigation() {
        let mut host = Fake { runs: Vec::new() };
        let mut s = AppState::new(&host);
        assert_eq!(s.current().map(|p| p.id), Some(A));
        assert!(s.apply(Action::Select(B), &mut host));
        assert!(!s.apply(Action::Select(B), &mut host));
        assert!(!s.apply(Action::Select(PageId("不存在")), &mut host));
        assert_eq!(s.current().map(|p| p.id), Some(B));
    }

    #[test]
    fn actions_only_reach_the_current_page() {
        let mut host = Fake { runs: Vec::new() };
        let mut s = AppState::new(&host);
        s.apply(Action::Invoke(B, RUN), &mut host);
        assert!(host.runs.is_empty());
        s.apply(Action::Invoke(A, RUN), &mut host);
        assert_eq!(host.runs, vec![(A, RUN)]);
    }

    #[test]
    fn view_lists_enabled_actions() {
        let v =
            View::new()
                .button("运行", RUN, true)
                .empty("空", "说明", Some(("添加".into(), None)));
        assert_eq!(v.actions(), vec![RUN]);
    }
}
