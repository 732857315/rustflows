/// 本机系统级修饰键映射规格（与平台无关）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocalKeymapSpec {
    /// 互换左右 Ctrl 与 Win / Command（如 Mac 改 Windows 风格，或 Win 改 Mac `Ctrl↔Win` 风格）。
    pub swap_ctrl_gui: bool,
    /// 互换左右 Ctrl 与 Alt / Option（如 Win/Linux 改 Mac `Ctrl↔Alt` 风格，避免误触开始菜单）。
    pub swap_ctrl_alt: bool,
    /// 互换左右 Alt / Option 与 Win / Command（外接跨平台键盘物理位置对齐）。
    pub swap_alt_gui: bool,
    /// Caps Lock 重映射：`0` 原生、`1` Ctrl、`2` Escape。
    pub caps_lock: u8,
}

impl LocalKeymapSpec {
    /// 是否为系统原生（无任何改写）。
    pub const fn is_native(self) -> bool {
        !self.swap_ctrl_gui && !self.swap_ctrl_alt && !self.swap_alt_gui && self.caps_lock == 0
    }

    /// 编码为紧凑字节（供低级钩子线程无锁原子读取）。
    pub const fn to_bits(self) -> u8 {
        (self.swap_ctrl_gui as u8)
            | ((self.swap_ctrl_alt as u8) << 1)
            | ((self.swap_alt_gui as u8) << 2)
            | ((self.caps_lock & 0x03) << 3)
    }

    /// 从紧凑字节还原。
    pub const fn from_bits(bits: u8) -> Self {
        Self {
            swap_ctrl_gui: bits & 1 != 0,
            swap_ctrl_alt: bits & 2 != 0,
            swap_alt_gui: bits & 4 != 0,
            caps_lock: (bits >> 3) & 0x03,
        }
    }

    /// 按固定顺序（Caps Lock → Alt↔GUI → Ctrl↔Alt → Ctrl↔GUI）映射单个物理 HID 键码。
    pub const fn map_hid(self, usage: u16) -> u16 {
        const CAPS: u16 = 0x39;
        const ESC: u16 = 0x29;
        const L_CTRL: u16 = 0xE0;
        const L_ALT: u16 = 0xE2;
        const L_GUI: u16 = 0xE3;
        const R_CTRL: u16 = 0xE4;
        const R_ALT: u16 = 0xE6;
        const R_GUI: u16 = 0xE7;
        let mut u = usage;
        if u == CAPS {
            u = match self.caps_lock {
                1 => L_CTRL,
                2 => ESC,
                _ => CAPS,
            };
        }
        if self.swap_alt_gui {
            u = match u {
                L_ALT => L_GUI,
                L_GUI => L_ALT,
                R_ALT => R_GUI,
                R_GUI => R_ALT,
                other => other,
            };
        }
        if self.swap_ctrl_alt {
            u = match u {
                L_CTRL => L_ALT,
                L_ALT => L_CTRL,
                R_CTRL => R_ALT,
                R_ALT => R_CTRL,
                other => other,
            };
        }
        if self.swap_ctrl_gui {
            u = match u {
                L_CTRL => L_GUI,
                L_GUI => L_CTRL,
                R_CTRL => R_GUI,
                R_GUI => R_CTRL,
                other => other,
            };
        }
        u
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Permission {
    ScreenCapture,
    Accessibility,
    InputMonitoring,
    Microphone,
    Camera,
    LocalNetwork,
    Notifications,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PermissionState {
    Granted,
    Denied,
    NotDetermined,
    Restricted,
    Unsupported,
}

/// 细粒度无障碍远程输入权限状态（统一供远程桌面、软件 KVM 与系统设置三个入口展示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccessibilityStatus {
    /// 服务已真实连接并就绪（Android `AccessibilityService.onServiceConnected` / macOS AX 已信任）。
    Connected,
    /// 系统设置中已勾选启用，但无障碍服务进程尚未绑定/连接（常见于升级重装或系统休眠后需重开关）。
    EnabledUnbound,
    /// 系统已拒绝受限设置（Android 13–15 / Horizon OS `ACCESS_RESTRICTED_SETTINGS=deny`），
    /// 需用户先在应用信息右上角手动点击「允许受限设置」后再开启无障碍。
    Restricted,
    /// 当前系统未暴露可用的无障碍设置页（如部分 Horizon OS 仅提供 VrShell 拦截中转页）。
    Unavailable,
    /// 尚未开启，但可跳转系统设置由用户手动授权。
    NotEnabled,
}

impl AccessibilityStatus {
    /// 从 Android Java `AccessibilitySupport.STATUS_*` 整数状态码解码。
    pub const fn from_android_code(code: i32) -> Self {
        match code {
            1 => Self::Connected,
            2 => Self::EnabledUnbound,
            3 => Self::Restricted,
            4 => Self::Unavailable,
            _ => Self::NotEnabled,
        }
    }

    /// 服务是否已真实连接可用。
    pub const fn is_connected(self) -> bool {
        matches!(self, Self::Connected)
    }

    /// 映射为粗粒度 [`PermissionState`]。
    pub const fn to_permission_state(self) -> PermissionState {
        match self {
            Self::Connected => PermissionState::Granted,
            Self::Restricted => PermissionState::Restricted,
            Self::Unavailable => PermissionState::Unsupported,
            Self::EnabledUnbound | Self::NotEnabled => PermissionState::Denied,
        }
    }

    /// 统一短状态徽章文案。
    pub const fn badge_label(self, is_headset: bool) -> &'static str {
        match (is_headset, self) {
            (true, Self::Connected) => "被控无障碍：已连接",
            (false, Self::Connected) => "无障碍触控：已连接",
            (true, Self::EnabledUnbound) => "被控无障碍：已启用未绑定",
            (false, Self::EnabledUnbound) => "无障碍触控：已启用未绑定",
            (true, Self::Restricted) => "被控无障碍：受限设置被拒",
            (false, Self::Restricted) => "无障碍触控：受限设置被拒",
            (true, Self::Unavailable) => "被控无障碍：系统页不可用",
            (false, Self::Unavailable) => "无障碍触控：系统页不可用",
            (true, Self::NotEnabled) => "被控无障碍：未开启",
            (false, Self::NotEnabled) => "无障碍触控：未开启",
        }
    }

    /// 统一按钮文案。
    pub const fn action_label(self) -> &'static str {
        match self {
            Self::Connected => "重新检查无障碍",
            Self::EnabledUnbound => "打开无障碍重连",
            Self::Restricted => "打开应用信息允许受限设置",
            Self::Unavailable => "尝试打开应用信息/设置",
            Self::NotEnabled => "去开启无障碍",
        }
    }

    /// 统一状态说明（严格区分状态，且明确头显主控 PC 无需本机无障碍）。
    pub const fn guidance_text(self, is_headset: bool) -> &'static str {
        match (is_headset, self) {
            (true, Self::Connected) => {
                "头显无障碍服务已连接，可接收其他设备远程触控；作为主控操控电脑本身无需本机无障碍。"
            }
            (false, Self::Connected) => "无障碍远程触控服务已真实连接，可接收远端点击、拖拽与键鼠输入。",
            (true, Self::EnabledUnbound) => {
                "系统设置中已启用 RustFlows，但服务当前未绑定；请进入系统无障碍详情关闭再重新打开。注：Quest 控制电脑无需本机无障碍，仅电脑反控头显时需要。"
            }
            (false, Self::EnabledUnbound) => {
                "系统设置中已启用 RustFlows，但无障碍服务尚未绑定；请在无障碍详情中关闭后再重新开启。"
            }
            (true, Self::Restricted) => {
                "Horizon OS / Android 14 当前拒绝了「受限设置」（ACCESS_RESTRICTED_SETTINGS=deny），直接打开无障碍开关会被系统拦截。请先点击下方打开应用信息 → 右上角 ⋮「允许受限设置」→ 再返回开启无障碍。注：Quest 控制电脑完全无需本机无障碍。"
            }
            (false, Self::Restricted) => {
                "系统已拒绝侧载应用的「受限设置」；请先在 应用信息 → 右上角 ⋮「允许受限设置」中手动放行，再前往系统无障碍开启 RustFlows。"
            }
            (true, Self::Unavailable) => {
                "当前 Horizon OS 未暴露可直接打开的非 VrShell 系统无障碍页面，请通过系统设置手动授权（绝不绕过系统限制）。注：Quest 作为主控远程查看和操控电脑完全不依赖本机无障碍。"
            }
            (false, Self::Unavailable) => {
                "当前系统未暴露可直接跳转的无障碍设置页，请手动在系统设置 → 无障碍 → 已下载的应用中启用 RustFlows。"
            }
            (true, Self::NotEnabled) => {
                "头显无障碍尚未开启（仅在电脑反控本机头显时需要；Quest 控制电脑无需本机无障碍）。点击下方可跳转系统无障碍详情页手动开启。"
            }
            (false, Self::NotEnabled) => {
                "请在系统「无障碍 / 已下载的应用」中手动开启 RustFlows 远程触控服务，返回应用后将自动重新检查绑定状态。"
            }
        }
    }
}

/// 尝试打开系统无障碍或应用信息页的真实结果（绝不把落入 VrShell 拦截页的启动当作成功）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccessibilityOpenResult {
    /// 未找到可用的非 VrShell 系统设置页，或启动失败。
    Unavailable,
    /// 已打开系统无障碍服务详情页（`AccessibilityDetailsSettingsActivity`）。
    OpenedServiceDetails,
    /// 已打开系统无障碍总列表页（`AccessibilitySettingsActivity`）。
    OpenedSettings,
    /// 检测到受限设置被拒，已先打开应用信息页（`InstalledAppDetails`）引导用户放行受限设置。
    OpenedAppDetailsForRestricted,
    /// 无障碍页不可用，已回退打开应用信息页（`InstalledAppDetails`）。
    OpenedAppDetailsFallback,
}

impl AccessibilityOpenResult {
    /// 从 Android Java `AccessibilitySupport.OPEN_*` 整数结果码解码。
    pub const fn from_android_code(code: i32) -> Self {
        match code {
            1 => Self::OpenedServiceDetails,
            2 => Self::OpenedSettings,
            3 => Self::OpenedAppDetailsForRestricted,
            4 => Self::OpenedAppDetailsFallback,
            _ => Self::Unavailable,
        }
    }

    /// 是否至少成功打开了一个真实的非中转系统设置页。
    pub const fn opened(self) -> bool {
        !matches!(self, Self::Unavailable)
    }

    /// 统一的 Toast 提示文案。
    pub const fn toast_message(self, is_headset: bool) -> &'static str {
        match self {
            Self::OpenedServiceDetails => {
                "已打开 RustFlows 无障碍详情页，请手动启用后返回应用（返回时自动复查连接）"
            }
            Self::OpenedSettings => {
                "已打开系统无障碍设置，请在已下载的应用中手动启用 RustFlows 后返回"
            }
            Self::OpenedAppDetailsForRestricted => {
                "检测到受限设置被拒绝：请先在应用信息右上角 ⋮ 点击「允许受限设置」，返回后再点开启无障碍"
            }
            Self::OpenedAppDetailsFallback => {
                "系统无障碍直达页不可用，已回退打开应用信息页；请先检查受限设置再从系统设置手动开启无障碍"
            }
            Self::Unavailable => {
                if is_headset {
                    "无法直接打开系统无障碍设置（Horizon OS 拦截或无可用入口）；Quest 控制电脑无需本机无障碍"
                } else {
                    "无法直接打开系统无障碍设置，请手动前往系统设置 → 无障碍启用 RustFlows"
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BackendCapabilities {
    pub capture: bool,
    pub hardware_encode: bool,
    pub hardware_decode: bool,
    pub inject_keyboard: bool,
    pub inject_pointer: bool,
    pub inject_gestures: bool,
    pub global_input_capture: bool,
    pub terminal: bool,
    pub file_transfer: bool,
    pub privacy_screen: bool,
    pub audio_capture: bool,
    pub audio_playback: bool,
}

impl BackendCapabilities {
    pub const NONE: Self = Self {
        capture: false,
        hardware_encode: false,
        hardware_decode: false,
        inject_keyboard: false,
        inject_pointer: false,
        inject_gestures: false,
        global_input_capture: false,
        terminal: false,
        file_transfer: false,
        privacy_screen: false,
        audio_capture: false,
        audio_playback: false,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendInfo {
    pub name: &'static str,
    pub implemented: bool,
    pub capabilities: BackendCapabilities,
}

impl BackendInfo {
    pub const fn unimplemented(name: &'static str) -> Self {
        Self {
            name,
            implemented: false,
            capabilities: BackendCapabilities::NONE,
        }
    }
}

/// 受控系统级电源与会话操作（由已认证控制端经 `RFSY` 消息触发，调用真实系统 API 而非模拟按键）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SystemAction {
    /// 锁定当前用户会话屏幕（Windows `LockWorkStation` / macOS `CGSession` / Linux `loginctl`）。
    LockScreen = 1,
    /// 让系统进入睡眠/挂起状态。
    Sleep = 2,
    /// 重启计算机。
    Reboot = 3,
    /// 关闭计算机。
    Shutdown = 4,
    /// 触发安全注意序列 `Ctrl+Alt+Del`（Windows 需 `SendSAS` + 系统服务/策略，其他平台不支持）。
    SendSas = 5,
}

impl SystemAction {
    /// 从线格式字节解码。
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::LockScreen),
            2 => Some(Self::Sleep),
            3 => Some(Self::Reboot),
            4 => Some(Self::Shutdown),
            5 => Some(Self::SendSas),
            _ => None,
        }
    }

    /// 面向用户的中文名称。
    pub const fn label(self) -> &'static str {
        match self {
            Self::LockScreen => "锁屏",
            Self::Sleep => "休眠",
            Self::Reboot => "重启",
            Self::Shutdown => "关机",
            Self::SendSas => "Ctrl+Alt+Del",
        }
    }
}

/// 系统主输出音量状态（0..=100 与是否静音）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct AudioVolume {
    /// 主音量百分比（`0..=100`）。
    pub percent: u8,
    /// 是否处于静音状态。
    pub muted: bool,
}

/// 显示器在全局坐标中的矩形（逻辑点，左上角为原点）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// 一块显示器：系统分配的编号与在全局坐标中的位置。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayDesc {
    /// 编号，在本机内唯一且在显示器连接期间稳定。
    pub id: u32,
    /// 全局坐标中的矩形（逻辑点）。
    pub rect: ScreenRect,
    /// 是否为主显示器。
    pub primary: bool,
}

/// 全局捕获到的本机输入。按钮编号：1 左、2 右、3 中、4 后退、5 前进；按键为 USB HID usage。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CapturedInput {
    /// 指针移动：当前位置（全局逻辑点）和原始位移。
    PointerMove { x: f64, y: f64, dx: i32, dy: i32 },
    /// 按钮。
    Button { button: u8, pressed: bool },
    /// 滚轮（像素）。
    Wheel { dx: i32, dy: i32 },
    /// 物理键。
    Key { usage: u16, pressed: bool },
}

/// 捕获回调的决定：交给本机系统，或拦截（转发到远端设备时）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureVerdict {
    Pass,
    Swallow,
}

/// 捕获回调。在平台的事件线程上调用，必须尽快返回。
pub type CaptureHandler = Box<dyn FnMut(CapturedInput) -> CaptureVerdict + Send>;

/// 正在进行的全局输入捕获。丢弃即停止。
pub trait InputCapture: Send {}

/// 输入注入。注入的事件带有标记，本机的全局捕获会忽略它们，避免回环。
pub trait InputInjector: Send {
    /// 指定显示器上的归一化绝对位置（0..=65535）；编号不存在时使用主显示器。
    fn pointer_absolute(&mut self, display: u32, x: u16, y: u16);
    /// 相对移动（逻辑点）。
    fn pointer_relative(&mut self, dx: i32, dy: i32);
    /// 按钮按下或松开。
    fn button(&mut self, button: u8, pressed: bool);
    /// 滚轮（像素）。
    fn wheel(&mut self, dx: i32, dy: i32);
    /// 物理键按下或松开。
    fn key(&mut self, usage: u16, pressed: bool);
    /// 最近一次输入注入被系统拦截或失败的原因（如 Windows UIPI 管理员窗口权限隔离）；
    /// 正常注入成功时返回 `None`。
    fn last_error(&self) -> Option<String> {
        None
    }
}

/// 平台调用失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformError {
    /// 本平台后端尚未支持。
    Unsupported,
    /// 缺少系统权限。
    PermissionDenied(Permission),
    /// 其他错误。
    Failed(String),
}

impl core::fmt::Display for PlatformError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            PlatformError::Unsupported => f.write_str("本平台尚未支持"),
            PlatformError::PermissionDenied(p) => write!(f, "缺少系统权限：{p:?}"),
            PlatformError::Failed(e) => f.write_str(e),
        }
    }
}

/// 一帧屏幕画面（BGRA，每行 `stride` 字节）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenFrame {
    /// 宽（像素）。
    pub width: u32,
    /// 高（像素）。
    pub height: u32,
    /// 每行字节数。
    pub stride: usize,
    /// 像素数据。
    pub data: Vec<u8>,
}

/// 持续采集一块显示器的画面。丢弃即停止。
pub trait ScreenStream: Send {
    /// 自上次调用以来最新的一帧；没有新画面时返回 None。
    fn latest(&mut self) -> Option<ScreenFrame>;
}

/// 一段 H.264 编码后的画面（Annex B 字节流：起始码分隔的 NAL 单元；关键帧前带 SPS/PPS）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideo {
    /// 是否为关键帧（可以从这里开始解码）。
    pub keyframe: bool,
    /// Annex B 字节流。
    pub data: Vec<u8>,
}

/// 视频编码器。按顺序输入画面，输出编码结果（可能延迟或没有输出）。
pub trait VideoEncoder: Send {
    /// 编码一帧；`force_keyframe` 为 true 时输出关键帧。
    fn encode(
        &mut self,
        frame: &ScreenFrame,
        force_keyframe: bool,
    ) -> Result<Option<EncodedVideo>, PlatformError>;

    /// 动态调整目标平均码率（bit/s）；不支持热调整的后端可忽略。
    fn set_bitrate(&mut self, _bitrate: u32) {}
}

/// 视频解码器。输入 Annex B 字节流，输出 BGRA 画面（紧凑排列）。
pub trait VideoDecoder: Send {
    /// 解码；还没有可显示的画面（例如尚未收到关键帧）时返回 None。
    fn decode(&mut self, annex_b: &[u8]) -> Result<Option<ScreenFrame>, PlatformError>;

    /// 当前解码器是否已处于软件回退模式（供实测遥测区分硬解/软解）。
    fn is_software(&self) -> bool {
        false
    }

    /// 请求原地切换为标准软件解码并保留状态，返回 `true` 表示已成功切到软解且无需丢弃解码器实例。
    fn prefer_software(&mut self) -> bool {
        false
    }

    /// 在不丢失硬/软回退状态的前提下刷新解码器管线，准备接收新的关键帧。
    fn reset_for_keyframe(&mut self) {}
}

/// 标准远程音频采样率（48 kHz）。
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
/// 标准远程音频声道数（立体声）。
pub const AUDIO_CHANNELS: u16 = 2;
/// 单帧远程音频的每声道样本数（20 ms @ 48 kHz = 960 帧）。
pub const AUDIO_FRAME_SAMPLES: usize = 960;

/// 音频流格式描述（交错 `i16` PCM）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

impl Default for AudioFormat {
    fn default() -> Self {
        Self {
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: AUDIO_CHANNELS,
        }
    }
}

/// 持续采集系统输出（环回）或音频流。丢弃即停止。
pub trait AudioCapture: Send {
    /// 采集格式（默认 48 kHz 立体声）。
    fn format(&self) -> AudioFormat {
        AudioFormat::default()
    }
    /// 取出下一帧交错 `i16` PCM；暂无新数据时返回 `None`（不应长期阻塞）。
    fn next_frame(&mut self) -> Option<Vec<i16>>;
}

/// 实时播放交错 `i16` PCM 音频流。丢弃即停止。
pub trait AudioPlayback: Send {
    /// 写入一帧交错 `i16` PCM 样本（48 kHz 立体声）；内部缓冲满时应丢弃最旧数据以避免延迟累积。
    fn write_pcm(&mut self, samples: &[i16]) -> Result<(), PlatformError>;
}

/// 设备外形。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormFactor {
    /// 台式机或笔记本。
    Computer,
    /// 手机。
    Phone,
    /// 平板。
    Tablet,
    /// 头戴设备（例如 Meta Quest）。
    Headset,
}

/// 运行时识别到的设备：同一个程序（例如同一个 Android 安装包）可能运行在手机或头显上。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceProfile {
    /// 系统名称，例如 “macOS”、“Android”、“Meta Horizon OS”。
    pub os_label: String,
    /// 设备型号，例如 “Quest 3”。
    pub model: Option<String>,
    /// 外形。
    pub form: FormFactor,
}

impl DeviceProfile {
    /// 由 Android 系统属性（厂商、型号、`ro.build.characteristics`）判断设备：
    /// Meta Quest（Horizon OS）、PICO OS、HTC VIVE XR、Android XR 头显、平板或手机。
    pub fn from_android(manufacturer: &str, model: &str, characteristics: &str) -> Self {
        let m = manufacturer.to_ascii_lowercase();
        let mdl = model.to_ascii_lowercase();
        let ch = characteristics.to_ascii_lowercase();

        // 1. Meta Quest 2 / Pro / 3 / 3S（Horizon OS）
        if m.contains("oculus") || (m.contains("meta") && mdl.contains("quest")) {
            let clean = if model.is_empty() { "Quest" } else { model };
            let name = if clean.to_ascii_lowercase().starts_with("meta ") {
                clean.to_owned()
            } else {
                format!("Meta {clean}")
            };
            return Self {
                os_label: "Meta Horizon OS".to_owned(),
                model: Some(name),
                form: FormFactor::Headset,
            };
        }
        // 2. PICO 4 / 4 Pro / 4 Ultra / Neo 3（PICO OS）
        if m.contains("pico")
            || mdl.contains("pico")
            || (m.contains("bytedance") && (mdl.starts_with("a8110") || mdl.starts_with("a9210")))
        {
            let name = if model.is_empty() {
                "PICO XR".to_owned()
            } else if mdl.starts_with("pico") {
                model.to_owned()
            } else {
                format!("PICO {model}")
            };
            return Self {
                os_label: "PICO OS".to_owned(),
                model: Some(name),
                form: FormFactor::Headset,
            };
        }
        // 3. HTC VIVE XR Elite / Focus 3 / Focus Vision
        if m.contains("htc") && (mdl.contains("vive") || mdl.contains("focus")) {
            return Self {
                os_label: "VIVE XR".to_owned(),
                model: Some(model.to_owned()),
                form: FormFactor::Headset,
            };
        }
        // 4. Android XR / Rokid / XREAL / Play For Dream 等通用 VR/XR 一体机头显
        let generic_xr = ch.contains("vr")
            || ch.contains("xr")
            || ch.contains("headset")
            || ch.contains("hmd")
            || mdl.contains("xr")
            || mdl.contains("headset")
            || m.contains("rokid")
            || m.contains("xreal")
            || m.contains("nreal")
            || m.contains("play for dream");
        if generic_xr {
            return Self {
                os_label: "Android XR".to_owned(),
                model: (!model.is_empty()).then(|| model.to_owned()),
                form: FormFactor::Headset,
            };
        }
        Self {
            os_label: "Android".to_owned(),
            model: (!model.is_empty()).then(|| model.to_owned()),
            form: if ch.contains("tablet") {
                FormFactor::Tablet
            } else {
                FormFactor::Phone
            },
        }
    }
}

/// 平台原生软键盘 / 输入法发送的编辑控制键（Android / Meta Quest / iOS `InputConnection`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlatformImeKey {
    Backspace,
    Enter,
    Tab,
    Escape,
    Delete,
    Left,
    Right,
    Up,
    Down,
}

/// 平台原生输入法事件（由移动/XR 外壳桥接送入统一 UI）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformImeEvent {
    /// 提交的 UTF-8 文字（英文、数字、符号、中文或表情）。
    Commit(String),
    /// 编辑或导航控制键。
    Key(PlatformImeKey),
}

/// 移动/头显手柄与外设触发的界面快捷操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlatformShortcut {
    /// 切换到上一块远端屏幕。
    PrevScreen,
    /// 切换到下一块远端屏幕。
    NextScreen,
    /// 唤起或收起软键盘/功能键栏。
    ToggleKeyboard,
    /// 展开或收起多屏与画面属性面板。
    TogglePropsPanel,
    /// 切换多屏排布布局。
    ToggleLayout,
    /// 在当前位置触发一次右键点击。
    RightClick,
}

/// Android / Meta Quest 外接鼠标与 VR 手柄桥接事件。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlatformInputEvent {
    /// 外接鼠标滚轮或触控板滚动（像素，正值向上/向右）。
    Scroll { dx: i32, dy: i32 },
    /// 外接鼠标右键/中键/侧键（1左 2右 3中 4后退 5前进）。
    MouseButton { button: u8, pressed: bool },
    /// Quest 手柄或游戏手柄摇杆位移（归一化 `-1.0..=1.0`）。
    Thumbstick {
        x: f32,
        y: f32,
        right_stick: bool,
    },
    /// 头显手柄快捷动作（L1/R1 切屏、X 键盘、Y 属性面板、B 右键等）。
    Shortcut(PlatformShortcut),
}

/// 独立 3D 空间面板（Meta Quest Horizon OS 多窗口）的画面调校与操控属性。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpatialPanelProps {
    /// 亮度偏移（`-40..=40`，`0` 默认）。
    pub brightness: i8,
    /// 对比度百分比（`70..=140`，`100` 默认）。
    pub contrast: u8,
    /// 饱和度百分比（`50..=150`，`100` 默认）。
    pub saturation: u8,
    /// 色温偏移（`-100` 暖色护眼 .. `0` 标准 .. `+100` 冷白）。
    pub color_temp: i8,
    /// 锐化百分比（`0..=100`，`40` 默认）。
    pub sharpness: u8,
    /// 旋转角度（`0` / `90` / `180` / `270`）。
    pub rotation_deg: u16,
    /// 缩放百分比（`100..=200`）。
    pub zoom_pct: u16,
    /// 平移千分比（`-500..=500`）。
    pub pan_x_milli: i16,
    /// 平移千分比（`-500..=500`）。
    pub pan_y_milli: i16,
    /// 是否铺满裁切无黑边（`false` 等比适应）。
    pub fill: bool,
    /// 是否使用虚拟触控板模式。
    pub trackpad: bool,
    /// 是否为只读模式。
    pub read_only: bool,
    /// 弧面影院暗角强度（`0..=100`）。
    pub curvature: u8,
}

impl Default for SpatialPanelProps {
    fn default() -> Self {
        Self {
            brightness: 0,
            contrast: 100,
            saturation: 100,
            color_temp: 0,
            sharpness: 42,
            rotation_deg: 0,
            zoom_pct: 100,
            pan_x_milli: 0,
            pan_y_milli: 0,
            fill: false,
            trackpad: false,
            read_only: false,
            curvature: 0,
        }
    }
}

/// 独立 3D 空间面板中用户触发的属性微调项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpatialPanelPropKind {
    Brightness,
    Contrast,
    Zoom,
    Rotate,
    ToggleFitFill,
    ToggleTrackpad,
    ToggleKeyboard,
    CycleColorTemp,
    Reset,
    TogglePrivacy,
    CycleCurvature,
    Saturation,
}

/// 独立 3D 空间面板回传给 Rust 控制层的交互事件。
#[derive(Debug, Clone, PartialEq)]
pub enum SpatialPanelEvent {
    /// 面板内指针移动到归一化画面坐标（`0.0..=1.0`）。
    PointerMove { slot: usize, x: f64, y: f64 },
    /// 面板内鼠标/触控按键。
    Button {
        slot: usize,
        button: u8,
        pressed: bool,
    },
    /// 面板内滚轮或双指滚动。
    Wheel { slot: usize, dx: i32, dy: i32 },
    /// 面板内物理键（USB HID usage）。
    Key {
        slot: usize,
        usage: u16,
        pressed: bool,
    },
    /// 面板内软键盘或输入法提交的文字。
    Text { slot: usize, text: String },
    /// 面板顶栏直接调整该屏幕属性。
    AdjustProp {
        slot: usize,
        kind: SpatialPanelPropKind,
        delta: i8,
    },
    /// 面板获得焦点（自动切换该屏幕为活动屏幕）。
    Focused { slot: usize },
    /// 用户关闭了该独立空间窗口（连接保留在主窗口中）。
    Closed { slot: usize },
}

/// 平台后端。输入相关方法默认不支持，后端按能力逐项实现。
pub trait PlatformBackend {
    fn info(&self) -> BackendInfo;
    fn permission(&self, permission: Permission) -> PermissionState;

    /// 主动向操作系统发起某项权限的登记与授权提示（例如 macOS 录屏与辅助功能）；返回当前是否已获授权。
    fn request_permission(&self, _permission: Permission) -> bool {
        false
    }

    /// 查询细粒度无障碍服务状态（区分真实连接、已启用未绑定、受限设置拒绝、入口不可用、未开启）。
    fn accessibility_status(&self) -> AccessibilityStatus {
        match self.permission(Permission::Accessibility) {
            PermissionState::Granted => AccessibilityStatus::Connected,
            PermissionState::Restricted => AccessibilityStatus::Restricted,
            PermissionState::Unsupported => AccessibilityStatus::Unavailable,
            PermissionState::Denied | PermissionState::NotDetermined => {
                AccessibilityStatus::NotEnabled
            }
        }
    }

    /// 尝试打开系统无障碍详情/列表或受限设置应用信息页，返回真实打开结果。
    fn open_accessibility_settings(&self) -> AccessibilityOpenResult {
        if self.request_permission(Permission::Accessibility) {
            AccessibilityOpenResult::OpenedSettings
        } else {
            AccessibilityOpenResult::Unavailable
        }
    }

    /// 权限/生命周期复查代际计数（Android `onResume`/焦点返回/无障碍绑定变化时递增，驱动 UI 立即复查）。
    fn permission_generation(&self) -> u64 {
        0
    }

    /// 读取本机当前主显示器的真实刷新率（Hz），不可用时返回 `None`。
    fn display_refresh_hz(&self) -> Option<u32> {
        None
    }

    /// 运行时识别到的设备。无法识别时返回 None，由上层按编译目标给出默认值。
    fn device_profile(&self) -> Option<DeviceProfile> {
        None
    }

    /// 剪贴板变化计数：每次剪贴板内容改变都会增加，用于低开销地检测变化。不支持时为 None。
    fn clipboard_change_count(&self) -> Option<u64> {
        None
    }

    /// 剪贴板中的文字。
    fn clipboard_text(&self) -> Option<String> {
        None
    }

    /// 把文字放入剪贴板。
    fn set_clipboard_text(&self, _text: &str) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 读取剪贴板中的 PNG 图片字节（若剪贴板为其他图片格式如 DIB/TIFF，后端可按需转换）。
    fn clipboard_png(&self) -> Option<Vec<u8>> {
        None
    }

    /// 把 PNG 图片字节放入剪贴板。
    fn set_clipboard_png(&self, _png: &[u8]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// H.264 编码器（尺寸、帧率、平均码率 bit/s）。
    fn h264_encoder(
        &self,
        _width: u32,
        _height: u32,
        _fps: u32,
        _bitrate: u32,
    ) -> Result<Box<dyn VideoEncoder>, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// H.264 解码器。
    fn h264_decoder(&self) -> Result<Box<dyn VideoDecoder>, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 开始采集显示器 `display` 的画面，宽度不超过 `max_width`（保持比例）。
    fn screen_stream(
        &self,
        _display: u32,
        _max_width: u32,
    ) -> Result<Box<dyn ScreenStream>, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 主显示器。
    fn main_display(&self) -> Option<ScreenRect> {
        self.displays()
            .into_iter()
            .find(|d| d.primary)
            .map(|d| d.rect)
    }

    /// 全部活动显示器。
    fn displays(&self) -> Vec<DisplayDesc> {
        Vec::new()
    }

    /// 创建输入注入器。
    fn input_injector(&self) -> Result<Box<dyn InputInjector>, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 开始全局捕获本机键鼠。
    fn capture_input(
        &self,
        _handler: CaptureHandler,
    ) -> Result<Box<dyn InputCapture>, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 把本机光标移到全局逻辑点。
    fn warp_pointer(&self, _x: f64, _y: f64) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 冻结或恢复本机光标（冻结时仍能捕获鼠标位移）。
    fn freeze_pointer(&self, _frozen: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 在系统默认浏览器中打开 HTTP/HTTPS 网址（移动端/头显通过原生 JNI / UIApplication 打开）。
    fn open_url(&self, _url: &str) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 返回当前操作系统配置的系统级 HTTP/HTTPS 代理地址（如 `http://127.0.0.1:7897`）。
    /// 桌面端通过系统设置/环境变量读取；Android/Quest 与 iOS 在此通过原生 API 返回，
    /// 使 GUI/移动进程在未设置 `HTTPS_PROXY` 环境变量时也能正常检查更新。
    fn system_http_proxy(&self) -> Option<String> {
        None
    }

    /// 请求显示或隐藏系统虚拟软键盘（手机、平板与 VR/XR 头显输入文字时使用）。
    fn set_soft_keyboard(&self, _visible: bool) {}

    /// 注册软键盘/输入法事件唤醒回调，确保移动/头显输入文字后立即唤醒界面事件循环。
    fn set_ime_waker(&self, _waker: std::sync::Arc<dyn Fn() + Send + Sync>) {}

    /// 取出并清空队列中待处理的平台原生软键盘/输入法事件。
    fn drain_ime_events(&self) -> Vec<PlatformImeEvent> {
        Vec::new()
    }

    /// 开启或关闭本机「隐私黑屏防窥」：让本机物理显示器变黑并阻止旁人通过本机键鼠攻击，
    /// 同时保持远端画面清晰采集与远端键鼠正常控制。本机按下紧急热键或断连时自动恢复。
    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 本机「隐私黑屏防窥」当前是否处于激活状态。
    fn privacy_screen_active(&self) -> bool {
        false
    }

    /// 立即熄灭本机物理显示器（用于解除远程控制后自动熄屏防窥）。
    fn sleep_display(&self) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 唤醒已熄灭的物理显示器（用于远端重新连接时立刻恢复帧采集）。
    fn wake_display(&self) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 应用或清除本机系统级修饰键映射（全部默认时还原为系统原生）。
    ///
    /// - macOS：通过 `hidutil property --set UserKeyMapping` 在内核 HID 层零延迟生效；
    /// - Windows：通过独立 `WH_KEYBOARD_LL` 低级钩子在本地操作时改写（远控期间自动让路，退出即卸载）；
    /// - Linux X11：通过 `setxkbmap -option` 生效；Wayland 与移动端返回 `Unsupported`。
    fn set_local_keymap(&self, _spec: LocalKeymapSpec) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 执行受控系统级操作（锁屏、休眠、重启、关机、安全注意序列 `Ctrl+Alt+Del`）。
    fn perform_system_action(&self, _action: SystemAction) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 读取系统默认输出设备的主音量与静音状态。
    fn system_volume(&self) -> Option<AudioVolume> {
        None
    }

    /// 修改系统默认输出设备的主音量百分比（`0..=100`）和/或静音状态，返回更新后的状态。
    fn set_system_volume(
        &self,
        _percent: Option<u8>,
        _muted: Option<bool>,
    ) -> Result<AudioVolume, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 打开系统输出环回音频采集（48 kHz 立体声 `i16` PCM）。
    fn audio_capture(&self) -> Result<Box<dyn AudioCapture>, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 打开低延迟音频播放输出（48 kHz 立体声 `i16` PCM）。
    fn audio_playback(&self) -> Result<Box<dyn AudioPlayback>, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 停止当前屏幕共享采集服务（Android / Meta Quest 停止 `MediaProjection` 前台服务；其他平台默认无操作）。
    fn stop_screen_capture(&self) {}

    /// 调起系统安装包安装器安装已校验的本地更新包（Android / Meta Quest APK）；其他平台返回 `Unsupported`。
    fn install_package(&self, _path: &str) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 保持前台屏幕常亮（移动/头显长时间观看远程桌面防休眠）。
    fn set_keep_screen_on(&self, _enabled: bool) {}

    /// 取出外接鼠标与头显手柄桥接事件队列。
    fn drain_platform_input_events(&self) -> Vec<PlatformInputEvent> {
        Vec::new()
    }

    /// 是否支持调起原生文件选择器上传本机文件（Android / Quest `ACTION_OPEN_DOCUMENT`）。
    fn supports_file_picker(&self) -> bool {
        false
    }

    /// 调起系统文件选择器选取待上传的本机文件（结果通过 [`Self::drain_picked_files`] 异步返回）。
    fn open_file_picker(&self) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 取出用户在系统文件选择器中选定的本地文件路径列表。
    fn drain_picked_files(&self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }

    /// 用系统默认应用打开本机已下载文件（Android / Quest 经安全 `ContentProvider` 授权只读打开）。
    fn open_local_file(&self, _path: &str) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 是否支持在 3D 空间 / 多窗口环境中弹出独立的远程屏幕面板（Meta Quest Horizon OS / Android 多窗）。
    fn supports_spatial_panels(&self) -> bool {
        false
    }

    /// 为指定槽位弹出独立的 3D 空间屏幕窗口。
    fn open_spatial_panel(&self, _slot: usize, _title: &str) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// 关闭指定槽位的独立空间窗口。
    fn close_spatial_panel(&self, _slot: usize) {}

    /// 关闭全部独立空间窗口。
    fn close_all_spatial_panels(&self) {}

    /// 指定槽位的独立空间窗口当前是否已打开。
    fn is_spatial_panel_open(&self, _slot: usize) -> bool {
        false
    }

    /// 更新指定独立空间窗口的标题、状态摘要与画面调校属性。
    fn update_spatial_panel_meta(
        &self,
        _slot: usize,
        _title: &str,
        _subtitle: &str,
        _props: SpatialPanelProps,
    ) {
    }

    /// 向已打开的独立空间窗口推送一帧 BGRA 画面；仅当窗口真实接纳并写入成功时返回 `true`。
    fn push_spatial_panel_frame(
        &self,
        _slot: usize,
        _width: u32,
        _height: u32,
        _bgra: &[u8],
    ) -> bool {
        false
    }

    /// 向已打开的独立空间窗口按稀疏脏矩形局部推送 BGRA 画面（减少 Quest 整帧转换与上传开销）；
    /// 未覆写的后端默认回退到 [`Self::push_spatial_panel_frame`]。
    fn push_spatial_panel_frame_rects(
        &self,
        slot: usize,
        width: u32,
        height: u32,
        bgra: &[u8],
        _dirty_rects: &[(u32, u32, u32, u32)],
    ) -> bool {
        self.push_spatial_panel_frame(slot, width, height, bgra)
    }

    /// 取出全部独立空间窗口回传的指针、按键、属性微调与关闭事件。
    fn drain_spatial_panel_events(&self) -> Vec<SpatialPanelEvent> {
        Vec::new()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct UnsupportedBackend {
    info: BackendInfo,
}

impl UnsupportedBackend {
    pub const fn new(name: &'static str) -> Self {
        Self {
            info: BackendInfo::unimplemented(name),
        }
    }
}

impl PlatformBackend for UnsupportedBackend {
    fn info(&self) -> BackendInfo {
        self.info
    }

    fn permission(&self, _permission: Permission) -> PermissionState {
        PermissionState::Unsupported
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_profiles_recognize_quest_phones_and_tablets() {
        let q = DeviceProfile::from_android("Oculus", "Quest 3", "default");
        assert_eq!(q.form, FormFactor::Headset);
        assert_eq!(q.os_label, "Meta Horizon OS");
        assert_eq!(q.model.as_deref(), Some("Meta Quest 3"));
        assert_eq!(
            DeviceProfile::from_android("Meta", "Quest 3S", "").form,
            FormFactor::Headset
        );
        let pico = DeviceProfile::from_android("Pico", "PICO 4 Ultra", "default");
        assert_eq!(pico.form, FormFactor::Headset);
        assert_eq!(pico.os_label, "PICO OS");
        assert_eq!(pico.model.as_deref(), Some("PICO 4 Ultra"));
        let vive = DeviceProfile::from_android("HTC", "VIVE XR Elite", "default");
        assert_eq!(vive.form, FormFactor::Headset);
        assert_eq!(vive.os_label, "VIVE XR");
        let axr = DeviceProfile::from_android("Samsung", "Project XR", "xr");
        assert_eq!(axr.form, FormFactor::Headset);
        assert_eq!(axr.os_label, "Android XR");
        let phone = DeviceProfile::from_android("Google", "Pixel 8", "default");
        assert_eq!(
            (phone.form, phone.model.as_deref()),
            (FormFactor::Phone, Some("Pixel 8"))
        );
        assert_eq!(
            DeviceProfile::from_android("samsung", "SM-X710", "tablet").form,
            FormFactor::Tablet
        );
        assert_eq!(
            DeviceProfile::from_android("Meta", "Ray-Ban", "").form,
            FormFactor::Phone
        );
    }

    #[test]
    fn unsupported_backend_never_claims_capabilities_or_permissions() {
        let backend = UnsupportedBackend::new("test");
        assert_eq!(backend.info(), BackendInfo::unimplemented("test"));
        assert!(!backend.info().capabilities.capture);
        assert_eq!(
            backend.permission(Permission::ScreenCapture),
            PermissionState::Unsupported
        );
    }
}
