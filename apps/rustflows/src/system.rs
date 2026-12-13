//! 系统维护内置插件：开机自动启动（macOS/Windows/Linux）与 GitHub Releases 版本更新。
//!
//! - 不单独占用侧边栏导航；
//! - 向「设置 → 常规与共享」贡献开机自动启动与静默后台被控模式开关；
//! - 向「设置 → 关于」顶部贡献 GitHub 版本检查、更新日志、SHA-256 校验下载与发布页跳转；
//! - 提供命令行子命令 `rustflows check-update`，无图形服务器同样可用。

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc;

use rf_plugin::{
    ActionId, AppBus, Badge, CapabilitySet, CommandOutcome, CommandSpec, Item, Manifest, Maturity,
    Plugin, Tone, ToolbarAction, View, Waker,
};

use rf_session::autostart::{self, AutostartStatus, LaunchMode};
use crate::updater::{
    self, CURRENT_VERSION, CheckOutcome, DownloadResult, ReleaseInfo, UpdatePrefs,
};

const MANIFEST: Manifest = Manifest {
    id: "rustflows.system",
    name: "启动与更新",
    summary: "支持 macOS / Windows / Linux 开机自动启动，以及通过 GitHub Releases 检查与校验下载新版本。",
    maturity: Maturity::Ready,
    capabilities: CapabilitySet::EMPTY,
    platforms: rf_plugin::ALL_PLATFORMS,
};

const TOGGLE_AUTOSTART: ActionId = ActionId("sys-autostart");
const TOGGLE_AUTOSTART_AGENT: ActionId = ActionId("sys-autostart-agent");
const TOGGLE_AUTO_CHECK: ActionId = ActionId("sys-update-auto");
const CHECK_UPDATE: ActionId = ActionId("sys-update-check");
const DOWNLOAD_UPDATE: ActionId = ActionId("sys-update-download");
const OPEN_RELEASE_URL: ActionId = ActionId("sys-update-open-url");
const OPEN_UPDATES_DIR: ActionId = ActionId("sys-update-open-dir");

#[derive(Debug, Default)]
enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate {
        latest: String,
    },
    NoReleaseYet,
    Available(Box<ReleaseInfo>),
    Downloading(Box<ReleaseInfo>),
    Downloaded {
        info: Box<ReleaseInfo>,
        result: DownloadResult,
    },
    Error(String),
}

struct SystemPlugin {
    data_dir: PathBuf,
    bus: AppBus,
    waker: Option<Waker>,
    autostart: AutostartStatus,
    autostart_error: Option<String>,
    prefs: UpdatePrefs,
    repo: String,
    update_state: UpdateState,
    auto_checked: bool,
    silent_check: bool,
    check_rx: Option<mpsc::Receiver<Result<CheckOutcome, String>>>,
    download_rx: Option<mpsc::Receiver<Result<DownloadResult, String>>>,
}

pub(crate) fn plugin(data_dir: PathBuf, bus: AppBus) -> Box<dyn Plugin> {
    let prefs = UpdatePrefs::load(&data_dir);
    Box::new(SystemPlugin {
        data_dir,
        bus,
        waker: None,
        autostart: autostart::status(),
        autostart_error: None,
        prefs,
        repo: updater::configured_repo(),
        update_state: UpdateState::Idle,
        auto_checked: false,
        silent_check: false,
        check_rx: None,
        download_rx: None,
    })
}

impl SystemPlugin {
    fn start_check(&mut self, silent: bool) {
        if self.check_rx.is_some() {
            return;
        }
        self.silent_check = silent;
        if !silent {
            self.update_state = UpdateState::Checking;
        }
        let repo = self.repo.clone();
        let waker = self.waker.clone();
        let (tx, rx) = mpsc::channel();
        self.check_rx = Some(rx);
        std::thread::Builder::new()
            .name("rf-update-check".into())
            .spawn(move || {
                let res = updater::check_latest(&repo, CURRENT_VERSION);
                let _ = tx.send(res);
                if let Some(w) = waker {
                    w();
                }
            })
            .ok();
    }

    fn start_download(&mut self) {
        if self.download_rx.is_some() {
            return;
        }
        let info = match &self.update_state {
            UpdateState::Available(info) => (**info).clone(),
            _ => return,
        };
        self.update_state = UpdateState::Downloading(Box::new(info.clone()));
        let dest = updater::updates_dir(&self.data_dir);
        let waker = self.waker.clone();
        let (tx, rx) = mpsc::channel();
        self.download_rx = Some(rx);
        self.bus.toast("正在从 GitHub 下载更新包…");
        std::thread::Builder::new()
            .name("rf-update-download".into())
            .spawn(move || {
                let res = updater::download_release(&info, &dest);
                let _ = tx.send(res);
                if let Some(w) = waker {
                    w();
                }
            })
            .ok();
    }

    fn poll_jobs(&mut self) {
        if let Some(rx) = &self.check_rx {
            match rx.try_recv() {
                Ok(Ok(outcome)) => {
                    self.check_rx = None;
                    let silent = self.silent_check;
                    match outcome {
                        CheckOutcome::Available(info) => {
                            let tag = info.tag.clone();
                            self.update_state = UpdateState::Available(info);
                            self.bus
                                .toast(format!("发现新版本 {tag}，可前往「设置 → 关于」下载更新"));
                        }
                        CheckOutcome::UpToDate { latest, .. } => {
                            self.update_state = UpdateState::UpToDate { latest };
                            if !silent {
                                self.bus.toast(format!("当前 v{CURRENT_VERSION} 已是最新版本"));
                            }
                        }
                        CheckOutcome::NoReleaseYet { .. } => {
                            self.update_state = UpdateState::NoReleaseYet;
                            if !silent {
                                self.bus
                                    .toast(format!("当前 v{CURRENT_VERSION} 为最新开发版（GitHub 暂无 Release）"));
                            }
                        }
                    }
                }
                Ok(Err(e)) => {
                    self.check_rx = None;
                    if !self.silent_check {
                        self.update_state = UpdateState::Error(e);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.check_rx = None;
                }
            }
        }

        if let Some(rx) = &self.download_rx {
            match rx.try_recv() {
                Ok(Ok(res)) => {
                    self.download_rx = None;
                    let info = match std::mem::take(&mut self.update_state) {
                        UpdateState::Downloading(i) => i,
                        other => {
                            self.update_state = other;
                            return;
                        }
                    };
                    let verified_hint = if res.verified_against_checksums {
                        "（SHA-256 校验通过）"
                    } else {
                        ""
                    };
                    self.bus.toast(format!("更新包已下载{verified_hint}"));
                    self.update_state = UpdateState::Downloaded { info, result: res };
                }
                Ok(Err(e)) => {
                    self.download_rx = None;
                    self.update_state = UpdateState::Error(e.clone());
                    self.bus.toast(format!("下载更新失败：{e}"));
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.download_rx = None;
                }
            }
        }
    }

    fn about_update_view(&self) -> View {
        let mut view = View::new()
            .section(format!("软件更新（GitHub · {}）", self.repo))
            .toggle(
                "启动时自动检查 GitHub 新版本",
                format!("当前版本 v{CURRENT_VERSION}；发现正式 Release 时仅弹窗提醒，不强制重启"),
                self.prefs.auto_check,
                TOGGLE_AUTO_CHECK,
            );

        let mut actions = Vec::new();
        match &self.update_state {
            UpdateState::Idle => {
                view = view.summary(
                    Badge::new(format!("v{CURRENT_VERSION}"), Tone::Accent),
                    "点击「检查更新」查询 GitHub Releases 最新版本",
                );
                actions.push(ToolbarAction::primary("检查更新", CHECK_UPDATE));
                actions.push(ToolbarAction::new("打开 GitHub 发布页", OPEN_RELEASE_URL));
            }
            UpdateState::Checking => {
                view = view.summary(
                    Badge::new("检查中…", Tone::Accent),
                    format!("正在查询 github.com/{} 最新版本…", self.repo),
                );
                actions.push(ToolbarAction::new("打开 GitHub 发布页", OPEN_RELEASE_URL));
            }
            UpdateState::UpToDate { latest } => {
                view = view.summary(
                    Badge::new("已是最新", Tone::Positive),
                    format!("当前 v{CURRENT_VERSION} 已与最新正式版 {latest} 保持一致"),
                );
                actions.push(ToolbarAction::new("重新检查", CHECK_UPDATE));
                actions.push(ToolbarAction::new("打开 GitHub 发布页", OPEN_RELEASE_URL));
            }
            UpdateState::NoReleaseYet => {
                view = view.summary(
                    Badge::new("开发版", Tone::Accent),
                    format!(
                        "当前 v{CURRENT_VERSION} 为最新开发版（github.com/{} 尚未发布正式 Release）",
                        self.repo
                    ),
                );
                actions.push(ToolbarAction::new("重新检查", CHECK_UPDATE));
                actions.push(ToolbarAction::new("打开 GitHub 仓库", OPEN_RELEASE_URL));
            }
            UpdateState::Available(info) => {
                let date = if info.published_at.is_empty() {
                    String::new()
                } else {
                    format!(" · 发布于 {}", info.published_at)
                };
                view = view.summary(
                    Badge::new(format!("新版本 {}", info.tag), Tone::Positive),
                    format!("{}（当前 v{CURRENT_VERSION}）{date}", info.title),
                );
                if let Some(asset) = &info.asset {
                    let dl_label = format!(
                        "下载更新（{}）",
                        updater::format_bytes(asset.size)
                    );
                    actions.push(ToolbarAction::primary(dl_label, DOWNLOAD_UPDATE));
                }
                actions.push(ToolbarAction::new("打开 Release 页面", OPEN_RELEASE_URL));
                actions.push(ToolbarAction::new("重新检查", CHECK_UPDATE));
            }
            UpdateState::Downloading(info) => {
                view = view.summary(
                    Badge::new("下载中…", Tone::Accent),
                    format!("正在下载 {} 并计算 SHA-256 校验和…", info.tag),
                );
                actions.push(ToolbarAction::new("打开 Release 页面", OPEN_RELEASE_URL));
            }
            UpdateState::Downloaded { info, result } => {
                let tag_badge = if result.verified_against_checksums {
                    Badge::new("SHA-256 已校验", Tone::Positive)
                } else {
                    Badge::new("下载完成", Tone::Positive)
                };
                view = view.summary(
                    tag_badge,
                    format!(
                        "{} 已保存到 {}",
                        info.tag,
                        result.path.display()
                    ),
                );
                actions.push(ToolbarAction::primary("打开更新目录", OPEN_UPDATES_DIR));
                actions.push(ToolbarAction::new("打开 Release 页面", OPEN_RELEASE_URL));
            }
            UpdateState::Error(err) => {
                view = view.notice(
                    Tone::Warning,
                    "检查或下载更新未完成",
                    err.clone(),
                    None,
                    vec![],
                );
                actions.push(ToolbarAction::primary("重试检查", CHECK_UPDATE));
                actions.push(ToolbarAction::new("打开 GitHub 发布页", OPEN_RELEASE_URL));
            }
        }

        view = view.toolbar(vec![Badge::new("GitHub Releases", Tone::Neutral)], actions);

        match &self.update_state {
            UpdateState::Available(info) if !info.notes.is_empty() => {
                view = view.card(
                    Some("更新内容"),
                    vec![Item::Status {
                        title: info.title.clone(),
                        badge: Badge::new(info.tag.clone(), Tone::Positive),
                        detail: info.notes.clone(),
                    }],
                );
            }
            UpdateState::Downloaded { info, result } => {
                view = view.card(
                    Some("已下载更新包"),
                    vec![
                        Item::Field {
                            label: "目标版本".to_owned(),
                            value: info.tag.clone(),
                        },
                        Item::Field {
                            label: "文件路径".to_owned(),
                            value: result.path.display().to_string(),
                        },
                        Item::Field {
                            label: "SHA-256".to_owned(),
                            value: result.sha256.clone(),
                        },
                    ],
                );
            }
            _ => {}
        }

        view
    }
}

impl Plugin for SystemPlugin {
    fn manifest(&self) -> &Manifest {
        &MANIFEST
    }

    fn tick(&mut self, _now_ms: u64) {
        // 首次真实启动应用时默认开启开机自动启动，防止电脑重启后失联；
        // 用 `system/autostart-init` 标记只初始化一次，尊重用户后续手动关闭的选择。
        // 注意：单元测试与离屏 snapshot 不设置 waker，不会改动本机 LaunchAgents/注册表。
        if !self.auto_checked && self.waker.is_some() {
            self.auto_checked = true;
            let init_marker = self.data_dir.join("system").join("autostart-init");
            if self.autostart.supported && !init_marker.exists() {
                if !self.autostart.enabled
                    && let Ok(st) = autostart::set(true, LaunchMode::App)
                {
                    self.autostart = st;
                }
                if let Some(parent) = init_marker.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(&init_marker, b"1\n");
            }
            if self.prefs.auto_check {
                self.start_check(true);
            }
        }
        self.poll_jobs();
    }

    fn set_waker(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    fn settings_sections(&mut self) -> Vec<(String, View)> {
        let mut sections = Vec::new();
        if self.autostart.supported {
            let mut general = View::new().toggle(
                "开机自动启动 RustFlows（默认开启）",
                if self.autostart.enabled {
                    format!("已写入 {}，重启后自动恢复后台服务防止失联", self.autostart.location)
                } else {
                    "登录系统后自动启动，确保重启后依然可以随时远程连接本机".to_owned()
                },
                self.autostart.enabled,
                TOGGLE_AUTOSTART,
            );
            if self.autostart.enabled {
                general = general.toggle(
                    "开机仅静默启动后台被控端（不打开主窗口）",
                    "以 rustflows agent 模式常驻后台，适合无人值守电脑",
                    self.autostart.mode == LaunchMode::Agent,
                    TOGGLE_AUTOSTART_AGENT,
                );
            }
            if let Some(e) = &self.autostart_error {
                general = general.notice(Tone::Negative, "开机启动设置失败", e.clone(), None, vec![]);
            }
            sections.push(("常规与共享".to_owned(), general));
        }
        sections.push(("关于".to_owned(), self.about_update_view()));
        sections
    }

    fn settings_act(&mut self, action: ActionId) {
        match action {
            TOGGLE_AUTOSTART => {
                let next = !self.autostart.enabled;
                match autostart::set(next, self.autostart.mode) {
                    Ok(st) => {
                        self.autostart = st;
                        self.autostart_error = None;
                        self.bus.toast(if next {
                            "已开启开机自动启动"
                        } else {
                            "已关闭开机自动启动"
                        });
                    }
                    Err(e) => {
                        self.autostart_error = Some(e);
                    }
                }
            }
            TOGGLE_AUTOSTART_AGENT => {
                let next_mode = if self.autostart.mode == LaunchMode::Agent {
                    LaunchMode::App
                } else {
                    LaunchMode::Agent
                };
                match autostart::set(true, next_mode) {
                    Ok(st) => {
                        self.autostart = st;
                        self.autostart_error = None;
                        self.bus.toast(if next_mode == LaunchMode::Agent {
                            "已切换为开机静默后台被控模式"
                        } else {
                            "已切换为开机启动完整应用"
                        });
                    }
                    Err(e) => {
                        self.autostart_error = Some(e);
                    }
                }
            }
            TOGGLE_AUTO_CHECK => {
                self.prefs.auto_check = !self.prefs.auto_check;
                let _ = self.prefs.save(&self.data_dir);
                self.bus.toast(if self.prefs.auto_check {
                    "已开启启动时自动检查 GitHub 更新"
                } else {
                    "已关闭启动时自动检查更新"
                });
            }
            CHECK_UPDATE => self.start_check(false),
            DOWNLOAD_UPDATE => self.start_download(),
            OPEN_RELEASE_URL => {
                let url = match &self.update_state {
                    UpdateState::Available(i)
                    | UpdateState::Downloading(i)
                    | UpdateState::Downloaded { info: i, .. } => i.html_url.clone(),
                    _ => format!("https://github.com/{}/releases", self.repo),
                };
                if let Err(e) = updater::open_target(&url) {
                    self.bus.toast(e);
                }
            }
            OPEN_UPDATES_DIR => {
                let dir = updater::updates_dir(&self.data_dir);
                let _ = std::fs::create_dir_all(&dir);
                if let Err(e) = updater::open_target(&dir.to_string_lossy()) {
                    self.bus.toast(e);
                }
            }
            _ => {}
        }
    }

    fn commands(&self) -> Vec<CommandSpec> {
        vec![CommandSpec {
            name: "check-update",
            summary: "检查 GitHub Releases 上是否有新版本",
        }]
    }

    fn run_command(
        &mut self,
        _name: &str,
        _args: &[String],
        out: &mut dyn Write,
    ) -> io::Result<CommandOutcome> {
        match updater::check_latest(&self.repo, CURRENT_VERSION) {
            Ok(CheckOutcome::Available(info)) => {
                writeln!(
                    out,
                    "发现新版本 {}（当前 v{CURRENT_VERSION}）：{}",
                    info.tag, info.html_url
                )?;
                if let Some(asset) = &info.asset {
                    writeln!(
                        out,
                        "匹配安装包：{}（{}）",
                        asset.name,
                        updater::format_bytes(asset.size)
                    )?;
                }
                Ok(CommandOutcome::Success)
            }
            Ok(CheckOutcome::UpToDate { latest, .. }) => {
                writeln!(out, "当前 v{CURRENT_VERSION} 已是最新版本（{latest}）")?;
                Ok(CommandOutcome::Success)
            }
            Ok(CheckOutcome::NoReleaseYet { repo, .. }) => {
                writeln!(
                    out,
                    "当前 v{CURRENT_VERSION} 为开发版（github.com/{repo} 尚未发布正式 Release）"
                )?;
                Ok(CommandOutcome::Success)
            }
            Err(e) => {
                writeln!(out, "检查更新失败：{e}")?;
                Ok(CommandOutcome::Failure)
            }
        }
    }
}
