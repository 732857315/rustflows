//! 系统维护内置插件：开机自动启动（macOS/Windows/Linux）与 GitHub Releases 版本更新。
//!
//! - 不单独占用侧边栏导航；
//! - 向「设置 → 常规与共享」贡献开机自动启动与静默后台被控模式开关；
//! - 向「设置 → 关于」顶部贡献 GitHub 版本检查、更新日志、SHA-256 校验下载与发布页跳转；
//! - 提供命令行子命令 `rustflows check-update`，无图形服务器同样可用。

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc;

use rf_platform::PlatformBackend;

use rf_plugin::{
    ActionId, AppBus, Badge, CapabilitySet, CommandOutcome, CommandSpec, Item, Manifest, Maturity,
    PageId, Plugin, Tone, ToolbarAction, View, Waker,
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
const RELAUNCH_ADMIN: ActionId = ActionId("sys-relaunch-admin");
const TOGGLE_AUTO_CHECK: ActionId = ActionId("sys-update-auto");
const TOGGLE_AUTO_INSTALL: ActionId = ActionId("sys-update-auto-install");
const CHECK_UPDATE: ActionId = ActionId("sys-update-check");
const DOWNLOAD_UPDATE: ActionId = ActionId("sys-update-download");
const APPLY_UPDATE: ActionId = ActionId("sys-update-apply");
const OPEN_RELEASE_URL: ActionId = ActionId("sys-update-open-url");
const OPEN_DOWNLOAD_URL: ActionId = ActionId("sys-update-open-dl");
const COPY_DOWNLOAD_URL: ActionId = ActionId("sys-update-copy-url");
const OPEN_UPDATES_DIR: ActionId = ActionId("sys-update-open-dir");

fn is_mobile_sandbox() -> bool {
    cfg!(any(target_os = "android", target_os = "ios"))
}

/// 长期运行设备后台周期静默检查间隔（30 分钟）。
const AUTO_CHECK_INTERVAL_MS: u64 = 30 * 60 * 1000;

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
    Downloading {
        info: Box<ReleaseInfo>,
        auto_apply: bool,
    },
    Downloaded {
        info: Box<ReleaseInfo>,
        result: DownloadResult,
        install_error: Option<String>,
    },
    Error(String),
}

struct DownloadOutcome {
    result: Result<DownloadResult, String>,
    staged_exe: Option<PathBuf>,
    install_error: Option<String>,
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
    last_check_ms: u64,
    auto_failed_tag: Option<String>,
    silent_check: bool,
    check_rx: Option<mpsc::Receiver<Result<CheckOutcome, String>>>,
    download_rx: Option<mpsc::Receiver<DownloadOutcome>>,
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
        last_check_ms: 0,
        auto_failed_tag: None,
        silent_check: false,
        check_rx: None,
        download_rx: None,
    })
}

impl SystemPlugin {
    fn start_check(&mut self, silent: bool) {
        if self.check_rx.is_some() || self.download_rx.is_some() {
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

    fn start_download(&mut self, auto_apply: bool) {
        if self.download_rx.is_some() {
            return;
        }
        let info = match &self.update_state {
            UpdateState::Available(info) => (**info).clone(),
            _ => return,
        };
        let apply = auto_apply && updater::can_self_update();
        let tag = info.tag.clone();
        self.update_state = UpdateState::Downloading {
            info: Box::new(info.clone()),
            auto_apply: apply,
        };
        let dest = updater::updates_dir(&self.data_dir);
        let waker = self.waker.clone();
        let (tx, rx) = mpsc::channel();
        self.download_rx = Some(rx);
        self.bus.toast(if apply {
            format!("发现新版本 {tag}，正在后台下载、校验并自动更新重启…")
        } else {
            format!("正在从 GitHub 下载 {tag} 更新包…")
        });
        std::thread::Builder::new()
            .name("rf-update-download".into())
            .spawn(move || {
                let outcome = match updater::download_release(&info, &dest) {
                    Ok(res) => {
                        let mut staged_exe = None;
                        let mut install_error = None;
                        if apply {
                            match updater::stage_binary_replacement(
                                &res.path,
                                res.verified_against_checksums,
                                &info.tag,
                            ) {
                                Ok(exe) => staged_exe = Some(exe),
                                Err(e) => install_error = Some(e),
                            }
                        }
                        DownloadOutcome {
                            result: Ok(res),
                            staged_exe,
                            install_error,
                        }
                    }
                    Err(e) => DownloadOutcome {
                        result: Err(e),
                        staged_exe: None,
                        install_error: None,
                    },
                };
                let _ = tx.send(outcome);
                if let Some(w) = waker {
                    w();
                }
            })
            .ok();
    }

    fn trigger_graceful_restart(&self, exe: PathBuf, tag: &str) {
        let mut lines = vec![format!("tag={tag}")];
        if let Some(page) = self.bus.active_page() {
            lines.push(format!("page={page}"));
        }
        rf_session::restore::save_lines(&self.data_dir, "ui", &lines);
        // 触发主循环优雅退出：先让全部插件保存连接现场并释放 47801/47802 端口，再由启动层拉起新版。
        self.bus.request_update_restart(exe);
        if let Some(w) = &self.waker {
            w();
        }
    }

    fn apply_downloaded(&mut self) {
        let UpdateState::Downloaded {
            info,
            result,
            install_error,
        } = &mut self.update_state
        else {
            return;
        };
        let tag = info.tag.clone();
        match updater::stage_binary_replacement(
            &result.path,
            result.verified_against_checksums,
            &tag,
        ) {
            Ok(exe) => self.trigger_graceful_restart(exe, &tag),
            Err(e) => {
                *install_error = Some(e.clone());
                self.bus.toast(format!("自动替换失败：{e}"));
            }
        }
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
                            let should_auto = self.prefs.auto_install
                                && updater::can_self_update()
                                && info.asset.is_some()
                                && info.checksums_url.is_some()
                                && self.auto_failed_tag.as_deref() != Some(tag.as_str());
                            self.update_state = UpdateState::Available(info);
                            if should_auto {
                                self.start_download(true);
                            } else {
                                self.bus
                                    .toast(format!("发现新版本 {tag}，可前往「设置 → 关于」下载更新"));
                            }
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
                Ok(DownloadOutcome {
                    result: Ok(res),
                    staged_exe,
                    install_error,
                }) => {
                    self.download_rx = None;
                    let (info, auto_apply) = match std::mem::take(&mut self.update_state) {
                        UpdateState::Downloading { info, auto_apply } => (info, auto_apply),
                        other => {
                            self.update_state = other;
                            return;
                        }
                    };
                    if let Some(exe) = staged_exe {
                        let tag = info.tag.clone();
                        self.update_state = UpdateState::Downloaded {
                            info,
                            result: res,
                            install_error: None,
                        };
                        self.trigger_graceful_restart(exe, &tag);
                        return;
                    }
                    if let Some(err) = &install_error {
                        if auto_apply {
                            self.auto_failed_tag = Some(info.tag.clone());
                        }
                        self.bus.toast(format!("更新包已校验保存，但自动替换未完成：{err}"));
                    } else {
                        let verified_hint = if res.verified_against_checksums {
                            "（SHA-256 校验通过）"
                        } else {
                            ""
                        };
                        self.bus.toast(format!("更新包已下载{verified_hint}"));
                    }
                    self.update_state = UpdateState::Downloaded {
                        info,
                        result: res,
                        install_error,
                    };
                }
                Ok(DownloadOutcome {
                    result: Err(e),
                    ..
                }) => {
                    self.download_rx = None;
                    if let UpdateState::Downloading {
                        info,
                        auto_apply: true,
                    } = &self.update_state
                    {
                        self.auto_failed_tag = Some(info.tag.clone());
                    }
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
                "启动与后台自动检查 GitHub 新版本",
                format!("当前版本 v{CURRENT_VERSION}；启动时及运行期间每 30 分钟自动检查最新 Release"),
                self.prefs.auto_check,
                TOGGLE_AUTO_CHECK,
            );
        if updater::can_self_update() {
            view = view.toggle(
                "发现正式新版时自动强制更新并重启（默认开启）",
                "自动下载匹配本机架构的安装包、强制校验 SHA256SUMS、原子替换程序并重启到最新版",
                self.prefs.auto_install,
                TOGGLE_AUTO_INSTALL,
            );
        }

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
                if is_mobile_sandbox() {
                    let hint = if cfg!(target_os = "android") {
                        let is_headset = rf_platform::device_profile().form
                            == rf_platform::FormFactor::Headset;
                        if is_headset {
                            "点击下方按钮在系统浏览器直接下载适配头显的 quest.apk，下载完成后点击即可覆盖升级。"
                        } else {
                            "点击下方按钮在系统浏览器直接下载适配本机的 android.apk，下载完成后点击通知即可覆盖升级。"
                        }
                    } else {
                        "点击下方按钮在 Safari 打开最新 IPA / 发布页，下载后使用 AltStore / SideStore / TrollStore 覆盖签名更新。"
                    };
                    view = view.text(hint);
                    if let Some(asset) = &info.asset {
                        let size_suffix = if asset.size > 0 {
                            format!("（{}）", updater::format_bytes(asset.size))
                        } else {
                            String::new()
                        };
                        let label = if cfg!(target_os = "android") {
                            format!("浏览器下载安装新版 APK{size_suffix}")
                        } else {
                            format!("Safari 下载新版 IPA{size_suffix}")
                        };
                        actions.push(ToolbarAction::primary(label, OPEN_DOWNLOAD_URL));
                        actions.push(ToolbarAction::new("复制下载链接", COPY_DOWNLOAD_URL));
                    }
                } else if let Some(asset) = &info.asset {
                    let action_prefix = if updater::can_self_update() {
                        "下载并自动更新"
                    } else {
                        "下载更新"
                    };
                    let dl_label = if asset.size > 0 {
                        format!("{action_prefix}（{}）", updater::format_bytes(asset.size))
                    } else {
                        action_prefix.to_owned()
                    };
                    actions.push(ToolbarAction::primary(dl_label, DOWNLOAD_UPDATE));
                }
                actions.push(ToolbarAction::new("打开 Release 页面", OPEN_RELEASE_URL));
                actions.push(ToolbarAction::new("重新检查", CHECK_UPDATE));
            }
            UpdateState::Downloading { info, auto_apply } => {
                view = view.summary(
                    Badge::new(if *auto_apply { "自动更新中…" } else { "下载中…" }, Tone::Accent),
                    if *auto_apply {
                        format!("正在下载 {}、校验 SHA-256 并准备自动替换重启…", info.tag)
                    } else {
                        format!("正在下载 {} 并计算 SHA-256 校验和…", info.tag)
                    },
                );
                actions.push(ToolbarAction::new("打开 Release 页面", OPEN_RELEASE_URL));
            }
            UpdateState::Downloaded {
                info,
                result,
                install_error,
            } => {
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
                if let Some(err) = install_error {
                    view = view.notice(
                        Tone::Warning,
                        "自动替换未能完成（已保留校验后的更新包）",
                        err.clone(),
                        None,
                        vec![],
                    );
                }
                if updater::can_self_update() && result.verified_against_checksums {
                    actions.push(ToolbarAction::primary("立即替换并重启", APPLY_UPDATE));
                    actions.push(ToolbarAction::new("打开更新目录", OPEN_UPDATES_DIR));
                } else if !is_mobile_sandbox() {
                    actions.push(ToolbarAction::primary("打开更新目录", OPEN_UPDATES_DIR));
                }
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
            UpdateState::Downloaded { info, result, .. } => {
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

    fn tick(&mut self, now_ms: u64) {
        // 首次真实启动应用时清理上次更新残留并默认开启开机自动启动；
        // 注意：单元测试与离屏 snapshot 不设置 waker，不会改动本机注册表/LaunchAgents 或自动重启。
        if !self.auto_checked && self.waker.is_some() {
            self.auto_checked = true;
            self.last_check_ms = now_ms;
            updater::cleanup_previous_update();
            // 自动更新重启后还原上次停留的界面标签并提示用户。
            if let Some(lines) = rf_session::restore::take_lines(&self.data_dir, "ui") {
                let mut restored_tag = None;
                for line in lines {
                    if let Some(page) = line.strip_prefix("page=") {
                        let target = match page {
                            "kvm" => Some(PageId("kvm")),
                            "kvm-share" => Some(PageId("kvm-share")),
                            "desktop" => Some(PageId("desktop")),
                            "terminal" => Some(PageId("terminal")),
                            "settings" => Some(PageId("settings")),
                            _ => None,
                        };
                        if let Some(p) = target {
                            self.bus.select_page(p);
                        }
                    } else if let Some(tag) = line.strip_prefix("tag=") {
                        restored_tag = Some(tag.to_owned());
                    }
                }
                let ver = restored_tag.unwrap_or_else(|| format!("v{CURRENT_VERSION}"));
                self.bus
                    .toast(format!("已自动更新至 {ver}，正在恢复原有页面与连接…"));
            }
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
            if self.prefs.auto_check || self.prefs.auto_install {
                self.start_check(true);
            }
        } else if self.auto_checked
            && self.waker.is_some()
            && (self.prefs.auto_check || self.prefs.auto_install)
            && now_ms.saturating_sub(self.last_check_ms) >= AUTO_CHECK_INTERVAL_MS
            && self.check_rx.is_none()
            && self.download_rx.is_none()
        {
            self.last_check_ms = now_ms;
            self.start_check(true);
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
            if cfg!(target_os = "windows") {
                general = general.toolbar(
                    vec![Badge::new(
                        "Windows 权限",
                        Tone::Neutral,
                    )],
                    vec![ToolbarAction::new(
                        "以管理员权限重启（解决高权限窗口拦截）",
                        RELAUNCH_ADMIN,
                    )],
                );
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
            RELAUNCH_ADMIN => match rf_platform::relaunch_as_admin() {
                Ok(()) => std::process::exit(0),
                Err(e) => self.bus.toast(e),
            },
            TOGGLE_AUTO_CHECK => {
                self.prefs.auto_check = !self.prefs.auto_check;
                let _ = self.prefs.save(&self.data_dir);
                self.bus.toast(if self.prefs.auto_check {
                    "已开启自动检查 GitHub 更新"
                } else {
                    "已关闭自动检查更新"
                });
            }
            TOGGLE_AUTO_INSTALL => {
                self.prefs.auto_install = !self.prefs.auto_install;
                if self.prefs.auto_install {
                    self.prefs.auto_check = true;
                    self.auto_failed_tag = None;
                }
                let _ = self.prefs.save(&self.data_dir);
                self.bus.toast(if self.prefs.auto_install {
                    "已开启自动强制更新（发现新版自动校验替换并重启）"
                } else {
                    "已关闭自动强制更新（改为手动点击更新）"
                });
            }
            CHECK_UPDATE => {
                self.auto_failed_tag = None;
                self.start_check(false);
            }
            DOWNLOAD_UPDATE => self.start_download(updater::can_self_update()),
            APPLY_UPDATE => self.apply_downloaded(),
            OPEN_RELEASE_URL => {
                let url = match &self.update_state {
                    UpdateState::Available(i)
                    | UpdateState::Downloading { info: i, .. }
                    | UpdateState::Downloaded { info: i, .. } => i.html_url.clone(),
                    _ => format!("https://github.com/{}/releases", self.repo),
                };
                if let Err(e) = updater::open_target(&url) {
                    let _ = rf_platform::platform_backend().set_clipboard_text(&url);
                    self.bus.toast(format!("{e}（已复制发布页链接）"));
                }
            }
            OPEN_DOWNLOAD_URL => {
                let url = match &self.update_state {
                    UpdateState::Available(i)
                    | UpdateState::Downloading { info: i, .. }
                    | UpdateState::Downloaded { info: i, .. } => i
                        .asset
                        .as_ref()
                        .map(|a| a.download_url.clone())
                        .unwrap_or_else(|| i.html_url.clone()),
                    _ => format!("https://github.com/{}/releases/latest", self.repo),
                };
                match updater::open_target(&url) {
                    Ok(()) => self.bus.toast("已调用系统浏览器开始下载新版安装包"),
                    Err(e) => {
                        let _ = rf_platform::platform_backend().set_clipboard_text(&url);
                        self.bus.toast(format!("{e}（已复制安装包直链，请粘贴到浏览器下载）"));
                    }
                }
            }
            COPY_DOWNLOAD_URL => {
                let url = match &self.update_state {
                    UpdateState::Available(i)
                    | UpdateState::Downloading { info: i, .. }
                    | UpdateState::Downloaded { info: i, .. } => i
                        .asset
                        .as_ref()
                        .map(|a| a.download_url.clone())
                        .unwrap_or_else(|| i.html_url.clone()),
                    _ => format!("https://github.com/{}/releases/latest", self.repo),
                };
                self.bus.copy_text(&url, "新版安装包下载链接");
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
            summary: "检查 GitHub Releases 新版本（加 --apply 自动校验并替换当前程序）",
        }]
    }

    fn run_command(
        &mut self,
        _name: &str,
        args: &[String],
        out: &mut dyn Write,
    ) -> io::Result<CommandOutcome> {
        let apply = args.iter().any(|a| a == "--apply" || a == "--install");
        match updater::check_latest(&self.repo, CURRENT_VERSION) {
            Ok(CheckOutcome::Available(info)) => {
                writeln!(
                    out,
                    "发现新版本 {}（当前 v{CURRENT_VERSION}）：{}",
                    info.tag, info.html_url
                )?;
                if let Some(asset) = &info.asset {
                    if asset.size > 0 {
                        writeln!(
                            out,
                            "匹配安装包：{}（{}）",
                            asset.name,
                            updater::format_bytes(asset.size)
                        )?;
                    } else {
                        writeln!(out, "匹配安装包：{}", asset.name)?;
                    }
                }
                if apply {
                    let dest = updater::updates_dir(&self.data_dir);
                    writeln!(out, "正在下载并校验更新包…")?;
                    match updater::download_release(&info, &dest) {
                        Ok(res) => {
                            writeln!(out, "已下载：{}（SHA-256: {}）", res.path.display(), res.sha256)?;
                            match updater::install_and_restart(
                                &res.path,
                                res.verified_against_checksums,
                                &info.tag,
                                false,
                            ) {
                                Ok(()) => {
                                    writeln!(out, "已成功替换当前可执行文件至 {}，重新启动即可生效。", info.tag)?;
                                }
                                Err(e) => {
                                    writeln!(out, "自动替换失败：{e}")?;
                                    return Ok(CommandOutcome::Failure);
                                }
                            }
                        }
                        Err(e) => {
                            writeln!(out, "下载更新失败：{e}")?;
                            return Ok(CommandOutcome::Failure);
                        }
                    }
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
