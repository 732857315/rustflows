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

/// 统一 UI 拦截的内置窗口全屏切换操作，插件可直接放入工具栏按钮。
pub const TOGGLE_FULLSCREEN: ActionId = ActionId("__rf-toggle-fullscreen");
/// 统一 UI 拦截的内置无边框按远端屏幕比例贴合浮窗切换操作（零侧栏/零程序边框，自动贴合远端画面比例）。
pub const TOGGLE_FLOAT_WINDOW: ActionId = ActionId("__rf-toggle-float-window");
/// 统一 UI 拦截的浮窗置顶状态切换操作（仅浮窗模式下生效）。
pub const TOGGLE_FLOAT_PIN: ActionId = ActionId("__rf-toggle-float-pin");
/// 统一 UI 拦截的浮窗拖拽把手操作（按下即触发原生无边框窗口拖拽）。
pub const DRAG_WINDOW: ActionId = ActionId("__rf-drag-window");
/// 统一 UI 拦截的内置系统软键盘唤起操作（手机、平板与 XR 头显终端/远程桌面按键栏直接复用）。
pub const SHOW_SOFT_KEYBOARD: ActionId = ActionId("__rf-show-soft-keyboard");

/// 页面内输入框的标识，在所属页面内唯一。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FieldId(pub &'static str);

/// 插件有新内容要显示时调用，唤醒界面重绘。可以从任意线程调用。
pub type Waker = std::sync::Arc<dyn Fn() + Send + Sync>;

/// 无锁卡死诊断面包屑（记录当前主线程正在执行的插件序号或子阶段，0 表示未标记）。
static HANG_BREADCRUMB: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// 更新当前主线程执行的插件/子阶段面包屑（供 UI 看门狗在卡顿日志中定位）。
pub fn set_hang_breadcrumb(tag: u8) {
    HANG_BREADCRUMB.store(tag, std::sync::atomic::Ordering::Relaxed);
}

/// 读取最近一次写入的主线程面包屑。
pub fn hang_breadcrumb() -> u8 {
    HANG_BREADCRUMB.load(std::sync::atomic::Ordering::Relaxed)
}

/// 卡顿采样回调：由平台层注册，供后台看门狗在检测到 GUI 主线程停滞时抓取当前执行点摘要。
pub type StallSampler = std::sync::Arc<dyn Fn() -> Option<String> + Send + Sync>;

static STALL_SAMPLER: std::sync::OnceLock<StallSampler> = std::sync::OnceLock::new();

/// 注册主线程卡顿采样器（仅首次注册生效）。
pub fn register_stall_sampler(sampler: StallSampler) {
    let _ = STALL_SAMPLER.set(sampler);
}

/// 采集一次主线程卡顿摘要（未注册或平台不支持时返回 `None`）。
pub fn sample_stall_detail() -> Option<String> {
    STALL_SAMPLER.get().and_then(|f| f())
}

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

/// 视频画面的像素（BGRA，紧凑排列）。由插件写入，界面读取并上传到 GPU。
#[derive(Debug, Default)]
pub struct VideoBuffer {
    /// 宽（像素）。
    pub width: u32,
    /// 高（像素）。
    pub height: u32,
    /// 像素。
    pub pixels: Vec<u8>,
    /// 内容序号：每次更新加一。
    pub seq: u64,
    /// 自界面上次读取以来变化的区域 (x, y, w, h)；None 表示整幅可能都变了。
    pub dirty: Option<(u32, u32, u32, u32)>,
    /// 稀疏独立脏矩形列表（`RFT3` 局部更新时保留分散区域，避免把屏幕两对角膨胀为整屏 GPU/Quest 上传）。
    pub dirty_rects: Vec<(u32, u32, u32, u32)>,
}

/// 插件与界面共享的视频画面。比较时只比较是否同一块画面。
#[derive(Debug, Clone, Default)]
pub struct VideoSurface(std::sync::Arc<std::sync::Mutex<VideoBuffer>>);

impl PartialEq for VideoSurface {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl VideoSurface {
    /// 新的空画面。
    pub fn new() -> Self {
        Self::default()
    }

    /// 读写像素。
    pub fn lock(&self) -> std::sync::MutexGuard<'_, VideoBuffer> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 区分不同画面的标识。
    pub fn id(&self) -> usize {
        std::sync::Arc::as_ptr(&self.0) as usize
    }

    /// 释放画面像素缓冲区内存（断开或暂停远端画面时归还操作系统内存）。
    pub fn clear(&self) {
        let mut b = self.lock();
        if b.width == 0 && b.height == 0 && b.pixels.capacity() == 0 {
            return;
        }
        b.width = 0;
        b.height = 0;
        b.pixels = Vec::new();
        b.dirty = None;
        b.dirty_rects.clear();
        b.seq = b.seq.wrapping_add(1);
    }
}

/// 单块远端视频画面的 GPU 实时视觉调校与几何变换属性。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoAdjust {
    /// 亮度偏移（`-0.40..=+0.40`，`0.0` 默认）。
    pub brightness: f32,
    /// 对比度倍率（`0.70..=1.40`，`1.0` 默认）。
    pub contrast: f32,
    /// 饱和度倍率（`0.50..=1.50`，`1.0` 默认）。
    pub saturation: f32,
    /// 色温偏移（`-1.0` 暖色护眼 .. `0.0` 标准 6500K .. `+1.0` 冷白 7500K）。
    pub color_temp: f32,
    /// 锐化强度（`0.0` 关闭 .. `1.0` 极锐代码，默认 `0.42`）。
    pub sharpness: f32,
    /// 顺时针旋转角度（`0` / `90` / `180` / `270`）。
    pub rotation_deg: u16,
    /// 缩放倍率（`1.0` 默认，`1.25` / `1.5` / `2.0` 局部放大）。
    pub zoom: f32,
    /// 放大后的归一化横向平移偏移（`-0.5..=+0.5`）。
    pub pan_x: f32,
    /// 放大后的归一化纵向平移偏移（`-0.5..=+0.5`）。
    pub pan_y: f32,
    /// `true` 表示铺满裁切无黑边，`false` 表示保持比例完整显示。
    pub fill: bool,
    /// 弧面环幕弯曲视觉与影院暗角强度（`0.0` 平面 .. `1.0` 影院环幕）。
    pub curvature: f32,
}

impl Default for VideoAdjust {
    fn default() -> Self {
        Self {
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            color_temp: 0.0,
            sharpness: 0.42,
            rotation_deg: 0,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            fill: false,
            curvature: 0.0,
        }
    }
}

/// 多屏显示排布模式（支持 Quest 3 超宽环幕、主副屏焦点、宫格与上下叠屏）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GridLayout {
    /// 智能排布（2 屏并排、3 屏环幕、4 屏 2×2、5–6 屏 3×2）。
    #[default]
    Auto,
    /// 双屏并排（2×1 宽屏）。
    SideBySide,
    /// 三屏环幕（3×1 超宽全景）。
    Triptych,
    /// 主副焦点（左侧 66% 主屏 + 右侧纵列副屏）。
    FocusSide,
    /// 四屏宫格（2×2）。
    Grid2x2,
    /// 六屏监控墙（3×2）。
    Grid3x2,
    /// 上下叠屏（1×N 纵向堆叠）。
    Stacked,
}

/// 多屏工作区样式属性（间距、顶栏、影院暗背景）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoGridStyle {
    /// 多屏布局模式。
    pub layout: GridLayout,
    /// 屏幕间逻辑像素间距（`0` / `4` / `10` / `18`）。
    pub gap: f32,
    /// 是否显示每块屏幕顶部的标题与帧率状态条。
    pub show_headers: bool,
    /// 影院背景暗度（`0.0` 跟随主题、`0.65` 暗夜影院、`1.0` 纯黑沉浸）。
    pub backdrop_dim: f32,
}

impl Default for VideoGridStyle {
    fn default() -> Self {
        Self {
            layout: GridLayout::Auto,
            gap: 10.0,
            show_headers: true,
            backdrop_dim: 0.0,
        }
    }
}

/// 统一 UI 运行时可调属性（实时生效，无需重启）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UiRuntimeConfig {
    /// 动态界面缩放覆盖倍率（`None` 沿用启动默认值，`Some(0.85..=1.6)` 实时生效）。
    pub ui_zoom: Option<f32>,
    /// 视频画面触摸/射线拖动防抖阈值（逻辑像素）。
    pub video_drag_slop: Option<f32>,
    /// 虚拟触控板灵敏度倍率（默认 `1.35`）。
    pub trackpad_sensitivity: f64,
    /// 滚轮速度倍率（默认 `1.0`，负值表示反向自然滚动）。
    pub wheel_scale: f32,
    /// 触控/射线长按触发右键的时长（毫秒，默认 `450`）。
    pub long_press_ms: u64,
    /// VR 手柄摇杆功能：`0` 滚动页面、`1` 移动远端光标、`2` 缩放/平移画面。
    pub thumbstick_mode: u8,
    /// 是否显示快捷小悬浮球（桌面端为独立透明置顶悬浮球，移动/XR 端为贴边悬浮球）。
    pub floating_orb: bool,
    /// 悬浮球空闲时是否自动贴边半隐藏（鼠标/触控靠近即滑出）。
    pub orb_auto_hide: bool,
    /// 悬浮球停靠侧边：`0` 左侧、`1` 右侧（默认右侧）。
    pub orb_edge: u8,
    /// 悬浮球纵向停靠位置百分比（`5..=95`，默认 `62`）。
    pub orb_y_pct: u8,
    /// 点击主窗口关闭按钮时隐藏到后台/悬浮球继续共享，而非彻底退出。
    pub close_to_background: bool,
    /// 本次启动是否要求后台静默开启（不弹出主窗口，仅常驻后台与悬浮球）。
    pub start_silent: bool,
}

impl Default for UiRuntimeConfig {
    fn default() -> Self {
        Self {
            ui_zoom: None,
            video_drag_slop: None,
            trackpad_sensitivity: 1.35,
            wheel_scale: 1.0,
            long_press_ms: 450,
            thumbstick_mode: 0,
            floating_orb: true,
            orb_auto_hide: true,
            orb_edge: 1,
            orb_y_pct: 62,
            close_to_background: true,
            start_silent: false,
        }
    }
}

/// 悬浮球实时状态摘要（供统一 UI 绘制状态指示点与快捷菜单标题）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OrbStatus {
    /// 当前已知在线的本人/共享设备数。
    pub online_peers: u16,
    /// 当前是否处于远程控制、远程桌面观看或被控活跃态。
    pub remote_active: bool,
    /// 本机是否开启了隐私防窥黑屏（开启时悬浮球自动隐身防止漏出）。
    pub privacy_active: bool,
}

/// 移动/头显外设触发的界面快捷操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiShortcut {
    PrevScreen,
    NextScreen,
    ToggleKeyboard,
    TogglePropsPanel,
    ToggleLayout,
    RightClick,
}

/// 平台桥接的额外指针/手柄事件（外接鼠标右键与滚轮、Quest 手柄摇杆与快捷键）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlatformExtraEvent {
    Scroll { dx: i32, dy: i32 },
    MouseButton { button: u8, pressed: bool },
    Thumbstick {
        x: f32,
        y: f32,
        right_stick: bool,
    },
    Shortcut(UiShortcut),
}

/// 页面中的视频画面（例如远程桌面）。`seq`、宽高随内容变化，使页面在新画面到达时重绘。
#[derive(Debug, Clone, PartialEq)]
pub struct VideoView {
    /// 画面。
    pub surface: VideoSurface,
    /// 内容序号。
    pub seq: u64,
    /// 宽（像素）。
    pub width: u32,
    /// 高（像素）。
    pub height: u32,
    /// `true` 表示按窗口等比自适应缩放；`false` 表示 1:1 原始像素比例。
    pub fit: bool,
    /// `true` 表示当前可交互控制远端。
    pub interactive: bool,
    /// `true` 表示悬停画面时隐藏本机系统光标（远端画面已自带系统光标时开启，杜绝双光标；
    /// 远端为 Android / iOS 等触屏设备、画面不含光标时设为 `false`，直接保留零延迟本机光标）。
    pub hide_local_cursor: bool,
    /// `true` 表示使用虚拟触控板模式（单指滑动相对移动远端光标、轻点左键、双击按住拖动），适合手机小屏精准点按。
    pub trackpad_mode: bool,
    /// GPU 实时视觉调校、旋转、缩放与环幕属性。
    pub adjust: VideoAdjust,
    /// 影院背景暗度（`0.0` 默认、`0.65` 暗夜、`1.0` 纯黑沉浸）。
    pub backdrop_dim: f32,
}

/// 远程无缝切屏全屏叠加层（软件 KVM 模式二）：鼠标越边进入不在身边的远端电脑时，
/// 统一 UI 自动以无边框顶置全屏窗口展示该远端画面，穿回边缘或按退出热键时瞬间隐藏返回本机。
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteOverlay {
    /// 远端实时桌面画面。
    pub surface: VideoSurface,
    /// 内容序号：画面更新时递增。
    pub seq: u64,
    /// 画面宽（像素）；首帧尚未到达时为 0。
    pub width: u32,
    /// 画面高（像素）；首帧尚未到达时为 0。
    pub height: u32,
    /// 顶部半透明提示条文字（含远端设备名与返回本机的边缘方向提示）。
    pub banner: String,
    /// 远端画面不含系统鼠标指针时（如 Android / Quest / iOS），由叠加层按归一化坐标零延迟绘制清晰光标。
    pub cursor_norm: Option<(f32, f32)>,
}

/// 视频画面上的输入。坐标归一化到画面 0..=1。
#[derive(Debug, Clone, PartialEq)]
pub enum VideoInput {
    /// 指针移动到画面中的位置。
    PointerMove {
        /// 横向位置。
        x: f64,
        /// 纵向位置。
        y: f64,
    },
    /// 鼠标按钮：1 左、2 右、3 中、4 后退、5 前进。
    Button {
        /// 按钮。
        button: u8,
        /// true 为按下。
        pressed: bool,
    },
    /// 滚动（像素，正值为向上、向右）。
    Wheel {
        /// 横向。
        dx: i32,
        /// 纵向。
        dy: i32,
    },
    /// 物理键（HID usage）。
    Key {
        /// HID usage。
        usage: u16,
        /// true 为按下。
        pressed: bool,
    },
    /// 移动/头显软键盘或系统输入法提交的文字（ASCII 自动按 HID 键序输入，中文/Unicode 经剪贴板安全粘贴）。
    Text(String),
    /// 画面失去键盘焦点：应释放所有按住的键和按钮。
    FocusLost,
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
    /// 当前鼠标所在的分组（0 = 本机，1 = 对方），用于高亮当前活动屏幕。
    pub active_group: Option<u32>,
    /// 当前指针在统一桌面坐标中的实时位置（逻辑点），用于在拓扑图上渲染实时光标点。
    pub cursor: Option<(f64, f64)>,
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
    /// 导航中的图标。
    pub icon: PageIcon,
}

/// 导航图标。界面用简单图形绘制，不依赖图标字体。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PageIcon {
    /// 设备。
    Devices,
    /// 终端。
    Terminal,
    /// 远程桌面。
    Desktop,
    /// 键鼠共享（多屏协同）。
    Kvm,
    /// 文件。
    Files,
    /// 设置。
    Settings,
    /// 其他。
    #[default]
    Generic,
}

/// 设备外形，用于设备卡片中的图形。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceKind {
    /// 笔记本电脑。
    Laptop,
    /// 台式机。
    Desktop,
    /// 手机。
    Phone,
    /// 平板。
    Tablet,
    /// 头戴设备。
    Headset,
    /// 服务器。
    Server,
}

impl DeviceKind {
    /// 按系统名称猜测外形。
    pub fn guess(os: &str) -> Self {
        let os = os.to_ascii_lowercase();
        if os.contains("horizon") || os.contains("quest") || os.contains("vision") {
            DeviceKind::Headset
        } else if os.contains("ipad") {
            DeviceKind::Tablet
        } else if os.contains("android") || os.contains("ios") {
            DeviceKind::Phone
        } else if os.contains("mac") {
            DeviceKind::Laptop
        } else {
            DeviceKind::Desktop
        }
    }
}

/// 设备卡片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    /// 外形。
    pub kind: DeviceKind,
    /// 名称。
    pub title: String,
    /// 次要信息（系统、地址等）。
    pub detail: String,
    /// 在线状态；未知时为 None（不显示状态点）。
    pub online: Option<bool>,
    /// 右上角的标记。
    pub badge: Option<Badge>,
    /// 卡片内联能力/状态标签（如 `桌面`、`键鼠`、`SSH`）。
    pub chips: Vec<Badge>,
    /// 主要操作。
    pub action: Option<(String, ActionId)>,
    /// 卡片底部次要操作（如 `键鼠`、`SSH`、`复制`）。
    pub secondary_actions: Vec<(String, ActionId)>,
    /// 突出显示（例如正在控制的设备）。
    pub highlight: bool,
}

/// 标记的语气，决定配色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// 正常、通过。
    Positive,
    /// 警告、降级或等待。
    Warning,
    /// 失败、错误。
    Negative,
    /// 中性、未实现。
    Neutral,
    /// 强调。
    Accent,
}

/// 分段/多会话标签页中的一项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabItem {
    /// 标签文字。
    pub label: String,
    /// 是否为当前选中项。
    pub active: bool,
    /// 点击标签触发的操作。
    pub action: ActionId,
    /// 可选小标记（例如路径或数量）。
    pub badge: Option<Badge>,
    /// 可选关闭按钮操作（例如关闭某个 SSH / 桌面会话标签）。
    pub close: Option<ActionId>,
}

/// 工具栏按钮风格。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolbarTone {
    /// 普通按钮。
    #[default]
    Default,
    /// 强调主按钮。
    Primary,
    /// 危险/断开按钮。
    Danger,
}

/// 顶部紧凑工具栏中的一个操作按钮。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolbarAction {
    /// 按钮文字。
    pub label: String,
    /// 触发操作。
    pub action: ActionId,
    /// 视觉风格。
    pub tone: ToolbarTone,
    /// 开关态是否处于激活状态。
    pub active: bool,
}

impl ToolbarAction {
    /// 普通工具栏按钮。
    pub fn new(label: impl Into<String>, action: ActionId) -> Self {
        Self {
            label: label.into(),
            action,
            tone: ToolbarTone::Default,
            active: false,
        }
    }

    /// 强调按钮。
    pub fn primary(label: impl Into<String>, action: ActionId) -> Self {
        Self {
            label: label.into(),
            action,
            tone: ToolbarTone::Primary,
            active: false,
        }
    }

    /// 危险/断开按钮。
    pub fn danger(label: impl Into<String>, action: ActionId) -> Self {
        Self {
            label: label.into(),
            action,
            tone: ToolbarTone::Danger,
            active: false,
        }
    }

    /// 标记开关激活态。
    #[must_use]
    pub fn with_active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }
}

/// 顶部概览指标卡（工作台状态总览）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricCard {
    /// 指标名称。
    pub label: String,
    /// 核心数值/状态。
    pub value: String,
    /// 次要说明。
    pub detail: String,
    /// 状态语气。
    pub tone: Tone,
    /// 可选点击操作（例如一键复制或切换）。
    pub action: Option<ActionId>,
}

/// 紧凑列表行（主机簿、`~/.ssh/config`、最近连接、远端文件浏览）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListRow {
    /// 左侧分类/类型标记。
    pub badge: Option<Badge>,
    /// 主标题。
    pub title: String,
    /// 副标题/路径/地址。
    pub detail: String,
    /// 右侧内联按钮：(文字, 操作, 是否主按钮)。
    pub actions: Vec<(String, ActionId, bool)>,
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
        /// 紧贴输入框右侧的按钮文字，点击等同回车。
        button: Option<String>,
        /// 右侧按钮是否为强调主按钮。
        button_primary: bool,
    },
    /// 设备卡片网格。
    Tiles(Vec<Tile>),
    /// 设置行：标题、说明和右侧开关。点击开关触发 `action`。
    Toggle {
        /// 标题。
        label: String,
        /// 说明。
        detail: String,
        /// 当前是否开启。
        on: bool,
        /// 切换操作。
        action: ActionId,
    },
    /// 醒目的通知卡片：需要处理的请求、正在进行的连接或错误。
    Notice {
        /// 语气。
        tone: Tone,
        /// 标题。
        title: String,
        /// 说明。
        detail: String,
        /// 大号显示的代码（例如验证码）。
        code: Option<String>,
        /// 按钮：文字、操作、是否主要按钮。
        actions: Vec<(String, ActionId, bool)>,
    },
    /// 终端。界面把可用空间换算成行列数，通过 [`UiHost::terminal_resize`] 告知插件；
    /// 获得焦点时键盘输入通过 [`UiHost::key_input`] 送给插件。每页最多一个。
    Terminal(std::sync::Arc<TerminalView>),
    /// 屏幕排列。每页最多一个。
    Arrange(ArrangeView),
    /// 视频画面（例如远程桌面）。点击后获得键盘焦点，输入通过 [`UiHost::video_input`] 送给插件。
    /// 每页最多一个。
    Video(VideoView),
    /// 多设备/多显示器视频工作区：所有屏幕同时实时呈现，仅活动屏幕接收键鼠输入，点击其他屏幕切换焦点。
    VideoGrid {
        /// 全部实时屏幕图块。
        tiles: Vec<VideoGridTile>,
        /// 多屏排布、间距与背景样式。
        style: VideoGridStyle,
    },
    /// 分段/多会话标签栏（设置分类、SSH 多标签、远程桌面会话切换等）。
    Tabs(Vec<TabItem>),
    /// 紧凑水平工具栏：左侧状态徽章、右侧操作按钮。
    Toolbar {
        /// 左侧状态/指标徽章。
        badges: Vec<Badge>,
        /// 右侧操作按钮。
        actions: Vec<ToolbarAction>,
    },
    /// 水平指标卡网格（工作台状态总览）。
    Metrics(Vec<MetricCard>),
    /// 紧凑结构化列表卡片（主机簿、最近记录、远端文件浏览等）。
    ListRows(Vec<ListRow>),
}

/// 视频宫格中的一个设备图块（README §5.4：同一时刻仅一个活动图块接收输入，其余只读）。
#[derive(Debug, Clone, PartialEq)]
pub struct VideoGridTile {
    /// 设备标题。
    pub title: String,
    /// 状态说明（路径、编码或只读提示）。
    pub subtitle: String,
    /// 画面缓冲。
    pub surface: VideoSurface,
    /// 最新帧序号（用于判断变化）。
    pub seq: u64,
    /// 画面宽。
    pub width: u32,
    /// 画面高。
    pub height: u32,
    /// 是否为当前接收输入的活动图块。
    pub active: bool,
    /// 当前图块是否处于可交互控制态。
    pub interactive: bool,
    /// 悬停活动图块时是否隐藏本机光标（远端为触屏/无光标画面时设为 `false`）。
    pub hide_local_cursor: bool,
    /// 点击非活动图块时触发的选择操作。
    pub select: ActionId,
    /// 该屏幕独立的 GPU 视觉调校、旋转、缩放与环幕属性。
    pub adjust: VideoAdjust,
    /// 是否使用虚拟触控板模式。
    pub trackpad_mode: bool,
}

impl VideoGridTile {
    /// 从视频表面构造宫格图块。
    pub fn new(
        title: impl Into<String>,
        subtitle: impl Into<String>,
        surface: VideoSurface,
        active: bool,
        select: ActionId,
    ) -> Self {
        let (seq, width, height) = {
            let b = surface.lock();
            (b.seq, b.width, b.height)
        };
        Self {
            title: title.into(),
            subtitle: subtitle.into(),
            surface,
            seq,
            width,
            height,
            active,
            interactive: active,
            hide_local_cursor: active,
            select,
            adjust: VideoAdjust::default(),
            trackpad_mode: false,
        }
    }

    /// 显式设置图块是否可交互控制（只读模式下保留本机光标）。
    #[must_use]
    pub fn with_interactive(mut self, interactive: bool) -> Self {
        self.interactive = interactive;
        if !interactive {
            self.hide_local_cursor = false;
        }
        self
    }

    /// 显式设置悬停图块时是否隐藏本机光标（Android / iOS 等无光标画面应设为 `false`）。
    #[must_use]
    pub fn with_hide_local_cursor(mut self, hide: bool) -> Self {
        self.hide_local_cursor = hide && self.interactive;
        self
    }

    /// 设置该屏幕独立的视觉调校与几何属性。
    #[must_use]
    pub fn with_adjust(mut self, adjust: VideoAdjust) -> Self {
        self.adjust = adjust;
        self
    }

    /// 设置该屏幕是否启用虚拟触控板模式。
    #[must_use]
    pub fn with_trackpad_mode(mut self, trackpad_mode: bool) -> Self {
        self.trackpad_mode = trackpad_mode;
        self
    }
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
            button: None,
            button_primary: true,
        });
        self
    }

    /// 追加输入框，右侧紧贴一个主按钮（点击等同回车，触发 `submit`）。
    #[must_use]
    pub fn field_button(
        mut self,
        id: FieldId,
        label: impl Into<String>,
        value: impl Into<String>,
        placeholder: impl Into<String>,
        button: impl Into<String>,
        submit: ActionId,
    ) -> Self {
        self.blocks.push(Block::Field {
            id,
            label: label.into(),
            value: value.into(),
            placeholder: placeholder.into(),
            submit: Some(submit),
            secret: false,
            button: Some(button.into()),
            button_primary: true,
        });
        self
    }

    /// 追加输入框，右侧紧贴一个次要按钮（避免与主操作按钮抢占视觉焦点）。
    #[must_use]
    pub fn field_button_secondary(
        mut self,
        id: FieldId,
        label: impl Into<String>,
        value: impl Into<String>,
        placeholder: impl Into<String>,
        button: impl Into<String>,
        submit: ActionId,
    ) -> Self {
        self.blocks.push(Block::Field {
            id,
            label: label.into(),
            value: value.into(),
            placeholder: placeholder.into(),
            submit: Some(submit),
            secret: false,
            button: Some(button.into()),
            button_primary: false,
        });
        self
    }

    /// 追加设备卡片网格。
    #[must_use]
    pub fn tiles(mut self, tiles: Vec<Tile>) -> Self {
        self.blocks.push(Block::Tiles(tiles));
        self
    }

    /// 追加带开关的设置行。
    #[must_use]
    pub fn toggle(
        mut self,
        label: impl Into<String>,
        detail: impl Into<String>,
        on: bool,
        action: ActionId,
    ) -> Self {
        self.blocks.push(Block::Toggle {
            label: label.into(),
            detail: detail.into(),
            on,
            action,
        });
        self
    }

    /// 追加通知卡片。
    #[must_use]
    pub fn notice(
        mut self,
        tone: Tone,
        title: impl Into<String>,
        detail: impl Into<String>,
        code: Option<String>,
        actions: Vec<(String, ActionId, bool)>,
    ) -> Self {
        self.blocks.push(Block::Notice {
            tone,
            title: title.into(),
            detail: detail.into(),
            code,
            actions,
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
            button: None,
            button_primary: true,
        });
        self
    }

    /// 追加屏幕排列。
    #[must_use]
    pub fn arrange(mut self, view: ArrangeView) -> Self {
        self.blocks.push(Block::Arrange(view));
        self
    }

    /// 追加视频画面（默认等比自适应缩放）。
    #[must_use]
    pub fn video(self, surface: VideoSurface) -> Self {
        self.video_with_fit(surface, true)
    }

    /// 追加视频画面并指定缩放模式（`fit = true` 适应窗口，`false` 原始 1:1）。
    #[must_use]
    pub fn video_with_fit(self, surface: VideoSurface, fit: bool) -> Self {
        self.video_with_options(surface, fit, true)
    }

    /// 追加视频画面并指定缩放模式与是否可交互控制。
    #[must_use]
    pub fn video_with_options(
        self,
        surface: VideoSurface,
        fit: bool,
        interactive: bool,
    ) -> Self {
        self.video_with_mode(surface, fit, interactive, false)
    }

    /// 追加视频画面并指定缩放模式、交互性与移动端触控板模式。
    #[must_use]
    pub fn video_with_mode(
        self,
        surface: VideoSurface,
        fit: bool,
        interactive: bool,
        trackpad_mode: bool,
    ) -> Self {
        self.video_configured(
            surface,
            fit,
            interactive,
            trackpad_mode,
            VideoAdjust::default(),
            0.0,
        )
    }

    /// 追加带完整视觉调校与影院背景设置的视频画面。
    #[must_use]
    pub fn video_configured(
        mut self,
        surface: VideoSurface,
        fit: bool,
        interactive: bool,
        trackpad_mode: bool,
        adjust: VideoAdjust,
        backdrop_dim: f32,
    ) -> Self {
        let (seq, width, height) = {
            let b = surface.lock();
            (b.seq, b.width, b.height)
        };
        self.blocks.push(Block::Video(VideoView {
            surface,
            seq,
            width,
            height,
            fit,
            interactive,
            hide_local_cursor: interactive,
            trackpad_mode,
            adjust,
            backdrop_dim,
        }));
        self
    }

    /// 为最近追加的视频画面指定是否隐藏本机光标（远端为 Android / iOS 等触屏无光标画面时应设为 `false`）。
    #[must_use]
    pub fn with_video_hide_cursor(mut self, hide_local_cursor: bool) -> Self {
        if let Some(Block::Video(v)) = self.blocks.last_mut() {
            v.hide_local_cursor = hide_local_cursor && v.interactive;
        }
        self
    }

    /// 追加多设备视频宫格（使用默认智能布局）。
    #[must_use]
    pub fn video_grid(self, tiles: Vec<VideoGridTile>) -> Self {
        self.video_grid_styled(tiles, VideoGridStyle::default())
    }

    /// 追加带布局、间距与影院样式的多屏视频工作区。
    #[must_use]
    pub fn video_grid_styled(
        mut self,
        tiles: Vec<VideoGridTile>,
        style: VideoGridStyle,
    ) -> Self {
        self.blocks.push(Block::VideoGrid { tiles, style });
        self
    }

    /// 追加分段/多会话标签栏。
    #[must_use]
    pub fn tabs(mut self, tabs: Vec<TabItem>) -> Self {
        self.blocks.push(Block::Tabs(tabs));
        self
    }

    /// 追加紧凑水平工具栏。
    #[must_use]
    pub fn toolbar(mut self, badges: Vec<Badge>, actions: Vec<ToolbarAction>) -> Self {
        self.blocks.push(Block::Toolbar { badges, actions });
        self
    }

    /// 追加水平指标卡网格。
    #[must_use]
    pub fn metrics(mut self, cards: Vec<MetricCard>) -> Self {
        self.blocks.push(Block::Metrics(cards));
        self
    }

    /// 追加结构化列表卡片。
    #[must_use]
    pub fn list_rows(mut self, rows: Vec<ListRow>) -> Self {
        self.blocks.push(Block::ListRows(rows));
        self
    }

    /// 追加终端。
    #[must_use]
    pub fn terminal(mut self, view: impl Into<std::sync::Arc<TerminalView>>) -> Self {
        self.blocks.push(Block::Terminal(view.into()));
        self
    }

    /// 页面中所有可用按钮的操作。
    pub fn actions(&self) -> Vec<ActionId> {
        let mut out = Vec::new();
        for b in &self.blocks {
            match b {
                Block::Button {
                    action,
                    enabled: true,
                    ..
                }
                | Block::Toggle { action, .. } => out.push(*action),
                Block::Empty {
                    button: Some((_, Some(action))),
                    ..
                } => out.push(*action),
                Block::Field {
                    submit: Some(action),
                    button: Some(_),
                    ..
                } => out.push(*action),
                Block::Notice { actions, .. } => out.extend(actions.iter().map(|(_, a, _)| *a)),
                Block::Tiles(tiles) => {
                    for t in tiles {
                        if let Some((_, a)) = &t.action {
                            out.push(*a);
                        }
                        out.extend(t.secondary_actions.iter().map(|(_, a)| *a));
                    }
                }
                Block::VideoGrid { tiles, .. } => {
                    out.extend(tiles.iter().map(|t| t.select));
                }
                Block::Tabs(tabs) => {
                    for t in tabs {
                        out.push(t.action);
                        if let Some(c) = t.close {
                            out.push(c);
                        }
                    }
                }
                Block::Toolbar { actions, .. } => {
                    out.extend(actions.iter().map(|a| a.action));
                }
                Block::Metrics(cards) => {
                    out.extend(cards.iter().filter_map(|c| c.action));
                }
                Block::ListRows(rows) => {
                    for r in rows {
                        out.extend(r.actions.iter().map(|(_, a, _)| *a));
                    }
                }
                _ => {}
            }
        }
        out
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
    /// 页面中视频画面上的输入。
    fn video_input(&mut self, _page: PageId, _input: VideoInput) {}

    /// 文件被拖放到窗口中（当前页面）。
    fn files_dropped(&mut self, _page: PageId, _paths: Vec<std::path::PathBuf>) {}
    /// 终端滚动回看历史（正值向上看更早内容，负值向下回到最新）。
    fn terminal_scroll(&mut self, _page: PageId, _delta_lines: i32) {}
    /// 读取本机剪贴板文本（用于输入框与终端粘贴）。
    fn clipboard_read(&mut self) -> Option<String> {
        None
    }
    /// 写入本机剪贴板文本（用于一键复制）。
    fn clipboard_write(&mut self, _text: &str) -> bool {
        false
    }
    /// 取出一条短暂浮动提示（Toast），展示数秒后自动消失。
    fn take_toast(&mut self) -> Option<String> {
        None
    }
    /// 需要用户立即处理的页面（例如有设备请求控制本机）。界面会切换到该页面并请求关注。
    fn attention(&mut self) -> Option<PageId> {
        None
    }
    /// 请求把已有主窗口从最小化/后台恢复到前台（例如用户重复启动桌面端单例时触发）。
    fn take_focus_request(&mut self) -> bool {
        false
    }
    /// 宿主请求优雅退出主循环（例如原地自动更新已就绪，需先完整停机释放端口、落盘状态再拉起新版）。
    fn should_exit(&self) -> bool {
        false
    }
    /// 远程无缝切屏全屏叠加层：返回 `Some` 时置顶全屏展示远端桌面，返回 `None` 时瞬间隐藏回到本机。
    fn remote_overlay(&mut self) -> Option<RemoteOverlay> {
        None
    }
    /// 在平台层强化远程无缝切屏叠加窗的层级与跨全屏 Space 属性（必须在 UI 主线程调用）。
    fn configure_overlay_window(&mut self, _title: &str, _order_front: bool) {}
    /// 在平台层强化小悬浮球窗口的透明无阴影与全 Space / 非任务栏置顶属性（必须在 UI 主线程调用）。
    fn configure_orb_window(&mut self, _title: &str, _order_front: bool) {}
    /// 返回悬浮球当前运行状态（在线设备数、远程会话活跃态、隐私黑屏避让）。
    fn orb_status(&self) -> OrbStatus {
        OrbStatus::default()
    }
    /// 用户通过悬浮球快捷菜单请求彻底退出程序（绕过“关闭退后台”拦截）。
    fn request_exit(&mut self) {}
    /// 持久化用户拖动悬浮球后的停靠侧边（`0` 左 / `1` 右）与纵向百分比（`5..=95`）。
    fn persist_orb_pos(&mut self, _edge: u8, _y_pct: u8) {}
    /// 请求将当前应用静默退到后台（Android / Quest 调用 `moveTaskToBack`）。
    fn move_to_background(&mut self) {}
    /// 请求系统显示或隐藏虚拟软键盘（手机、平板与 Meta Quest / PICO 等头显）。
    fn set_soft_keyboard(&mut self, _visible: bool) {}
    /// 取出平台原生输入法桥接队列中的文字与按键输入（Android / Meta Quest / iOS）。
    fn drain_platform_input(&mut self) -> Vec<KeyInput> {
        Vec::new()
    }
    /// 取出外接鼠标滚轮/右键与 Quest 手柄摇杆/快捷键桥接事件。
    fn drain_platform_extra_events(&mut self) -> Vec<PlatformExtraEvent> {
        Vec::new()
    }
    /// 读取实时可调的 UI 与 XR 操控运行时参数（缩放、防抖、灵敏度、滚轮等）。
    fn runtime_config(&self) -> UiRuntimeConfig {
        UiRuntimeConfig::default()
    }
    /// 将头显手柄或外设触发的快捷操作分发给当前页面所属插件。
    fn platform_shortcut(&mut self, _page: PageId, _shortcut: UiShortcut) {}
    /// 优雅停止所有插件与后台连接（Android `onDestroy` / 事件循环退出时立即释放端口与原生句柄）。
    fn stop(&mut self) {}
}

/// 用户操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// 切换页面。
    Select(PageId),
    /// 触发页面内的操作。
    Invoke(PageId, ActionId),
    /// 切换深色/浅色主题。
    ToggleTheme,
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
            Action::ToggleTheme => false,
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
                    icon: PageIcon::Generic,
                },
                PageSpec {
                    id: B,
                    title: "乙".into(),
                    order: 1,
                    icon: PageIcon::Generic,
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
