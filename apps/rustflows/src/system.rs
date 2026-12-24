//! 系统维护内置插件：开机自动启动（macOS/Windows/Linux）与 GitHub Releases 版本更新。
//!
//! - 不单独占用侧边栏导航；
//! - 向「设置 → 常规」贡献开机自动启动与静默后台被控模式开关；
//! - 向「设置 → 关于」顶部贡献 GitHub 版本检查、更新日志、SHA-256 校验下载与发布页跳转；
//! - 提供命令行子命令 `rustflows check-update`，无图形服务器同样可用。

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use rf_platform::PlatformBackend;

use rf_plugin::{
    ActionId, AppBus, Badge, CapabilitySet, CommandOutcome, CommandSpec, Item, ListRow, Manifest,
    Maturity, PageId, Plugin, Tone, ToolbarAction, View, Waker,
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
const TOGGLE_FLOATING_ORB: ActionId = ActionId("sys-floating-orb");
const TOGGLE_ORB_AUTO_HIDE: ActionId = ActionId("sys-orb-auto-hide");
const TOGGLE_CLOSE_TO_BG: ActionId = ActionId("sys-close-to-bg");
const TOGGLE_ANDROID_BOOT: ActionId = ActionId("sys-android-boot");
const REQUEST_ANDROID_OVERLAY: ActionId = ActionId("sys-android-overlay");
const MOVE_TO_BG: ActionId = ActionId("sys-move-bg");
const QUIT_APP: ActionId = ActionId("sys-quit-app");
const RELAUNCH_ADMIN: ActionId = ActionId("sys-relaunch-admin");
const INSTALL_SERVICE: ActionId = ActionId("sys-service-install");
const UNINSTALL_SERVICE: ActionId = ActionId("sys-service-uninstall");
const OPEN_MAC_SCREEN_PERM: ActionId = ActionId("sys-mac-screen-perm");
const RESET_MAC_TCC: ActionId = ActionId("sys-mac-reset-tcc");
const ANDROID_REQ_SCREEN: ActionId = ActionId("sys-android-screen");
const ANDROID_STOP_SCREEN: ActionId = ActionId("sys-android-stop-screen");
const ANDROID_REQ_A11Y: ActionId = ActionId("sys-android-a11y");
const TOGGLE_AUTO_CHECK: ActionId = ActionId("sys-update-auto");
const TOGGLE_AUTO_INSTALL: ActionId = ActionId("sys-update-auto-install");
const CHECK_UPDATE: ActionId = ActionId("sys-update-check");
const DOWNLOAD_UPDATE: ActionId = ActionId("sys-update-download");
const APPLY_UPDATE: ActionId = ActionId("sys-update-apply");
const OPEN_RELEASE_URL: ActionId = ActionId("sys-update-open-url");
const OPEN_DOWNLOAD_URL: ActionId = ActionId("sys-update-open-dl");
const OPEN_MIRROR_DOWNLOAD_URL: ActionId = ActionId("sys-update-open-mirror");
const COPY_DOWNLOAD_URL: ActionId = ActionId("sys-update-copy-url");
const OPEN_UPDATES_DIR: ActionId = ActionId("sys-update-open-dir");

fn is_ios_sandbox() -> bool {
    cfg!(target_os = "ios")
}

fn is_android_apk_updater() -> bool {
    cfg!(target_os = "android")
}

/// 长期运行设备后台周期静默检查间隔（5 分钟；配合 ETag 304 几乎不消耗 API 限额）。
const AUTO_CHECK_INTERVAL_MS: u64 = 5 * 60 * 1000;
/// 上一次检查或下载失败后的快速重试间隔（60 秒，应对刚开机联网或网络瞬断）。
const RETRY_CHECK_INTERVAL_MS: u64 = 60 * 1000;
/// 远程控制活跃态结束后的冷却期：避免鼠标短暂切回本机时立刻触发自动更新重启。
const UPDATE_IDLE_COOLDOWN: Duration = Duration::from_secs(8);

#[derive(Debug, Default)]
enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate {
        latest: String,
    },
    Ahead {
        latest: String,
    },
    NoReleaseYet,
    Available(Box<ReleaseInfo>),
    Downloading {
        info: Box<ReleaseInfo>,
        auto_apply: bool,
        manual: bool,
    },
    Downloaded {
        info: Box<ReleaseInfo>,
        result: DownloadResult,
        install_error: Option<String>,
        /// 已通过校验，等待远程控制空闲后自动替换并重启。
        auto_pending: bool,
    },
    Error(String),
}

struct DownloadOutcome {
    result: Result<DownloadResult, String>,
}

struct StageOutcome {
    tag: String,
    auto_apply: bool,
    result: Result<PathBuf, String>,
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
    last_check_failed: bool,
    last_silent_error: Option<String>,
    silent_check: bool,
    /// macOS / Android 权限缓存 `(ScreenCapture, Accessibility)`，避免每次 `settings_sections()` 同步查询系统。
    cached_perms: (bool, bool),
    cached_ax_status: rf_platform::AccessibilityStatus,
    cached_perm_gen: u64,
    perms_checked_ms: Option<u64>,
    /// Windows 系统服务状态缓存，避免每次 `settings_sections()` 都同步发起 SCM RPC（OpenSCManagerW）。
    cached_win_service: rf_platform::ServiceStatus,
    win_service_checked_ms: Option<u64>,
    /// 悬浮球与后台运行偏好缓存（与 `prefs.txt` 及 `AppBus::runtime_config` 双向同步）。
    ui_prefs: rf_session::Prefs,
    /// Android / Meta Quest 系统全局悬浮窗权限与开机后台驻留状态缓存。
    cached_overlay_perm: bool,
    cached_mobile_boot: bool,
    android_orb_synced: bool,
    check_rx: Option<mpsc::Receiver<Result<CheckOutcome, String>>>,
    download_rx: Option<mpsc::Receiver<DownloadOutcome>>,
    stage_rx: Option<mpsc::Receiver<StageOutcome>>,
}

fn read_system_perms() -> (bool, bool, rf_platform::AccessibilityStatus, u64) {
    if !cfg!(any(target_os = "macos", target_os = "android")) {
        return (true, true, rf_platform::AccessibilityStatus::Connected, 0);
    }
    let backend = rf_platform::platform_backend();
    let ax = backend.accessibility_status();
    (
        backend.permission(rf_platform::Permission::ScreenCapture)
            == rf_platform::PermissionState::Granted,
        ax.is_connected(),
        ax,
        backend.permission_generation(),
    )
}

pub(crate) fn plugin(data_dir: PathBuf, bus: AppBus) -> Box<dyn Plugin> {
    let prefs = UpdatePrefs::load(&data_dir);
    let ui_prefs = rf_session::Prefs::load(&rf_session::prefs_path(&data_dir));
    apply_orb_prefs_to_bus(&bus, &ui_prefs);
    let (screen_ok, ax_ok, ax_status, perm_gen) = read_system_perms();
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
        last_check_failed: false,
        last_silent_error: None,
        silent_check: false,
        cached_perms: (screen_ok, ax_ok),
        cached_ax_status: ax_status,
        cached_perm_gen: perm_gen,
        perms_checked_ms: None,
        cached_win_service: rf_platform::service_status(),
        win_service_checked_ms: None,
        ui_prefs,
        cached_overlay_perm: true,
        cached_mobile_boot: false,
        android_orb_synced: false,
        check_rx: None,
        download_rx: None,
        stage_rx: None,
    })
}

fn apply_orb_prefs_to_bus(bus: &AppBus, prefs: &rf_session::Prefs) {
    let mut cfg = bus.runtime_config();
    cfg.floating_orb = prefs.floating_orb;
    cfg.orb_auto_hide = prefs.orb_auto_hide;
    cfg.orb_edge = prefs.orb_edge;
    cfg.orb_y_pct = prefs.orb_y_pct;
    cfg.close_to_background = prefs.close_to_background;
    bus.set_runtime_config(cfg);
}

impl SystemPlugin {
    fn start_check(&mut self, silent: bool) {
        if self.check_rx.is_some() || self.download_rx.is_some() || self.stage_rx.is_some() {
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

    fn start_download(&mut self, auto_apply: bool, manual: bool) {
        if self.download_rx.is_some() || self.stage_rx.is_some() {
            return;
        }
        let info = match &self.update_state {
            UpdateState::Available(info) => (**info).clone(),
            _ => return,
        };
        let apply = auto_apply && updater::can_self_update();
        let tag = info.tag.clone();
        self.last_silent_error = None;
        self.bus.set_update_available(None);
        self.update_state = UpdateState::Downloading {
            info: Box::new(info.clone()),
            auto_apply: apply,
            manual,
        };
        let dest = updater::updates_dir(&self.data_dir);
        let waker = self.waker.clone();
        let (tx, rx) = mpsc::channel();
        self.download_rx = Some(rx);
        self.bus.toast(if apply {
            format!("发现新版本 {tag}，正在后台下载并校验更新包…")
        } else {
            format!("正在从 GitHub 下载 {tag} 更新包…")
        });
        std::thread::Builder::new()
            .name("rf-update-download".into())
            .spawn(move || {
                let result = updater::download_release(&info, &dest);
                let _ = tx.send(DownloadOutcome { result });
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

    fn start_staging(&mut self, auto_apply: bool) {
        if self.stage_rx.is_some() {
            return;
        }
        let UpdateState::Downloaded {
            info,
            result,
            install_error,
            auto_pending,
        } = &mut self.update_state
        else {
            return;
        };
        *install_error = None;
        *auto_pending = false;
        let path = result.path.clone();
        let verified = result.verified_against_checksums;
        let tag = info.tag.clone();
        self.bus.set_update_available(None);
        self.bus
            .toast(format!("正在后台替换 {tag} 并准备优雅重启…"));
        let waker = self.waker.clone();
        let (tx, rx) = mpsc::channel();
        self.stage_rx = Some(rx);
        std::thread::Builder::new()
            .name("rf-update-stage".into())
            .spawn(move || {
                let res = updater::stage_binary_replacement(&path, verified, &tag);
                let _ = tx.send(StageOutcome {
                    tag,
                    auto_apply,
                    result: res,
                });
                if let Some(w) = waker {
                    w();
                }
            })
            .ok();
    }

    fn apply_downloaded(&mut self) {
        if is_android_apk_updater() {
            let (path, verified, tag) = match &self.update_state {
                UpdateState::Downloaded { info, result, .. } => (
                    result.path.clone(),
                    result.verified_against_checksums,
                    info.tag.clone(),
                ),
                _ => return,
            };
            if !verified {
                let err = "安全拦截：该 APK 未通过 SHA256SUMS 校验，拒绝自动安装".to_owned();
                if let UpdateState::Downloaded { install_error, .. } = &mut self.update_state {
                    *install_error = Some(err.clone());
                }
                self.bus.toast(err);
                return;
            }
            match rf_platform::platform_backend().install_package(&path.to_string_lossy()) {
                Ok(()) => {
                    if let UpdateState::Downloaded { install_error, .. } = &mut self.update_state {
                        *install_error = None;
                    }
                    self.bus.toast(format!("已拉起系统安装器升级 {tag}，请在弹窗中确认安装"));
                }
                Err(e) => {
                    let msg = e.to_string();
                    if let UpdateState::Downloaded { install_error, .. } = &mut self.update_state {
                        *install_error = Some(msg.clone());
                    }
                    self.bus.toast(msg);
                }
            }
            return;
        }
        self.start_staging(false);
    }

    fn poll_jobs(&mut self) {
        if let Some(rx) = &self.check_rx {
            match rx.try_recv() {
                Ok(Ok(outcome)) => {
                    self.check_rx = None;
                    self.last_check_failed = false;
                    self.last_silent_error = None;
                    let silent = self.silent_check;
                    match outcome {
                        CheckOutcome::Available(info) => {
                            let tag = info.tag.clone();
                            let should_auto = self.prefs.auto_install
                                && updater::can_self_update()
                                && info.asset.is_some()
                                && (info.asset_sha256.is_some() || info.checksums_url.is_some())
                                && self.auto_failed_tag.as_deref() != Some(tag.as_str());
                            self.update_state = UpdateState::Available(info);
                            if should_auto {
                                self.start_download(true, false);
                            } else {
                                let hint = if is_android_apk_updater() {
                                    "点击前往「设置 → 关于」一键校验下载并调用系统安装器升级 APK。"
                                } else if is_ios_sandbox() {
                                    "当前系统不支持应用内静默替换，请点此使用镜像加速链接下载升级。"
                                } else {
                                    "点击前往「设置 → 关于」下载或安装更新。"
                                };
                                self.bus
                                    .set_update_available(Some((tag.clone(), hint.to_owned())));
                                self.bus
                                    .toast(format!("发现新版本 {tag}，可前往「设置 → 关于」下载更新"));
                            }
                        }
                        CheckOutcome::UpToDate { latest, .. } => {
                            self.bus.set_update_available(None);
                            self.update_state = UpdateState::UpToDate { latest };
                            if !silent {
                                self.bus.toast(format!("当前 v{CURRENT_VERSION} 已是最新正式版"));
                            }
                        }
                        CheckOutcome::Ahead { latest, .. } => {
                            self.bus.set_update_available(None);
                            self.update_state = UpdateState::Ahead { latest: latest.clone() };
                            if !silent {
                                self.bus.toast(format!(
                                    "当前 v{CURRENT_VERSION} 高于最新正式版 {latest}"
                                ));
                            }
                        }
                        CheckOutcome::NoReleaseYet { .. } => {
                            self.bus.set_update_available(None);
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
                    self.last_check_failed = true;
                    if !self.silent_check {
                        self.last_silent_error = None;
                        self.update_state = UpdateState::Error(e);
                    } else {
                        self.last_silent_error = Some(e);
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
                Ok(DownloadOutcome { result: Ok(res) }) => {
                    self.download_rx = None;
                    let (info, auto_apply, manual) = match std::mem::take(&mut self.update_state) {
                        UpdateState::Downloading {
                            info,
                            auto_apply,
                            manual,
                        } => (info, auto_apply, manual),
                        other => {
                            self.update_state = other;
                            return;
                        }
                    };
                    let tag = info.tag.clone();
                    if auto_apply && updater::can_self_update() && res.verified_against_checksums {
                        let defer = !manual && self.bus.is_remote_busy(UPDATE_IDLE_COOLDOWN);
                        self.update_state = UpdateState::Downloaded {
                            info,
                            result: res,
                            install_error: None,
                            auto_pending: defer,
                        };
                        if defer {
                            self.bus.set_update_available(Some((
                                tag.clone(),
                                "更新包已校验，当前正在远程控制；空闲后将自动替换重启，也可点此立即更新。".to_owned(),
                            )));
                            self.bus.toast(format!(
                                "已校验 {tag}，远程控制空闲后将自动更新重启（可在「设置 → 关于」立即更新）"
                            ));
                        } else {
                            self.start_staging(!manual);
                        }
                        return;
                    }
                    let install_error = if is_android_apk_updater() {
                        if res.verified_against_checksums {
                            match rf_platform::platform_backend()
                                .install_package(&res.path.to_string_lossy())
                            {
                                Ok(()) => {
                                    self.bus.toast(format!(
                                        "{tag} 已通过 SHA-256 校验，正在拉起系统安装器完成覆盖升级…"
                                    ));
                                    None
                                }
                                Err(e) => {
                                    let msg = e.to_string();
                                    self.bus.toast(msg.clone());
                                    Some(msg)
                                }
                            }
                        } else {
                            let err = "安全拦截：该 APK 未通过 SHA256SUMS 校验，拒绝自动安装"
                                .to_owned();
                            self.bus.toast(err.clone());
                            Some(err)
                        }
                    } else if auto_apply && !res.verified_against_checksums {
                        let err = "安全拦截：该更新包未通过 SHA256SUMS 校验，拒绝自动安装".to_owned();
                        if !manual {
                            self.auto_failed_tag = Some(tag.clone());
                            self.last_check_failed = true;
                        }
                        self.bus.set_update_available(Some((
                            tag,
                            format!("更新包已保存，但自动替换未完成：{err}"),
                        )));
                        self.bus.toast(format!("自动替换未完成：{err}"));
                        Some(err)
                    } else {
                        let verified_hint = if res.verified_against_checksums {
                            "（SHA-256 校验通过）"
                        } else {
                            ""
                        };
                        self.bus.toast(format!("更新包已下载{verified_hint}"));
                        None
                    };
                    self.update_state = UpdateState::Downloaded {
                        info,
                        result: res,
                        install_error,
                        auto_pending: false,
                    };
                }
                Ok(DownloadOutcome { result: Err(e) }) => {
                    self.download_rx = None;
                    self.last_check_failed = true;
                    if let UpdateState::Downloading { info, auto_apply, .. } = &self.update_state {
                        if *auto_apply {
                            self.auto_failed_tag = Some(info.tag.clone());
                        }
                        self.bus.set_update_available(Some((
                            info.tag.clone(),
                            format!("自动下载失败，1 分钟后自动重试：{e}"),
                        )));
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

        if let Some(rx) = &self.stage_rx {
            match rx.try_recv() {
                Ok(StageOutcome {
                    tag,
                    auto_apply,
                    result: Ok(exe),
                }) => {
                    let _ = auto_apply;
                    self.stage_rx = None;
                    self.trigger_graceful_restart(exe, &tag);
                    return;
                }
                Ok(StageOutcome {
                    tag,
                    auto_apply,
                    result: Err(err),
                }) => {
                    self.stage_rx = None;
                    if auto_apply {
                        self.auto_failed_tag = Some(tag.clone());
                        self.last_check_failed = true;
                    }
                    if let UpdateState::Downloaded {
                        install_error,
                        auto_pending,
                        ..
                    } = &mut self.update_state
                    {
                        *install_error = Some(err.clone());
                        *auto_pending = false;
                    }
                    self.bus.set_update_available(Some((
                        tag,
                        format!("更新包已校验，但自动替换未完成：{err}"),
                    )));
                    self.bus.toast(format!("自动替换失败：{err}"));
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.stage_rx = None;
                }
            }
        }

        if self.prefs.auto_install
            && self.stage_rx.is_none()
            && matches!(
                self.update_state,
                UpdateState::Downloaded {
                    auto_pending: true,
                    ..
                }
            )
            && !self.bus.is_remote_busy(UPDATE_IDLE_COOLDOWN)
        {
            self.start_staging(true);
        }
    }

    fn about_update_view(&self) -> View {
        let mut view = View::new();
        let (status_badge, status_title, status_detail, row_actions) = match &self.update_state {
            UpdateState::Idle => (
                Badge::new("正式通道", Tone::Neutral),
                format!("RustFlows v{CURRENT_VERSION}"),
                format!("发布源：github.com/{} · 启动与后台每 5 分钟自动检测", self.repo),
                vec![
                    ("检查更新".to_owned(), CHECK_UPDATE, true),
                    ("发布页".to_owned(), OPEN_RELEASE_URL, false),
                ],
            ),
            UpdateState::Checking => (
                Badge::new("检查中…", Tone::Accent),
                format!("RustFlows v{CURRENT_VERSION}"),
                format!("正在查询 github.com/{} 最新正式版…", self.repo),
                vec![("发布页".to_owned(), OPEN_RELEASE_URL, false)],
            ),
            UpdateState::UpToDate { latest } => (
                Badge::new("已是最新", Tone::Positive),
                format!("RustFlows v{CURRENT_VERSION}"),
                format!("已与最新正式版 {latest} 保持一致（github.com/{}）", self.repo),
                vec![
                    ("重新检查".to_owned(), CHECK_UPDATE, false),
                    ("发布页".to_owned(), OPEN_RELEASE_URL, false),
                ],
            ),
            UpdateState::Ahead { latest } => (
                Badge::new("超前版本", Tone::Accent),
                format!("RustFlows v{CURRENT_VERSION}"),
                format!("当前版本高于最新正式版 {latest}（本地构建或预发布版）"),
                vec![
                    ("重新检查".to_owned(), CHECK_UPDATE, false),
                    ("发布页".to_owned(), OPEN_RELEASE_URL, false),
                ],
            ),
            UpdateState::NoReleaseYet => (
                Badge::new("开发版", Tone::Accent),
                format!("RustFlows v{CURRENT_VERSION}"),
                format!("仓库 github.com/{} 尚未发布正式 Release", self.repo),
                vec![
                    ("重新检查".to_owned(), CHECK_UPDATE, false),
                    ("GitHub 仓库".to_owned(), OPEN_RELEASE_URL, false),
                ],
            ),
            UpdateState::Available(info) => {
                let date = if info.published_at.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", info.published_at)
                };
                let mut acts = Vec::new();
                if is_android_apk_updater() {
                    if let Some(asset) = &info.asset {
                        let size_suffix = if asset.size > 0 {
                            format!("（{}）", updater::format_bytes(asset.size))
                        } else {
                            String::new()
                        };
                        acts.push((format!("下载并安装 APK{size_suffix}"), DOWNLOAD_UPDATE, true));
                        acts.push(("镜像浏览器下载".to_owned(), OPEN_MIRROR_DOWNLOAD_URL, false));
                        acts.push(("复制链接".to_owned(), COPY_DOWNLOAD_URL, false));
                    }
                } else if is_ios_sandbox() {
                    if let Some(asset) = &info.asset {
                        let size_suffix = if asset.size > 0 {
                            format!("（{}）", updater::format_bytes(asset.size))
                        } else {
                            String::new()
                        };
                        acts.push((
                            format!("镜像下载 IPA{size_suffix}"),
                            OPEN_MIRROR_DOWNLOAD_URL,
                            true,
                        ));
                        acts.push(("Safari 直连".to_owned(), OPEN_DOWNLOAD_URL, false));
                        acts.push(("复制链接".to_owned(), COPY_DOWNLOAD_URL, false));
                    }
                } else if let Some(asset) = &info.asset {
                    let prefix = if updater::can_self_update() {
                        "立即更新"
                    } else {
                        "下载更新"
                    };
                    let label = if asset.size > 0 {
                        format!("{prefix}（{}）", updater::format_bytes(asset.size))
                    } else {
                        prefix.to_owned()
                    };
                    acts.push((label, DOWNLOAD_UPDATE, true));
                }
                acts.push(("发布页".to_owned(), OPEN_RELEASE_URL, false));
                acts.push(("重新检查".to_owned(), CHECK_UPDATE, false));
                (
                    Badge::new(format!("新版本 {}", info.tag), Tone::Positive),
                    format!("发现新版本 {}", info.tag),
                    format!("当前 v{CURRENT_VERSION} → {}{date}", info.title),
                    acts,
                )
            }
            UpdateState::Downloading {
                info, auto_apply, ..
            } => (
                Badge::new(
                    if *auto_apply { "自动更新中" } else { "下载中" },
                    Tone::Accent,
                ),
                format!("正在获取 {}", info.tag),
                if *auto_apply {
                    "正在下载安装包、校验 SHA-256，完成后将自动替换并恢复会话…".to_owned()
                } else {
                    "正在下载安装包并计算 SHA-256 校验和…".to_owned()
                },
                vec![("发布页".to_owned(), OPEN_RELEASE_URL, false)],
            ),
            UpdateState::Downloaded {
                info,
                result,
                auto_pending,
                ..
            } => {
                let staging = self.stage_rx.is_some();
                let mut acts = Vec::new();
                if !staging && is_android_apk_updater() && result.verified_against_checksums {
                    acts.push(("立即安装 APK".to_owned(), APPLY_UPDATE, true));
                    acts.push(("镜像浏览器下载".to_owned(), OPEN_MIRROR_DOWNLOAD_URL, false));
                } else if !staging && updater::can_self_update() && result.verified_against_checksums
                {
                    acts.push(("立即替换并重启".to_owned(), APPLY_UPDATE, true));
                    acts.push(("更新目录".to_owned(), OPEN_UPDATES_DIR, false));
                } else if !staging && !is_ios_sandbox() && !is_android_apk_updater() {
                    acts.push(("打开更新目录".to_owned(), OPEN_UPDATES_DIR, true));
                }
                acts.push(("发布页".to_owned(), OPEN_RELEASE_URL, false));
                let (badge, title, detail) = if staging {
                    (
                        Badge::new("正在安装…", Tone::Accent),
                        format!("正在替换 {}", info.tag),
                        "正在后台解压并校验替换程序，完成后将优雅重启并恢复连接…".to_owned(),
                    )
                } else if *auto_pending {
                    (
                        Badge::new("等待空闲更新", Tone::Accent),
                        format!("{} 已就绪", info.tag),
                        "当前正在远程控制，已暂停自动重启；空闲后将自动更新，也可点击下方按钮立即替换并重启。".to_owned(),
                    )
                } else {
                    (
                        Badge::new(
                            if result.verified_against_checksums {
                                "SHA-256 已校验"
                            } else {
                                "已下载"
                            },
                            Tone::Positive,
                        ),
                        format!("{} 已就绪", info.tag),
                        format!("已保存至 {}", result.path.display()),
                    )
                };
                (badge, title, detail, acts)
            }
            UpdateState::Error(_) => (
                Badge::new("检查失败", Tone::Warning),
                format!("RustFlows v{CURRENT_VERSION}"),
                "暂时无法获取 GitHub Releases 信息，请检查网络或代理设置".to_owned(),
                vec![
                    ("重试检查".to_owned(), CHECK_UPDATE, true),
                    ("发布页".to_owned(), OPEN_RELEASE_URL, false),
                ],
            ),
        };

        view = view.list_rows(vec![ListRow {
            badge: Some(status_badge),
            title: status_title,
            detail: status_detail,
            actions: row_actions,
        }]);

        if let UpdateState::Error(err) = &self.update_state {
            view = view.notice(
                Tone::Warning,
                "更新检查详情",
                err.clone(),
                None,
                vec![],
            );
        } else if let Some(err) = &self.last_silent_error {
            view = view.notice(
                Tone::Neutral,
                "上次后台自动检查失败（1 分钟后重试）",
                err.clone(),
                None,
                vec![("立即重试".to_owned(), CHECK_UPDATE, false)],
            );
        }
        if let UpdateState::Downloaded {
            install_error: Some(err),
            ..
        } = &self.update_state
        {
            view = view.notice(
                Tone::Warning,
                "自动替换未能完成（已保留校验后的更新包）",
                err.clone(),
                None,
                vec![],
            );
        }
        if let UpdateState::Available(_) = &self.update_state
            && (is_android_apk_updater() || is_ios_sandbox())
        {
            let hint = if is_android_apk_updater() {
                let is_headset =
                    rf_platform::device_profile().form == rf_platform::FormFactor::Headset;
                if is_headset {
                    "点击「下载并安装 APK」将自动下载并校验 quest.apk 的 SHA-256，校验通过后直接拉起系统安装器覆盖升级。"
                } else {
                    "点击「下载并安装 APK」将自动下载并校验 android.apk 的 SHA-256，校验通过后直接拉起系统安装器覆盖升级。"
                }
            } else {
                "点击「Safari 下载 IPA」在浏览器获取安装包，通过 AltStore / SideStore / TrollStore 覆盖签名更新。"
            };
            view = view.text(hint);
        }

        view = view
            .section("更新策略")
            .toggle(
                "自动检查新版本",
                "启动时及运行期间每 5 分钟检查一次（失败 1 分钟后重试，自动识别系统代理）",
                self.prefs.auto_check,
                TOGGLE_AUTO_CHECK,
            );
        if updater::can_self_update() {
            view = view.toggle(
                "发现正式新版自动更新并重启",
                "自动下载匹配架构的安装包并校验 SHA-256，校验通过后原地升级并恢复当前连接",
                self.prefs.auto_install,
                TOGGLE_AUTO_INSTALL,
            );
        }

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
        if let Some((edge, y_pct)) = self.bus.take_orb_pos() {
            let path = rf_session::prefs_path(&self.data_dir);
            let mut p = rf_session::Prefs::load(&path);
            p.orb_edge = edge.min(1);
            p.orb_y_pct = y_pct.clamp(5, 95);
            let _ = p.save(&path);
            self.ui_prefs = p;
        }
        if cfg!(target_os = "android") && self.waker.is_some() && !self.android_orb_synced {
            self.android_orb_synced = true;
            self.cached_overlay_perm = rf_platform::has_system_overlay_permission();
            self.cached_mobile_boot = rf_platform::mobile_boot_autostart();
            if self.ui_prefs.floating_orb && self.cached_overlay_perm {
                rf_platform::set_system_floating_orb(true, self.ui_prefs.orb_auto_hide);
            }
        }
        let perm_gen_now = if cfg!(target_os = "android") {
            rf_platform::platform_backend().permission_generation()
        } else {
            self.cached_perm_gen
        };
        if cfg!(any(target_os = "macos", target_os = "android"))
            && (perm_gen_now != self.cached_perm_gen
                || self
                    .perms_checked_ms
                    .is_none_or(|t| now_ms.saturating_sub(t) >= 1_500))
        {
            self.perms_checked_ms = Some(now_ms);
            let (screen_ok, ax_ok, ax_status, perm_gen) = read_system_perms();
            self.cached_perms = (screen_ok, ax_ok);
            self.cached_ax_status = ax_status;
            self.cached_perm_gen = perm_gen;
            if cfg!(target_os = "android") {
                self.cached_overlay_perm = rf_platform::has_system_overlay_permission();
                self.cached_mobile_boot = rf_platform::mobile_boot_autostart();
            }
        }
        if cfg!(target_os = "windows")
            && self
                .win_service_checked_ms
                .is_none_or(|t| now_ms.saturating_sub(t) >= 3_000)
        {
            self.win_service_checked_ms = Some(now_ms);
            self.cached_win_service = rf_platform::service_status();
        }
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
            if self.autostart.supported && !cfg!(target_os = "android") && !init_marker.exists() {
                if !self.autostart.enabled
                    && let Ok(st) = autostart::set(true, LaunchMode::Silent)
                {
                    self.autostart = st;
                }
                if let Some(parent) = init_marker.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(&init_marker, b"1\n");
            } else if self.autostart.supported
                && !cfg!(target_os = "android")
                && self.autostart.enabled
                && self.autostart.mode == LaunchMode::Agent
                && let Ok(st) = autostart::set(true, LaunchMode::Silent)
            {
                // 将旧版桌面自启的独立 `agent`（47803 单端口）无感升级为完整应用后台静默模式（`--silent`），
                // 避免与桌面 GUI 争抢 GitHub 设备目录中的 47801/47802 端口记录。
                self.autostart = st;
            } else if let Some(st) = autostart::refresh_path_if_enabled() {
                self.autostart = st;
            }
            if self.prefs.auto_check || self.prefs.auto_install {
                self.start_check(true);
            }
        } else if self.auto_checked
            && self.waker.is_some()
            && (self.prefs.auto_check || self.prefs.auto_install)
            && now_ms.saturating_sub(self.last_check_ms)
                >= if self.last_check_failed {
                    RETRY_CHECK_INTERVAL_MS
                } else {
                    AUTO_CHECK_INTERVAL_MS
                }
            && self.check_rx.is_none()
            && self.download_rx.is_none()
            && self.stage_rx.is_none()
            && !matches!(
                self.update_state,
                UpdateState::Downloaded {
                    auto_pending: true,
                    ..
                }
            )
        {
            self.last_check_ms = now_ms;
            // 每轮周期检查都重新允许自动安装：网络恢复或镜像可用后自动补装，绝不永久放弃某个版本。
            self.auto_failed_tag = None;
            self.start_check(true);
        }
        self.poll_jobs();
    }

    fn set_waker(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    fn settings_sections(&mut self) -> Vec<(String, View)> {
        let mut sections = Vec::new();
        if self.autostart.supported && !cfg!(target_os = "android") {
            let mut general = View::new().section("启动与权限").toggle(
                "开机自动启动",
                if self.autostart.enabled {
                    format!("已启用（{}）", self.autostart.location)
                } else {
                    "登录系统后自动启动，重启后仍可随时连接".to_owned()
                },
                self.autostart.enabled,
                TOGGLE_AUTOSTART,
            );
            if self.autostart.enabled {
                let is_silent = matches!(self.autostart.mode, LaunchMode::Silent | LaunchMode::Agent);
                general = general.toggle(
                    "后台静默开启（开机不弹主窗口）",
                    "登录系统后自动在后台静默启动全部远程桌面与键鼠服务，仅展示贴边小悬浮球",
                    is_silent,
                    TOGGLE_AUTOSTART_AGENT,
                );
            }
            general = general
                .section("快捷悬浮球与后台运行")
                .toggle(
                    "显示桌面快捷小悬浮球",
                    "全局置顶透明小悬浮球，左键一键显隐主窗口，右键打开快捷菜单，跨屏自由拖动",
                    self.ui_prefs.floating_orb,
                    TOGGLE_FLOATING_ORB,
                )
                .toggle(
                    "悬浮球自动贴边隐藏",
                    "拖动吸附左右屏幕边缘后，空闲 1.4 秒自动缩成纤细指示条，鼠标靠近瞬间滑出",
                    self.ui_prefs.orb_auto_hide,
                    TOGGLE_ORB_AUTO_HIDE,
                )
                .toggle(
                    "关闭主窗口时退到后台静默运行",
                    "点击窗口关闭按钮仅隐藏到悬浮球，不中断远程共享与连接；可在悬浮球右键或下方彻底退出",
                    self.ui_prefs.close_to_background,
                    TOGGLE_CLOSE_TO_BG,
                )
                .toolbar(
                    vec![Badge::new(
                        if self.ui_prefs.floating_orb {
                            if self.ui_prefs.orb_auto_hide {
                                "悬浮球：已开启 · 贴边隐藏"
                            } else {
                                "悬浮球：已开启 · 常显"
                            }
                        } else {
                            "悬浮球：已关闭"
                        },
                        if self.ui_prefs.floating_orb {
                            Tone::Positive
                        } else {
                            Tone::Neutral
                        },
                    )],
                    vec![ToolbarAction::new("完全退出 RustFlows", QUIT_APP)],
                );
            if let Some(e) = &self.autostart_error {
                general = general.notice(Tone::Negative, "开机启动设置失败", e.clone(), None, vec![]);
            }
            if cfg!(target_os = "macos") {
                let (screen_ok, ax_ok) = self.cached_perms;
                if !screen_ok || !ax_ok {
                    let s_lbl = if screen_ok { "已授权" } else { "未授权" };
                    let a_lbl = if ax_ok { "已授权" } else { "未授权" };
                    general = general.notice(
                        Tone::Warning,
                        format!("系统权限：录屏（{s_lbl}）· 辅助功能（{a_lbl}）"),
                        "点击请求授权并直达系统设置；若旧版残留导致无法勾选，先清理旧缓存再重启即可。",
                        None,
                        vec![
                            ("一键请求权限".to_owned(), OPEN_MAC_SCREEN_PERM, true),
                            ("清理旧权限缓存".to_owned(), RESET_MAC_TCC, false),
                        ],
                    );
                }
            }
            if cfg!(target_os = "windows") {
                let st = self.cached_win_service;
                let (svc_label, svc_tone) = if st.running {
                    ("系统服务：运行中（支持锁屏/UAC）", Tone::Positive)
                } else if st.installed {
                    ("系统服务：已安装（未运行）", Tone::Warning)
                } else {
                    ("系统服务：未安装", Tone::Neutral)
                };
                let svc_btn = if st.installed {
                    ToolbarAction::new("卸载系统服务", UNINSTALL_SERVICE)
                } else {
                    ToolbarAction::new("安装系统服务", INSTALL_SERVICE)
                };
                general = general.toolbar(
                    vec![Badge::new(svc_label, svc_tone)],
                    vec![svc_btn, ToolbarAction::new("以管理员重启", RELAUNCH_ADMIN)],
                );
            }
            sections.push(("常规".to_owned(), general));
        } else if cfg!(target_os = "android") {
            let is_headset =
                rf_platform::device_profile().form == rf_platform::FormFactor::Headset;
            let (screen_ok, _a11y_ok) = self.cached_perms;
            let ax_status = self.cached_ax_status;
            let ax_tone = match ax_status {
                rf_platform::AccessibilityStatus::Connected => Tone::Positive,
                rf_platform::AccessibilityStatus::Restricted
                | rf_platform::AccessibilityStatus::Unavailable => Tone::Warning,
                rf_platform::AccessibilityStatus::EnabledUnbound
                | rf_platform::AccessibilityStatus::NotEnabled => {
                    if is_headset {
                        Tone::Neutral
                    } else {
                        Tone::Warning
                    }
                }
            };
            let general = if is_headset {
                let screen_badge = if screen_ok {
                    Badge::new("被控投屏：已开启", Tone::Positive)
                } else {
                    Badge::new("被控投屏：未授权", Tone::Neutral)
                };
                let a11y_badge = Badge::new(ax_status.badge_label(true), ax_tone);
                let mut actions = vec![if screen_ok {
                    ToolbarAction::new("停止屏幕共享", ANDROID_STOP_SCREEN)
                } else {
                    ToolbarAction::new("授权屏幕共享", ANDROID_REQ_SCREEN).with_active(true)
                }];
                if !ax_status.is_connected() {
                    actions.push(ToolbarAction::new(ax_status.action_label(), ANDROID_REQ_A11Y));
                }
                let stream_badge = if let Some(t) = self.bus.stream_telemetry() {
                    let mut s = format!(
                        "{} · {} · 协商 {} / 实显 {} FPS",
                        t.route, t.codec, t.negotiated_fps, t.actual_fps
                    );
                    if let Some(rtt) = t.rtt_ms {
                        s.push_str(&format!(" · RTT {rtt}ms"));
                    }
                    if let (Some(p50), Some(p95)) =
                        (t.frame_interval_p50_ms, t.frame_interval_p95_ms)
                    {
                        s.push_str(&format!(" · 帧间隔 P50/P95 {p50}/{p95}ms"));
                    }
                    Badge::new(s, if t.actual_fps >= 24 { Tone::Positive } else { Tone::Warning })
                } else if let Some(hz) = rf_platform::platform_backend().display_refresh_hz() {
                    Badge::new(
                        format!("屏幕 {hz}Hz · 待机（连接后显示协商与实显帧率）"),
                        Tone::Neutral,
                    )
                } else {
                    Badge::new("待机 · 连接后显示协商与实显帧率", Tone::Neutral)
                };
                let badges = vec![
                    Badge::new("多屏工作区 & 3D 独立窗", Tone::Positive),
                    stream_badge,
                    Badge::new("手柄 & 外接键鼠（控制 PC 无需本机无障碍）", Tone::Positive),
                    screen_badge,
                    a11y_badge,
                ];
                View::new()
                    .section("头显空间工作站（Meta Quest / PICO / Android XR）")
                    .toolbar(badges, actions)
                    .text(ax_status.guidance_text(true))
            } else {
                let screen_badge = if screen_ok {
                    Badge::new("屏幕共享：已开启", Tone::Positive)
                } else {
                    Badge::new("屏幕共享：未授权", Tone::Warning)
                };
                let a11y_badge = Badge::new(ax_status.badge_label(false), ax_tone);
                let mut actions = vec![if screen_ok {
                    ToolbarAction::new("停止屏幕共享", ANDROID_STOP_SCREEN)
                } else {
                    ToolbarAction::new("授权屏幕共享", ANDROID_REQ_SCREEN).with_active(true)
                }];
                if !ax_status.is_connected() {
                    actions.push(ToolbarAction::new(ax_status.action_label(), ANDROID_REQ_A11Y));
                }
                View::new()
                    .section("移动工作站与被控权限（Android）")
                    .toolbar(
                        vec![
                            Badge::new("6 屏多视窗 & 分屏独立窗", Tone::Positive),
                            Badge::new("H.264 编解码 & RFT2 混合回退", Tone::Positive),
                            Badge::new("原生文件上传 & 剪贴板图片", Tone::Positive),
                            screen_badge,
                            a11y_badge,
                        ],
                        actions,
                    )
                    .text(ax_status.guidance_text(false))
            };
            let mut orb_actions = vec![ToolbarAction::new("退到后台保持在线", MOVE_TO_BG)];
            if !self.cached_overlay_perm {
                orb_actions.insert(
                    0,
                    ToolbarAction::new("授权系统全局悬浮球", REQUEST_ANDROID_OVERLAY)
                        .with_active(true),
                );
            }
            let general = general
                .section("快捷悬浮球与后台常驻")
                .toggle(
                    "显示快捷小悬浮球",
                    if self.cached_overlay_perm {
                        "已开启应用内 + 系统跨应用全局悬浮球，切回桌面或其他应用也能一键唤回"
                    } else {
                        "应用内贴边悬浮球已就绪；授予系统悬浮窗权限后可在其他应用上方全局显示"
                    },
                    self.ui_prefs.floating_orb,
                    TOGGLE_FLOATING_ORB,
                )
                .toggle(
                    "悬浮球自动贴边隐藏",
                    "拖动吸附左右屏幕边缘，空闲自动半隐藏成细长指示条，轻点即滑出",
                    self.ui_prefs.orb_auto_hide,
                    TOGGLE_ORB_AUTO_HIDE,
                )
                .toggle(
                    "开机后台静默驻留",
                    "设备开机或更新后自动在后台启动常驻服务与悬浮球，保持在线随时可连",
                    self.cached_mobile_boot,
                    TOGGLE_ANDROID_BOOT,
                )
                .toolbar(
                    vec![Badge::new(
                        if self.cached_overlay_perm {
                            "全局悬浮窗：已授权"
                        } else {
                            "全局悬浮窗：未授权"
                        },
                        if self.cached_overlay_perm {
                            Tone::Positive
                        } else {
                            Tone::Warning
                        },
                    )],
                    orb_actions,
                );
            sections.push(("常规".to_owned(), general));
        } else if cfg!(target_os = "ios") {
            let general = View::new()
                .section("快捷悬浮球与显示（iOS）")
                .toggle(
                    "显示应用内快捷小悬浮球",
                    "沿屏幕左右边缘自由拖动，单手一键切换设备中心、远程桌面、终端与设置",
                    self.ui_prefs.floating_orb,
                    TOGGLE_FLOATING_ORB,
                )
                .toggle(
                    "悬浮球自动贴边隐藏",
                    "空闲 2.2 秒自动半隐藏贴边，观看远程桌面时零遮挡，轻点即展开",
                    self.ui_prefs.orb_auto_hide,
                    TOGGLE_ORB_AUTO_HIDE,
                )
                .text("说明：iOS 系统沙盒限制跨应用悬浮窗与开机后台自启，RustFlows 已在应用内完整提供贴边悬浮球与快捷操作菜单。");
            sections.push(("常规".to_owned(), general));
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
                let next_mode = if matches!(self.autostart.mode, LaunchMode::Silent | LaunchMode::Agent) {
                    LaunchMode::App
                } else {
                    LaunchMode::Silent
                };
                match autostart::set(true, next_mode) {
                    Ok(st) => {
                        self.autostart = st;
                        self.autostart_error = None;
                        self.bus.toast(if next_mode == LaunchMode::Silent {
                            "已开启后台静默自启（开机不弹主窗口，常驻悬浮球与共享）"
                        } else {
                            "已切换为开机正常弹出主窗口"
                        });
                    }
                    Err(e) => {
                        self.autostart_error = Some(e);
                    }
                }
            }
            TOGGLE_FLOATING_ORB => {
                let path = rf_session::prefs_path(&self.data_dir);
                let mut p = rf_session::Prefs::load(&path);
                p.floating_orb = !p.floating_orb;
                if p.save(&path).is_ok() {
                    self.ui_prefs = p;
                    apply_orb_prefs_to_bus(&self.bus, &self.ui_prefs);
                    rf_platform::set_system_floating_orb(
                        self.ui_prefs.floating_orb,
                        self.ui_prefs.orb_auto_hide,
                    );
                    self.bus.toast(if self.ui_prefs.floating_orb {
                        "已开启快捷小悬浮球"
                    } else {
                        "已隐藏快捷小悬浮球"
                    });
                }
            }
            TOGGLE_ORB_AUTO_HIDE => {
                let path = rf_session::prefs_path(&self.data_dir);
                let mut p = rf_session::Prefs::load(&path);
                p.orb_auto_hide = !p.orb_auto_hide;
                if p.save(&path).is_ok() {
                    self.ui_prefs = p;
                    apply_orb_prefs_to_bus(&self.bus, &self.ui_prefs);
                    if self.ui_prefs.floating_orb {
                        rf_platform::set_system_floating_orb(true, self.ui_prefs.orb_auto_hide);
                    }
                    self.bus.toast(if self.ui_prefs.orb_auto_hide {
                        "已开启悬浮球空闲自动贴边隐藏"
                    } else {
                        "已关闭贴边隐藏，悬浮球将保持常显"
                    });
                }
            }
            TOGGLE_CLOSE_TO_BG => {
                let path = rf_session::prefs_path(&self.data_dir);
                let mut p = rf_session::Prefs::load(&path);
                p.close_to_background = !p.close_to_background;
                if p.save(&path).is_ok() {
                    self.ui_prefs = p;
                    apply_orb_prefs_to_bus(&self.bus, &self.ui_prefs);
                    self.bus.toast(if self.ui_prefs.close_to_background {
                        "关闭主窗口时将自动隐藏到后台与悬浮球"
                    } else {
                        "关闭主窗口时将直接退出程序"
                    });
                }
            }
            TOGGLE_ANDROID_BOOT => {
                let next = !self.cached_mobile_boot;
                rf_platform::set_mobile_boot_autostart(next);
                self.cached_mobile_boot = next;
                self.bus.toast(if next {
                    "已开启开机后台静默驻留"
                } else {
                    "已关闭开机后台静默驻留"
                });
            }
            REQUEST_ANDROID_OVERLAY => {
                self.perms_checked_ms = None;
                let _ = rf_platform::request_system_overlay_permission();
                self.bus.toast("请在系统设置中允许 RustFlows「显示在其他应用上层」，返回后自动启用全局悬浮球");
            }
            MOVE_TO_BG => {
                if self.ui_prefs.floating_orb {
                    rf_platform::set_system_floating_orb(true, self.ui_prefs.orb_auto_hide);
                }
                rf_platform::move_app_to_background();
            }
            QUIT_APP => {
                self.bus.request_exit();
            }
            RELAUNCH_ADMIN => match rf_platform::relaunch_as_admin() {
                Ok(()) => std::process::exit(0),
                Err(e) => self.bus.toast(e),
            },
            INSTALL_SERVICE => {
                self.win_service_checked_ms = None;
                let st = rf_platform::service_status();
                self.cached_win_service = st;
                if st.elevated {
                    match rf_platform::install_service(Some(&self.data_dir)) {
                        Ok(()) => self.bus.toast("已安装并启动 RustFlows Windows 系统服务"),
                        Err(e) => self.bus.toast(e),
                    }
                } else {
                    let arg = format!(
                        "service install --data-dir \"{}\"",
                        self.data_dir.display()
                    );
                    match rf_platform::launch_elevated_service_cmd(&arg) {
                        Ok(()) => self.bus.toast("已弹出 UAC 授权窗口安装系统服务，请确认"),
                        Err(e) => self.bus.toast(e),
                    }
                }
            }
            UNINSTALL_SERVICE => {
                self.win_service_checked_ms = None;
                let st = rf_platform::service_status();
                self.cached_win_service = st;
                if st.elevated {
                    match rf_platform::uninstall_service() {
                        Ok(()) => self.bus.toast("已停止并卸载 RustFlows Windows 系统服务"),
                        Err(e) => self.bus.toast(e),
                    }
                } else {
                    match rf_platform::launch_elevated_service_cmd("service uninstall") {
                        Ok(()) => self.bus.toast("已弹出 UAC 授权窗口卸载系统服务，请确认"),
                        Err(e) => self.bus.toast(e),
                    }
                }
            }
            OPEN_MAC_SCREEN_PERM => {
                self.perms_checked_ms = None;
                let backend = rf_platform::platform_backend();
                let screen_ok = backend.permission(rf_platform::Permission::ScreenCapture)
                    == rf_platform::PermissionState::Granted;
                let ax_ok = backend.permission(rf_platform::Permission::Accessibility)
                    == rf_platform::PermissionState::Granted;
                if !screen_ok {
                    let _ = backend.request_permission(rf_platform::Permission::ScreenCapture);
                }
                if !ax_ok {
                    let _ = backend.request_permission(rf_platform::Permission::Accessibility);
                }
                let anchor = if !screen_ok {
                    "Privacy_ScreenCapture"
                } else {
                    "Privacy_Accessibility"
                };
                let url = format!(
                    "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?{anchor}"
                );
                if updater::open_target(&url).is_err() {
                    let legacy = format!(
                        "x-apple.systempreferences:com.apple.preference.security?{anchor}"
                    );
                    if let Err(e) = updater::open_target(&legacy) {
                        self.bus.toast(format!("无法打开系统设置：{e}"));
                    }
                }
            }
            RESET_MAC_TCC => {
                self.perms_checked_ms = None;
                #[cfg(target_os = "macos")]
                {
                    let _ = std::process::Command::new("/usr/bin/tccutil")
                        .args(["reset", "ScreenCapture", "dev.rustflows.app"])
                        .status();
                    let _ = std::process::Command::new("/usr/bin/tccutil")
                        .args(["reset", "Accessibility", "dev.rustflows.app"])
                        .status();
                    let backend = rf_platform::platform_backend();
                    let _ = backend.request_permission(rf_platform::Permission::ScreenCapture);
                    let _ = backend.request_permission(rf_platform::Permission::Accessibility);
                    let _ = updater::open_target(
                        "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_ScreenCapture",
                    );
                    self.bus.toast("已清理旧签名权限缓存，请在系统设置中勾选 RustFlows 并重启");
                }
            }
            ANDROID_REQ_SCREEN => {
                self.perms_checked_ms = None;
                self.bus.request_desktop_start_sharing();
                if rf_platform::platform_backend()
                    .request_permission(rf_platform::Permission::ScreenCapture)
                {
                    self.bus.toast("请在系统弹窗中点击「立即开始」允许屏幕共享");
                } else {
                    self.bus.toast("当前无法调起系统屏幕共享弹窗，请重试");
                }
            }
            ANDROID_STOP_SCREEN => {
                self.perms_checked_ms = None;
                rf_platform::platform_backend().stop_screen_capture();
                let (screen_ok, ax_ok, ax_status, perm_gen) = read_system_perms();
                self.cached_perms = (screen_ok, ax_ok);
                self.cached_ax_status = ax_status;
                self.cached_perm_gen = perm_gen;
                self.bus.toast("已停止本机屏幕采集");
            }
            ANDROID_REQ_A11Y => {
                self.perms_checked_ms = None;
                let is_headset =
                    rf_platform::device_profile().form == rf_platform::FormFactor::Headset;
                let outcome = rf_platform::platform_backend().open_accessibility_settings();
                let (screen_ok, ax_ok, ax_status, perm_gen) = read_system_perms();
                self.cached_perms = (screen_ok, ax_ok);
                self.cached_ax_status = ax_status;
                self.cached_perm_gen = perm_gen;
                self.bus.toast(outcome.toast_message(is_headset));
            }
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
                self.last_silent_error = None;
                self.start_check(false);
            }
            DOWNLOAD_UPDATE => self.start_download(updater::can_self_update(), true),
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
            OPEN_MIRROR_DOWNLOAD_URL => {
                let raw = match &self.update_state {
                    UpdateState::Available(i)
                    | UpdateState::Downloading { info: i, .. }
                    | UpdateState::Downloaded { info: i, .. } => i
                        .asset
                        .as_ref()
                        .map(|a| a.download_url.clone())
                        .unwrap_or_else(|| i.html_url.clone()),
                    _ => format!("https://github.com/{}/releases/latest", self.repo),
                };
                let url = updater::primary_mirror_url(&raw);
                match updater::open_target(&url) {
                    Ok(()) => self.bus.toast("已通过加速镜像在系统浏览器开始下载"),
                    Err(e) => {
                        let _ = rf_platform::platform_backend().set_clipboard_text(&url);
                        self.bus.toast(format!("{e}（已复制镜像链接，请粘贴到浏览器下载）"));
                    }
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
                writeln!(out, "当前 v{CURRENT_VERSION} 已是最新正式版（{latest}）")?;
                Ok(CommandOutcome::Success)
            }
            Ok(CheckOutcome::Ahead { latest, .. }) => {
                writeln!(
                    out,
                    "当前 v{CURRENT_VERSION} 高于最新正式版 {latest}（本地构建或预发布版）"
                )?;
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
