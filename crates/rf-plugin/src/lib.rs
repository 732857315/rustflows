//! 插件接口与插件宿主（README §3.3）。
//!
//! 产品功能以插件形式接入同一程序：远程桌面、软件 KVM、SSH 终端、剪贴板与文件、
//! 远程音频、诊断等各是一个插件。插件在编译期静态链接，由 cargo feature 选择，
//! 各平台的编译预设决定包含哪些插件；不在运行时加载外部代码。
//!
//! 插件可以提供：
//!
//! - 清单（[`Manifest`]）：标识、名称、实现状态、使用的会话能力、支持的平台；
//! - 页面：用声明式 [`View`] 描述，统一 UI 负责渲染，所有平台外观一致；
//! - 命令行子命令（桌面平台）。
//!
//! 身份、配对、网络、授权与审计属于核心，不是插件；插件只能通过核心提供的接口工作。

use std::collections::BTreeSet;
use std::io::{self, Write};

pub use rf_platform::Os;
pub use rf_proto::{Capability, CapabilitySet};
pub use rf_ui_core::{
    ActionId, ArrangeScreen, ArrangeView, Badge, Block, DeviceKind, FieldId, Item, Key, KeyInput,
    Modifiers, PageIcon, PageId, PageSpec, TermRun, TerminalView, Tile, Tone, UiHost,
    VideoGridTile, VideoInput, VideoSurface, View, Waker,
};

/// 插件的实现状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Maturity {
    /// 可用。
    Ready,
    /// 已登记接口，功能尚未实现。
    NotImplemented,
}

impl Maturity {
    /// 显示文字。
    pub const fn label(self) -> &'static str {
        match self {
            Maturity::Ready => "可用",
            Maturity::NotImplemented => "尚未实现",
        }
    }
}

/// 插件清单。
#[derive(Debug, Clone)]
pub struct Manifest {
    /// 全局唯一标识，例如 `rustflows.desktop`。
    pub id: &'static str,
    /// 显示名称。
    pub name: &'static str,
    /// 一句话说明。
    pub summary: &'static str,
    /// 实现状态。
    pub maturity: Maturity,
    /// 插件的会话使用的能力（README §11.2），用于授权与审计展示。
    pub capabilities: CapabilitySet,
    /// 支持的操作系统。宿主拒绝在不支持的系统上加载。
    pub platforms: &'static [Os],
}

/// 全部平台。
pub const ALL_PLATFORMS: &[Os] = &Os::ALL;

/// 桌面平台。
pub const DESKTOP_PLATFORMS: &[Os] = &[Os::MacOs, Os::Windows, Os::Linux];

/// 插件提供的命令行子命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    /// 子命令名。
    pub name: &'static str,
    /// 说明。
    pub summary: &'static str,
}

/// 命令执行结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandOutcome {
    /// 成功。
    Success,
    /// 执行了但结果为失败。
    Failure,
}

/// 插件接口。除 [`Plugin::manifest`] 外都有默认实现，插件只需实现自己用到的部分。
pub trait Plugin {
    /// 清单。
    fn manifest(&self) -> &Manifest;

    /// 插件提供的页面。
    fn pages(&self) -> Vec<PageSpec> {
        Vec::new()
    }

    /// 页面内容。
    fn view(&mut self, _page: PageId) -> View {
        View::new()
    }

    /// 处理页面内的操作。
    fn act(&mut self, _page: PageId, _action: ActionId) {}

    /// 插件提供的命令行子命令。
    fn commands(&self) -> Vec<CommandSpec> {
        Vec::new()
    }

    /// 执行子命令，输出写到 `out`。
    fn run_command(
        &mut self,
        _name: &str,
        _args: &[String],
        _out: &mut dyn Write,
    ) -> io::Result<CommandOutcome> {
        Ok(CommandOutcome::Failure)
    }

    /// 启动。宿主按注册顺序调用。
    fn start(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// 定期驱动。
    fn tick(&mut self, _now_ms: u64) {}

    /// 停止。宿主逆序调用。
    fn stop(&mut self) {}

    /// 页面中的输入框被编辑。
    fn field_changed(&mut self, _page: PageId, _field: FieldId, _value: String) {}

    /// 页面中的终端收到键盘输入。
    fn key_input(&mut self, _page: PageId, _input: KeyInput) {}

    /// 页面中的终端可显示的行列数变化。
    fn terminal_resize(&mut self, _page: PageId, _cols: u16, _rows: u16) {}

    /// 宿主转交的唤醒器：插件有新内容（例如远端输出）时调用，界面会尽快重绘。
    fn set_waker(&mut self, _waker: Waker) {}

    /// 屏幕排列中拖动一组屏幕。
    fn arrange_drag(&mut self, _page: PageId, _group: u32, _dx: f64, _dy: f64) {}

    /// 屏幕排列中松开拖动的组。
    fn arrange_drop(&mut self, _page: PageId, _group: u32) {}

    /// 页面中视频画面上的输入。
    fn video_input(&mut self, _page: PageId, _input: VideoInput) {}

    /// 文件被拖放到窗口中，当前页面属于本插件。
    fn files_dropped(&mut self, _page: PageId, _paths: Vec<std::path::PathBuf>) {}

    /// 是否需要用户立即处理（例如同意请求）。返回 true 时界面切换到本插件的第一个页面。
    /// 应只在新情况出现时返回一次 true。
    fn wants_attention(&mut self) -> bool {
        false
    }

    /// 宿主“设置”页中本插件的一节：标题与内容。没有可设置的内容时返回 None。
    fn settings(&mut self) -> Option<(String, View)> {
        None
    }

    /// 设置页中本插件那一节的操作。
    fn settings_act(&mut self, _action: ActionId) {}

    /// 设置页中本插件那一节的输入框被编辑。
    fn settings_field(&mut self, _field: FieldId, _value: String) {}
}

/// 构建宿主失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostError {
    /// 插件标识重复。
    #[error("插件标识重复：{0}")]
    DuplicatePlugin(&'static str),
    /// 页面标识重复。
    #[error("页面标识重复：{0}")]
    DuplicatePage(&'static str),
    /// 子命令重复或与保留命令冲突。
    #[error("子命令重复或与保留命令冲突：{0}")]
    DuplicateCommand(&'static str),
    /// 插件不支持当前操作系统。
    #[error("插件 {plugin} 不支持 {os}")]
    Unsupported {
        /// 插件标识。
        plugin: &'static str,
        /// 当前系统。
        os: &'static str,
    },
    #[error("插件 {plugin} 启动失败：{message}")]
    Lifecycle {
        plugin: &'static str,
        message: String,
    },
}

/// 宿主内置页面：概览。
pub const SETTINGS: PageId = PageId("settings");
/// 宿主内置页面：设备。
pub const DEVICES: PageId = PageId("devices");

/// 宿主构建器。
pub struct HostBuilder {
    product: String,
    version: String,
    os: Os,
    info: Vec<(String, String)>,
    reserved: Vec<&'static str>,
    plugins: Vec<Box<dyn Plugin>>,
}

impl std::fmt::Debug for HostBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostBuilder")
            .field("product", &self.product)
            .field("plugins", &self.plugins.len())
            .finish_non_exhaustive()
    }
}

impl HostBuilder {
    /// 本机信息，显示在概览页。
    #[must_use]
    pub fn info(mut self, rows: Vec<(String, String)>) -> Self {
        self.info = rows;
        self
    }

    /// 程序自身占用的子命令名，插件不能使用。
    #[must_use]
    pub fn reserved_commands(mut self, names: &[&'static str]) -> Self {
        self.reserved.extend_from_slice(names);
        self
    }

    /// 加入一个插件。
    #[must_use]
    pub fn plugin(mut self, plugin: Box<dyn Plugin>) -> Self {
        self.plugins.push(plugin);
        self
    }

    /// 校验并构建宿主。
    pub fn build(self) -> Result<Host, HostError> {
        let mut ids = BTreeSet::new();
        let mut pages: BTreeSet<&'static str> = [SETTINGS.0, DEVICES.0].into_iter().collect();
        let mut commands: BTreeSet<&'static str> = self.reserved.iter().copied().collect();
        for p in &self.plugins {
            let m = p.manifest();
            if !ids.insert(m.id) {
                return Err(HostError::DuplicatePlugin(m.id));
            }
            if !m.platforms.contains(&self.os) {
                return Err(HostError::Unsupported {
                    plugin: m.id,
                    os: self.os.name(),
                });
            }
            for page in p.pages() {
                if !pages.insert(page.id.0) {
                    return Err(HostError::DuplicatePage(page.id.0));
                }
            }
            for c in p.commands() {
                if !commands.insert(c.name) {
                    return Err(HostError::DuplicateCommand(c.name));
                }
            }
        }
        Ok(Host {
            product: self.product,
            version: self.version,
            info: self.info,
            plugins: self.plugins,
            started: false,
            settings_owner: std::collections::BTreeMap::new(),
        })
    }
}

/// 插件宿主：汇总插件的页面与命令，并实现 [`UiHost`] 供统一 UI 使用。
pub struct Host {
    product: String,
    version: String,
    info: Vec<(String, String)>,
    plugins: Vec<Box<dyn Plugin>>,
    started: bool,
    /// 设置页中各操作与输入框属于哪个插件（构建设置页时记录）。
    settings_owner: std::collections::BTreeMap<&'static str, usize>,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("product", &self.product)
            .field(
                "plugins",
                &self
                    .plugins
                    .iter()
                    .map(|p| p.manifest().id)
                    .collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

fn maturity_badge(m: Maturity) -> Badge {
    let tone = match m {
        Maturity::Ready => Tone::Positive,
        Maturity::NotImplemented => Tone::Neutral,
    };
    Badge::new(m.label(), tone)
}

impl Host {
    /// 开始构建宿主。
    pub fn builder(product: impl Into<String>, version: impl Into<String>, os: Os) -> HostBuilder {
        HostBuilder {
            product: product.into(),
            version: version.into(),
            os,
            info: Vec::new(),
            reserved: Vec::new(),
            plugins: Vec::new(),
        }
    }

    /// 已加载插件的清单。
    pub fn manifests(&self) -> impl Iterator<Item = &Manifest> {
        self.plugins.iter().map(|p| p.manifest())
    }

    /// 插件提供的全部子命令。
    pub fn commands(&self) -> Vec<CommandSpec> {
        self.plugins.iter().flat_map(|p| p.commands()).collect()
    }

    pub fn start(&mut self) -> Result<(), HostError> {
        if self.started {
            return Ok(());
        }
        for index in 0..self.plugins.len() {
            if let Err(error) = self.plugins[index].start() {
                let plugin = self.plugins[index].manifest().id;
                for loaded in self.plugins[..index].iter_mut().rev() {
                    loaded.stop();
                }
                return Err(HostError::Lifecycle {
                    plugin,
                    message: error.to_string(),
                });
            }
        }
        self.started = true;
        Ok(())
    }

    pub fn tick(&mut self, now_ms: u64) {
        if self.started {
            for plugin in &mut self.plugins {
                plugin.tick(now_ms);
            }
        }
    }

    pub fn stop(&mut self) {
        if self.started {
            for plugin in self.plugins.iter_mut().rev() {
                plugin.stop();
            }
            self.started = false;
        }
    }

    /// 执行插件子命令。没有插件提供该命令时返回 None。
    pub fn run_command(
        &mut self,
        name: &str,
        args: &[String],
        out: &mut dyn Write,
    ) -> Option<io::Result<CommandOutcome>> {
        let plugin = self
            .plugins
            .iter_mut()
            .find(|p| p.commands().iter().any(|c| c.name == name))?;
        Some(plugin.run_command(name, args, out))
    }

    fn owner(&mut self, page: PageId) -> Option<&mut Box<dyn Plugin>> {
        self.plugins
            .iter_mut()
            .find(|p| p.pages().iter().any(|s| s.id == page))
    }

    /// 设置页：各插件的设置，然后是关于本机与插件列表。
    fn settings(&mut self) -> View {
        let mut view = View::new();
        let mut owner = std::collections::BTreeMap::new();
        for (i, p) in self.plugins.iter_mut().enumerate() {
            let Some((title, section)) = p.settings() else {
                continue;
            };
            for block in &section.blocks {
                match block {
                    Block::Button { action, .. } | Block::Toggle { action, .. } => {
                        owner.insert(action.0, i);
                    }
                    Block::Notice { actions, .. } => {
                        for (_, a, _) in actions {
                            owner.insert(a.0, i);
                        }
                    }
                    Block::Field { id, submit, .. } => {
                        owner.insert(id.0, i);
                        if let Some(a) = submit {
                            owner.insert(a.0, i);
                        }
                    }
                    Block::Empty {
                        button: Some((_, Some(a))),
                        ..
                    } => {
                        owner.insert(a.0, i);
                    }
                    _ => {}
                }
            }
            view = view.section(title);
            view.blocks.extend(section.blocks);
        }
        self.settings_owner = owner;
        let fields = self
            .info
            .iter()
            .map(|(label, value)| Item::Field {
                label: label.clone(),
                value: value.clone(),
            })
            .collect();
        let plugins = self
            .manifests()
            .map(|m| Item::Status {
                title: m.name.to_owned(),
                badge: maturity_badge(m.maturity),
                detail: m.summary.to_owned(),
            })
            .collect();
        view.section("关于")
            .card(None, fields)
            .card(Some("功能模块"), plugins)
    }

    fn devices(&self) -> View {
        View::new().empty(
            "还没有其他设备",
            "在本机用 git 或 gh 登录 GitHub / Gitee 后，同一账号的设备会出现在这里。",
            None,
        )
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop();
    }
}

impl UiHost for Host {
    fn product(&self) -> String {
        self.product.clone()
    }

    fn version(&self) -> String {
        self.version.clone()
    }

    fn pages(&self) -> Vec<PageSpec> {
        let mut pages: Vec<PageSpec> = self.plugins.iter().flat_map(|p| p.pages()).collect();
        // 没有插件提供设备页时显示内置的设备页。
        if !pages.iter().any(|p| p.icon == PageIcon::Devices) {
            pages.push(PageSpec {
                id: DEVICES,
                title: "设备".to_owned(),
                order: 0,
                icon: PageIcon::Devices,
            });
        }
        pages.push(PageSpec {
            id: SETTINGS,
            title: "设置".to_owned(),
            order: 1000,
            icon: PageIcon::Settings,
        });
        pages.sort_by_key(|p| p.order);
        pages
    }

    fn view(&mut self, page: PageId) -> View {
        match page {
            SETTINGS => self.settings(),
            DEVICES => self.devices(),
            other => match self.owner(other) {
                Some(p) => p.view(other),
                None => View::new().text("页面不存在。"),
            },
        }
    }

    fn act(&mut self, page: PageId, action: ActionId) {
        if page == SETTINGS {
            if self.settings_owner.is_empty() {
                let _ = self.settings();
            }
            if let Some(&i) = self.settings_owner.get(action.0)
                && let Some(p) = self.plugins.get_mut(i)
            {
                p.settings_act(action);
            }
            return;
        }
        if let Some(p) = self.owner(page) {
            p.act(page, action);
        }
    }

    fn tick(&mut self, now_ms: u64) {
        Host::tick(self, now_ms);
    }

    fn field_changed(&mut self, page: PageId, field: FieldId, value: String) {
        if page == SETTINGS {
            if self.settings_owner.is_empty() {
                let _ = self.settings();
            }
            if let Some(&i) = self.settings_owner.get(field.0)
                && let Some(p) = self.plugins.get_mut(i)
            {
                p.settings_field(field, value);
            }
            return;
        }
        if let Some(p) = self.owner(page) {
            p.field_changed(page, field, value);
        }
    }

    fn key_input(&mut self, page: PageId, input: KeyInput) {
        if let Some(p) = self.owner(page) {
            p.key_input(page, input);
        }
    }

    fn terminal_resize(&mut self, page: PageId, cols: u16, rows: u16) {
        if let Some(p) = self.owner(page) {
            p.terminal_resize(page, cols, rows);
        }
    }

    fn set_waker(&mut self, waker: Waker) {
        for p in &mut self.plugins {
            p.set_waker(waker.clone());
        }
    }

    fn arrange_drag(&mut self, page: PageId, group: u32, dx: f64, dy: f64) {
        if let Some(p) = self.owner(page) {
            p.arrange_drag(page, group, dx, dy);
        }
    }

    fn arrange_drop(&mut self, page: PageId, group: u32) {
        if let Some(p) = self.owner(page) {
            p.arrange_drop(page, group);
        }
    }

    fn video_input(&mut self, page: PageId, input: VideoInput) {
        if let Some(p) = self.owner(page) {
            p.video_input(page, input);
        }
    }

    fn files_dropped(&mut self, page: PageId, paths: Vec<std::path::PathBuf>) {
        if let Some(p) = self.owner(page) {
            p.files_dropped(page, paths);
        }
    }

    fn attention(&mut self) -> Option<PageId> {
        self.plugins.iter_mut().find_map(|p| {
            if p.wants_attention() {
                p.pages().first().map(|s| s.id)
            } else {
                None
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Demo {
        manifest: Manifest,
        clicks: u32,
        toggles: u32,
    }

    /// 只有设置、没有页面的插件。
    struct SettingsOnly(Demo);

    impl Plugin for SettingsOnly {
        fn manifest(&self) -> &Manifest {
            &self.0.manifest
        }
        fn settings(&mut self) -> Option<(String, View)> {
            self.0.settings()
        }
        fn settings_act(&mut self, action: ActionId) {
            self.0.settings_act(action);
        }
    }

    /// 提供设备页的插件。
    struct DevicesDemo(Demo);

    impl Plugin for DevicesDemo {
        fn manifest(&self) -> &Manifest {
            &self.0.manifest
        }
        fn pages(&self) -> Vec<PageSpec> {
            vec![PageSpec {
                id: PageId("my-devices"),
                title: "设备".into(),
                order: 0,
                icon: PageIcon::Devices,
            }]
        }
    }

    const PAGE: PageId = PageId("demo");
    const CLICK: ActionId = ActionId("click");

    fn demo(id: &'static str, platforms: &'static [Os]) -> Box<dyn Plugin> {
        Box::new(Demo {
            manifest: Manifest {
                id,
                name: "演示",
                summary: "测试用插件",
                maturity: Maturity::Ready,
                capabilities: CapabilitySet::EMPTY.with(Capability::View),
                platforms,
            },
            clicks: 0,
            toggles: 0,
        })
    }

    impl Plugin for Demo {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
        fn pages(&self) -> Vec<PageSpec> {
            vec![PageSpec {
                id: PAGE,
                title: "演示".into(),
                order: 50,
                icon: PageIcon::Generic,
            }]
        }
        fn view(&mut self, _page: PageId) -> View {
            View::new().text(format!("点击 {} 次", self.clicks))
        }
        fn act(&mut self, _page: PageId, action: ActionId) {
            if action == CLICK {
                self.clicks += 1;
            }
        }
        fn settings(&mut self) -> Option<(String, View)> {
            let action = if self.manifest.id == "demo" {
                ActionId("toggle-demo")
            } else {
                ActionId("toggle-other")
            };
            Some((
                self.manifest.name.to_owned(),
                View::new().toggle(
                    format!("开关 {}：{}", self.manifest.id, self.toggles),
                    "",
                    self.toggles % 2 == 1,
                    action,
                ),
            ))
        }
        fn settings_act(&mut self, _action: ActionId) {
            self.toggles += 1;
        }
        fn commands(&self) -> Vec<CommandSpec> {
            vec![CommandSpec {
                name: "demo",
                summary: "演示命令",
            }]
        }
        fn run_command(
            &mut self,
            _name: &str,
            args: &[String],
            out: &mut dyn Write,
        ) -> io::Result<CommandOutcome> {
            writeln!(out, "参数 {}", args.len())?;
            Ok(CommandOutcome::Success)
        }
    }

    fn host(plugins: Vec<Box<dyn Plugin>>) -> Result<Host, HostError> {
        plugins
            .into_iter()
            .fold(
                Host::builder("RustFlows", "0.0.0", Os::current()),
                |b, p| b.plugin(p),
            )
            .reserved_commands(&["info"])
            .build()
    }

    #[test]
    fn plugin_pages_actions_and_commands_are_routed() {
        let mut h = host(vec![demo("demo", ALL_PLATFORMS)]).unwrap();
        let ids: Vec<_> = h.pages().iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![DEVICES, PAGE, SETTINGS]);
        h.act(PAGE, CLICK);
        assert_eq!(h.view(PAGE), View::new().text("点击 1 次"));

        let mut out = Vec::new();
        let r = h
            .run_command("demo", &["x".into()], &mut out)
            .unwrap()
            .unwrap();
        assert_eq!(r, CommandOutcome::Success);
        assert_eq!(String::from_utf8(out).unwrap(), "参数 1\n");
        assert!(h.run_command("nope", &[], &mut Vec::new()).is_none());
    }

    #[test]
    fn settings_collects_plugin_sections_and_routes_their_actions() {
        let other = Demo {
            manifest: Manifest {
                id: "other",
                name: "另一个",
                summary: "",
                maturity: Maturity::Ready,
                capabilities: CapabilitySet::EMPTY,
                platforms: ALL_PLATFORMS,
            },
            clicks: 0,
            toggles: 0,
        };
        let mut h = host(vec![
            demo("demo", ALL_PLATFORMS),
            Box::new(SettingsOnly(other)),
        ])
        .unwrap();
        let v = h.view(SETTINGS);
        let text = format!("{v:?}");
        assert!(text.contains("演示") && text.contains("可用") && text.contains("关于"));
        // 第一个插件的设置开关只交给第一个插件。
        h.act(SETTINGS, ActionId("toggle-demo"));
        h.act(SETTINGS, ActionId("toggle-demo"));
        h.act(SETTINGS, ActionId("toggle-other"));
        let v = format!("{:?}", h.view(SETTINGS));
        assert!(
            v.contains("开关 demo：2") && v.contains("开关 other：1"),
            "{v}"
        );
    }

    #[test]
    fn builtin_devices_page_yields_to_a_plugin_devices_page() {
        let mut d = Demo {
            manifest: Manifest {
                id: "dev",
                name: "设备",
                summary: "",
                maturity: Maturity::Ready,
                capabilities: CapabilitySet::EMPTY,
                platforms: ALL_PLATFORMS,
            },
            clicks: 0,
            toggles: 0,
        };
        d.manifest.id = "dev";
        let h = host(vec![Box::new(DevicesDemo(d))]).unwrap();
        let ids: Vec<_> = h.pages().iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![PageId("my-devices"), SETTINGS]);
    }

    #[test]
    fn conflicts_are_rejected() {
        assert_eq!(
            host(vec![demo("a", ALL_PLATFORMS), demo("a", ALL_PLATFORMS)]).unwrap_err(),
            HostError::DuplicatePlugin("a")
        );
        assert_eq!(
            host(vec![demo("a", ALL_PLATFORMS), demo("b", ALL_PLATFORMS)]).unwrap_err(),
            HostError::DuplicatePage("demo")
        );
        let other_os: &'static [Os] = if Os::current() == Os::Ios {
            &[Os::Android]
        } else {
            &[Os::Ios]
        };
        assert!(matches!(
            host(vec![demo("a", other_os)]).unwrap_err(),
            HostError::Unsupported { plugin: "a", .. }
        ));
    }

    #[test]
    fn reserved_commands_cannot_be_taken() {
        struct Taker(Manifest);
        impl Plugin for Taker {
            fn manifest(&self) -> &Manifest {
                &self.0
            }
            fn commands(&self) -> Vec<CommandSpec> {
                vec![CommandSpec {
                    name: "info",
                    summary: "",
                }]
            }
        }
        let p = Taker(Manifest {
            id: "taker",
            name: "",
            summary: "",
            maturity: Maturity::Ready,
            capabilities: CapabilitySet::EMPTY,
            platforms: ALL_PLATFORMS,
        });
        assert_eq!(
            host(vec![Box::new(p)]).unwrap_err(),
            HostError::DuplicateCommand("info")
        );
    }

    struct Lifecycle {
        manifest: Manifest,
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        fail: bool,
    }

    impl Plugin for Lifecycle {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }

        fn start(&mut self) -> io::Result<()> {
            self.log
                .lock()
                .unwrap()
                .push(format!("start:{}", self.manifest.id));
            if self.fail {
                return Err(io::Error::other("injected start failure"));
            }
            Ok(())
        }

        fn tick(&mut self, _now_ms: u64) {
            self.log
                .lock()
                .unwrap()
                .push(format!("tick:{}", self.manifest.id));
        }

        fn stop(&mut self) {
            self.log
                .lock()
                .unwrap()
                .push(format!("stop:{}", self.manifest.id));
        }
    }

    fn lifecycle(
        id: &'static str,
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        fail: bool,
    ) -> Box<dyn Plugin> {
        Box::new(Lifecycle {
            manifest: Manifest {
                id,
                name: id,
                summary: "",
                maturity: Maturity::Ready,
                capabilities: CapabilitySet::EMPTY,
                platforms: ALL_PLATFORMS,
            },
            log,
            fail,
        })
    }

    #[test]
    fn lifecycle_starts_ticks_and_stops_in_reverse_order() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut host = host(vec![
            lifecycle("a", log.clone(), false),
            lifecycle("b", log.clone(), false),
        ])
        .unwrap();
        host.start().unwrap();
        host.start().unwrap();
        host.tick(10);
        host.stop();
        host.stop();
        assert_eq!(
            *log.lock().unwrap(),
            ["start:a", "start:b", "tick:a", "tick:b", "stop:b", "stop:a"]
        );
    }

    #[test]
    fn failed_start_rolls_back_started_plugins() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut host = host(vec![
            lifecycle("a", log.clone(), false),
            lifecycle("b", log.clone(), true),
        ])
        .unwrap();
        assert!(matches!(
            host.start(),
            Err(HostError::Lifecycle { plugin: "b", .. })
        ));
        assert_eq!(*log.lock().unwrap(), ["start:a", "start:b", "stop:a"]);
        host.tick(1);
        host.stop();
        assert_eq!(log.lock().unwrap().len(), 3);
    }
}
