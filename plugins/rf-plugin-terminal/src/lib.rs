//! SSH 终端插件（多标签会话、主机簿、`~/.ssh/config` 自动导入、历史回看与加密隧道）。
//!
//! 桌面平台：在伪终端中运行系统 OpenSSH 连接标准 sshd，终端画面由 `rf-terminal`
//! 解析，统一 UI 绘制。沿用用户的 `~/.ssh/config`、密钥、ssh-agent 和 known_hosts；
//! 未知主机由 OpenSSH 在终端中显示指纹，用户核对后输入 yes 才会继续（不使用
//! `accept-new` 或 `no`），主机密钥变化时拒绝连接。密码只由 OpenSSH 从终端读取。
//!
//! 移动平台：支持 `pty://` 内置受控 PTY 与基于 `russh`（`ring` 后端）的纯 Rust 内置 SSH
//! （同样支持 `user@rf://` 加密隧道），严格按 `known_hosts.txt` 校验主机密钥，密码在终端内不回显读取。

mod hosts;
mod keys;
mod screen;
mod session;
#[cfg(any(target_os = "android", target_os = "ios"))]
mod ssh_embedded;

use std::path::PathBuf;

use rf_plugin::{
    ActionId, AppBus, Badge, Capability, CapabilitySet, FieldId, Key, KeyInput, ListRow, Manifest,
    Maturity, Modifiers, PageId, PageSpec, Plugin, SHOW_SOFT_KEYBOARD, TabItem, Tone, ToolbarAction, View,
    Waker,
};
use rf_session::shell_presets::{PRESETS, ShellProfile};
use rf_ssh::SshEndpoint;

const DESKTOP: bool = cfg!(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "windows"
));

const MANIFEST: Manifest = Manifest {
    id: "rustflows.terminal",
    name: "SSH 终端",
    summary: if DESKTOP {
        "多标签 OpenSSH 终端、主机簿、~/.ssh/config 导入、历史回看与加密隧道；严格按 known_hosts 校验主机密钥。"
    } else {
        "多标签终端、主机簿、历史回看、内置 pty:// 远端 PTY 与纯 Rust 内置 SSH（支持 user@rf:// 加密隧道）；严格按 known_hosts 校验主机密钥。"
    },
    maturity: Maturity::Ready,
    capabilities: CapabilitySet::EMPTY
        .with(Capability::Terminal)
        .with(Capability::SshForward),
    platforms: rf_plugin::ALL_PLATFORMS,
};

/// 终端页面。
pub const PAGE: PageId = PageId("terminal");
/// 目标输入框。
pub const TARGET: FieldId = FieldId("target");
/// 主机簿别名输入框。
pub const HOST_ALIAS: FieldId = FieldId("terminal-host-alias");
/// 连接。
pub const CONNECT: ActionId = ActionId("connect");
/// 断开。
pub const DISCONNECT: ActionId = ActionId("disconnect");
/// 关闭当前标签。
pub const CLOSE: ActionId = ActionId("close");

const MAX_TABS: usize = 8;
const NEW_TAB: ActionId = ActionId("terminal-new-tab");
const SAVE_HOST: ActionId = ActionId("terminal-save-host");
const SCROLL_UP: ActionId = ActionId("terminal-scroll-up");
const SCROLL_DOWN: ActionId = ActionId("terminal-scroll-down");
const SCROLL_BOTTOM: ActionId = ActionId("terminal-scroll-bottom");
const COPY_SCREEN: ActionId = ActionId("terminal-copy-screen");
const CLEAR_SCREEN: ActionId = ActionId("terminal-clear");
const TOGGLE_TOOLS: ActionId = ActionId("terminal-tools");
const TOGGLE_SNIPPETS: ActionId = ActionId("terminal-snippets");
const SWITCH_PROFILE: ActionId = ActionId("terminal-switch-profile");
const MORE_KEYS: ActionId = ActionId("terminal-more-keys");
const PRIMARY_KEYS: usize = 7;
// 触摸、手柄点击和实体键共用键盘编码器，包括 DECCKM 应用光标模式。
const SOFT_KEYS: &[(ActionId, &str, Key, bool)] = &[
    (ActionId("terminal-key-esc"), "Esc", Key::Escape, false),
    (ActionId("terminal-key-tab"), "Tab", Key::Tab, false),
    (
        ActionId("terminal-key-ctrl-c"),
        "Ctrl+C",
        Key::Char('c'),
        true,
    ),
    (ActionId("terminal-key-left"), "←", Key::Left, false),
    (ActionId("terminal-key-up"), "↑", Key::Up, false),
    (ActionId("terminal-key-down"), "↓", Key::Down, false),
    (ActionId("terminal-key-right"), "→", Key::Right, false),
    (ActionId("terminal-key-enter"), "回车", Key::Enter, false),
    (
        ActionId("terminal-key-backspace"),
        "退格",
        Key::Backspace,
        false,
    ),
    (ActionId("terminal-key-home"), "Home", Key::Home, false),
    (ActionId("terminal-key-end"), "End", Key::End, false),
    (
        ActionId("terminal-key-ctrl-d"),
        "Ctrl+D",
        Key::Char('d'),
        true,
    ),
    (
        ActionId("terminal-key-ctrl-z"),
        "Ctrl+Z",
        Key::Char('z'),
        true,
    ),
    (ActionId("terminal-key-pipe"), "|", Key::Char('|'), false),
    (ActionId("terminal-key-tilde"), "~", Key::Char('~'), false),
    (ActionId("terminal-key-slash"), "/", Key::Char('/'), false),
];

fn soft_key(action: ActionId) -> Option<KeyInput> {
    let &(_, _, key, ctrl) = SOFT_KEYS.iter().find(|(id, ..)| *id == action)?;
    Some(KeyInput::Key {
        key,
        mods: Modifiers {
            ctrl,
            ..Modifiers::default()
        },
    })
}

const REFRESH_CONFIG: ActionId = ActionId("terminal-refresh-config");
const RECONNECT: ActionId = ActionId("terminal-reconnect");
const ENABLE_AND_RECONNECT: ActionId = ActionId("terminal-enable-reconnect");
const SELECT_TAB: [ActionId; MAX_TABS] = [
    ActionId("terminal-tab-0"),
    ActionId("terminal-tab-1"),
    ActionId("terminal-tab-2"),
    ActionId("terminal-tab-3"),
    ActionId("terminal-tab-4"),
    ActionId("terminal-tab-5"),
    ActionId("terminal-tab-6"),
    ActionId("terminal-tab-7"),
];
const CLOSE_TAB: [ActionId; MAX_TABS] = [
    ActionId("terminal-close-0"),
    ActionId("terminal-close-1"),
    ActionId("terminal-close-2"),
    ActionId("terminal-close-3"),
    ActionId("terminal-close-4"),
    ActionId("terminal-close-5"),
    ActionId("terminal-close-6"),
    ActionId("terminal-close-7"),
];
const CONNECT_SAVED: [ActionId; 16] = [
    ActionId("terminal-saved-0"),
    ActionId("terminal-saved-1"),
    ActionId("terminal-saved-2"),
    ActionId("terminal-saved-3"),
    ActionId("terminal-saved-4"),
    ActionId("terminal-saved-5"),
    ActionId("terminal-saved-6"),
    ActionId("terminal-saved-7"),
    ActionId("terminal-saved-8"),
    ActionId("terminal-saved-9"),
    ActionId("terminal-saved-10"),
    ActionId("terminal-saved-11"),
    ActionId("terminal-saved-12"),
    ActionId("terminal-saved-13"),
    ActionId("terminal-saved-14"),
    ActionId("terminal-saved-15"),
];
const DELETE_SAVED: [ActionId; 16] = [
    ActionId("terminal-del-saved-0"),
    ActionId("terminal-del-saved-1"),
    ActionId("terminal-del-saved-2"),
    ActionId("terminal-del-saved-3"),
    ActionId("terminal-del-saved-4"),
    ActionId("terminal-del-saved-5"),
    ActionId("terminal-del-saved-6"),
    ActionId("terminal-del-saved-7"),
    ActionId("terminal-del-saved-8"),
    ActionId("terminal-del-saved-9"),
    ActionId("terminal-del-saved-10"),
    ActionId("terminal-del-saved-11"),
    ActionId("terminal-del-saved-12"),
    ActionId("terminal-del-saved-13"),
    ActionId("terminal-del-saved-14"),
    ActionId("terminal-del-saved-15"),
];
const CONNECT_SSH_CFG: [ActionId; 12] = [
    ActionId("terminal-cfg-0"),
    ActionId("terminal-cfg-1"),
    ActionId("terminal-cfg-2"),
    ActionId("terminal-cfg-3"),
    ActionId("terminal-cfg-4"),
    ActionId("terminal-cfg-5"),
    ActionId("terminal-cfg-6"),
    ActionId("terminal-cfg-7"),
    ActionId("terminal-cfg-8"),
    ActionId("terminal-cfg-9"),
    ActionId("terminal-cfg-10"),
    ActionId("terminal-cfg-11"),
];
const DEV_PAGE_SIZE: usize = 24;
const CONNECT_RF_DEV: [ActionId; DEV_PAGE_SIZE] = [
    ActionId("terminal-rf-dev-0"),
    ActionId("terminal-rf-dev-1"),
    ActionId("terminal-rf-dev-2"),
    ActionId("terminal-rf-dev-3"),
    ActionId("terminal-rf-dev-4"),
    ActionId("terminal-rf-dev-5"),
    ActionId("terminal-rf-dev-6"),
    ActionId("terminal-rf-dev-7"),
    ActionId("terminal-rf-dev-8"),
    ActionId("terminal-rf-dev-9"),
    ActionId("terminal-rf-dev-10"),
    ActionId("terminal-rf-dev-11"),
    ActionId("terminal-rf-dev-12"),
    ActionId("terminal-rf-dev-13"),
    ActionId("terminal-rf-dev-14"),
    ActionId("terminal-rf-dev-15"),
    ActionId("terminal-rf-dev-16"),
    ActionId("terminal-rf-dev-17"),
    ActionId("terminal-rf-dev-18"),
    ActionId("terminal-rf-dev-19"),
    ActionId("terminal-rf-dev-20"),
    ActionId("terminal-rf-dev-21"),
    ActionId("terminal-rf-dev-22"),
    ActionId("terminal-rf-dev-23"),
];
const CONNECT_RF_PTY: [ActionId; DEV_PAGE_SIZE] = [
    ActionId("terminal-rf-pty-0"),
    ActionId("terminal-rf-pty-1"),
    ActionId("terminal-rf-pty-2"),
    ActionId("terminal-rf-pty-3"),
    ActionId("terminal-rf-pty-4"),
    ActionId("terminal-rf-pty-5"),
    ActionId("terminal-rf-pty-6"),
    ActionId("terminal-rf-pty-7"),
    ActionId("terminal-rf-pty-8"),
    ActionId("terminal-rf-pty-9"),
    ActionId("terminal-rf-pty-10"),
    ActionId("terminal-rf-pty-11"),
    ActionId("terminal-rf-pty-12"),
    ActionId("terminal-rf-pty-13"),
    ActionId("terminal-rf-pty-14"),
    ActionId("terminal-rf-pty-15"),
    ActionId("terminal-rf-pty-16"),
    ActionId("terminal-rf-pty-17"),
    ActionId("terminal-rf-pty-18"),
    ActionId("terminal-rf-pty-19"),
    ActionId("terminal-rf-pty-20"),
    ActionId("terminal-rf-pty-21"),
    ActionId("terminal-rf-pty-22"),
    ActionId("terminal-rf-pty-23"),
];
const TERM_DEV_SEARCH: rf_plugin::FieldId = rf_plugin::FieldId("terminal-rf-dev-search");
const TERM_DEV_PREV: ActionId = ActionId("terminal-rf-dev-prev");
const TERM_DEV_NEXT: ActionId = ActionId("terminal-rf-dev-next");
const CONNECT_RECENT: [ActionId; 8] = [
    ActionId("terminal-recent-0"),
    ActionId("terminal-recent-1"),
    ActionId("terminal-recent-2"),
    ActionId("terminal-recent-3"),
    ActionId("terminal-recent-4"),
    ActionId("terminal-recent-5"),
    ActionId("terminal-recent-6"),
    ActionId("terminal-recent-7"),
];
const RUN_SNIPPET: [ActionId; 8] = [
    ActionId("terminal-snip-0"),
    ActionId("terminal-snip-1"),
    ActionId("terminal-snip-2"),
    ActionId("terminal-snip-3"),
    ActionId("terminal-snip-4"),
    ActionId("terminal-snip-5"),
    ActionId("terminal-snip-6"),
    ActionId("terminal-snip-7"),
];

const MAX_TARGET_LEN: usize = 256;
const DEFAULT_AGENT_PORT: u16 = 47803;
const DEFAULT_DESKTOP_PORT: u16 = 47802;

/// 解析经 RustFlows 隧道转发的 SSH 目标：`[user@]rf://<地址[:端口] 或 64 位设备指纹>`。
pub fn parse_rf_target(input: &str) -> Option<(String, String)> {
    let trimmed = input.trim();
    let (user, dest) = if let Some((u, rest)) = trimmed.split_once("@rf://") {
        (u.trim().to_owned(), rest.trim().to_owned())
    } else if let Some(rest) = trimmed.strip_prefix("rf://") {
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_default();
        (user, rest.trim().to_owned())
    } else {
        return None;
    };
    (!user.is_empty() && !dest.is_empty()).then_some((user, dest))
}

/// 解析 `user@host`、`user@host:port`、`user@[v6]:port`；省略用户时使用当前登录用户。
pub fn parse_target(input: &str) -> Result<SshEndpoint, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("请输入目标，例如 user@host 或 user@host:2222".to_owned());
    }
    let (user, rest) = match input.rsplit_once('@') {
        Some((u, r)) => (u.to_owned(), r),
        None => (
            std::env::var("USER")
                .or_else(|_| std::env::var("USERNAME"))
                .map_err(|_| "无法确定本机用户名，请写成 user@host".to_owned())?,
            input,
        ),
    };
    let bad_port = |p: &str| format!("端口不正确：{p}");
    let (host, port) = if let Some(v6) = rest.strip_prefix('[') {
        let (host, after) = v6
            .split_once(']')
            .ok_or_else(|| "IPv6 地址缺少 ]".to_owned())?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().map_err(|_| bad_port(p))?,
            None if after.is_empty() => 22,
            None => return Err(format!("无法识别：{after}")),
        };
        (host, port)
    } else {
        match rest.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h, p.parse().map_err(|_| bad_port(p))?),
            _ => (rest, 22),
        }
    };
    SshEndpoint::new(&user, host, port).map_err(|e| format!("目标不正确：{e}"))
}

struct ActiveTerminal {
    label: String,
    target: String,
    path_tag: Option<String>,
    profile: ShellProfile,
    session: session::Session,
    _proxy: Option<rf_session::LocalSshProxy>,
}

#[derive(Default)]
struct TerminalPlugin {
    data_dir: Option<PathBuf>,
    personal: Option<rf_personal::Personal>,
    bus: AppBus,
    attention: bool,
    target: String,
    host_alias: String,
    error: Option<String>,
    cols: u16,
    rows: u16,
    waker: Option<Waker>,
    sessions: Vec<ActiveTerminal>,
    /// 当前显示的标签下标；`None` 表示处于“主机簿 / 新建连接”视图。
    active_tab: Option<usize>,
    saved_hosts: Vec<hosts::SavedHost>,
    ssh_config_hosts: Vec<hosts::SshConfigHost>,
    recent: Vec<String>,
    snippets_open: bool,
    tools_open: bool,
    more_keys: bool,
    rf_dev_search: String,
    rf_dev_page: usize,
    restore_checked: bool,
}

/// 创建插件实例（仅标准直连 SSH）。
pub fn plugin() -> Box<dyn Plugin> {
    plugin_with_data_dir(None)
}

/// 创建支持经 RustFlows 加密隧道（`user@rf://...`）与内置 PTY（`pty://...`）的终端插件。
pub fn plugin_with_data_dir(data_dir: Option<PathBuf>) -> Box<dyn Plugin> {
    plugin_with_context(data_dir, None, AppBus::new())
}

/// 创建支持经 RustFlows 加密隧道与 Git 账号 P2P / 兜底通道的终端插件。
pub fn plugin_with_personal(
    data_dir: Option<PathBuf>,
    personal: Option<rf_personal::Personal>,
) -> Box<dyn Plugin> {
    plugin_with_context(data_dir, personal, AppBus::new())
}

/// 创建完整终端插件（接入个人目录与应用总线）。
pub fn plugin_with_context(
    data_dir: Option<PathBuf>,
    personal: Option<rf_personal::Personal>,
    bus: AppBus,
) -> Box<dyn Plugin> {
    let saved_hosts = data_dir
        .as_deref()
        .map(hosts::load_saved_hosts)
        .unwrap_or_default();
    let recent = data_dir
        .as_deref()
        .map(hosts::load_recent)
        .unwrap_or_default();
    let ssh_config_hosts = if DESKTOP {
        hosts::load_user_ssh_config()
    } else {
        Vec::new()
    };
    Box::new(TerminalPlugin {
        data_dir,
        personal,
        bus,
        cols: 80,
        rows: 24,
        saved_hosts,
        ssh_config_hosts,
        recent,
        ..TerminalPlugin::default()
    })
}

impl TerminalPlugin {
    fn current_session(&self) -> Option<&ActiveTerminal> {
        self.active_tab.and_then(|i| self.sessions.get(i))
    }

    fn current_session_mut(&mut self) -> Option<&mut ActiveTerminal> {
        self.active_tab.and_then(|i| self.sessions.get_mut(i))
    }

    fn push_session(&mut self, tab: ActiveTerminal) {
        if self.sessions.len() >= MAX_TABS {
            self.error = Some(format!("最多同时打开 {MAX_TABS} 个终端标签，请先关闭一个"));
            return;
        }
        self.sessions.push(tab);
        self.active_tab = Some(self.sessions.len() - 1);
        self.error = None;
    }

    fn close_tab(&mut self, idx: usize) {
        if idx >= self.sessions.len() {
            return;
        }
        self.sessions.remove(idx);
        self.active_tab = match self.active_tab {
            None => None,
            Some(cur) if cur == idx => {
                if self.sessions.is_empty() {
                    None
                } else {
                    Some(idx.min(self.sessions.len() - 1))
                }
            }
            Some(cur) if cur > idx => Some(cur - 1),
            Some(cur) => Some(cur),
        };
    }

    fn record_recent(&mut self, target: &str) {
        let t = target.trim();
        if t.is_empty() {
            return;
        }
        self.recent.retain(|x| x != t);
        self.recent.insert(0, t.to_owned());
        self.recent.truncate(CONNECT_RECENT.len());
        if let Some(dir) = &self.data_dir {
            hosts::save_recent(dir, &self.recent);
        }
    }

    fn save_current_host(&mut self) {
        let target = self.target.trim().to_owned();
        if target.is_empty() {
            self.error = Some("请先填写目标地址，再保存到主机簿".to_owned());
            return;
        }
        let name = if self.host_alias.trim().is_empty() {
            target.clone()
        } else {
            self.host_alias.trim().to_owned()
        };
        let group = if parse_rf_target(&target).is_some() {
            "加密隧道".to_owned()
        } else {
            "常用主机".to_owned()
        };
        self.saved_hosts.retain(|h| h.target != target);
        self.saved_hosts.insert(
            0,
            hosts::SavedHost {
                name: name.clone(),
                target,
                group,
            },
        );
        self.saved_hosts.truncate(CONNECT_SAVED.len());
        if let Some(dir) = &self.data_dir {
            hosts::save_saved_hosts(dir, &self.saved_hosts);
        }
        self.host_alias.clear();
        self.error = None;
        self.bus.toast(format!("已保存主机「{name}」"));
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    fn connect_ssh_alias(&mut self, alias: &str) {
        if alias.is_empty() || alias.starts_with('-') {
            return;
        }
        let args = vec![
            "-o".to_owned(),
            "StrictHostKeyChecking=ask".to_owned(),
            "--".to_owned(),
            alias.to_owned(),
        ];
        match session::Session::spawn("ssh", &args, self.cols, self.rows, self.waker.clone()) {
            Ok(s) => {
                self.record_recent(alias);
                self.push_session(ActiveTerminal {
                    label: alias.to_owned(),
                    target: alias.to_owned(),
                    profile: ShellProfile::Unix,
                    path_tag: Some("SSH Config".to_owned()),
                    session: s,
                    _proxy: None,
                });
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn connect_target(&mut self, raw: &str) {
        let trimmed = raw.trim().to_owned();
        if trimmed.is_empty() {
            self.error = Some("请输入目标，例如 user@host 或 user@rf://地址或指纹".to_owned());
            return;
        }
        // 若恰好匹配 `~/.ssh/config` 中的主机别名，直接交由 OpenSSH 解析完整配置。
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        if self.ssh_config_hosts.iter().any(|h| h.alias == trimmed) {
            self.connect_ssh_alias(&trimmed);
            return;
        }
        if let Some(dest) = trimmed
            .strip_prefix("pty://")
            .or_else(|| trimmed.strip_prefix("shell://"))
        {
            self.connect_rf_pty(dest.trim());
            return;
        }
        if let Some((user, dest)) = parse_rf_target(&trimmed) {
            self.connect_over_rustflows(&user, &dest);
            return;
        }
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        let result = {
            use rf_ssh::{AuthMethod, OpenSshCommand, SshConfig};
            parse_target(&trimmed).and_then(|endpoint| {
                let label = endpoint.destination();
                let config = SshConfig::new(endpoint, AuthMethod::Auto)
                    .map_err(|e| e.to_string())?
                    .with_unknown_host_key_confirmation(true);
                let command = OpenSshCommand::direct(&config).map_err(|e| e.to_string())?;
                let session = session::Session::spawn(
                    command.program(),
                    command.args(),
                    self.cols,
                    self.rows,
                    self.waker.clone(),
                )?;
                Ok(ActiveTerminal {
                    label,
                    target: raw.to_owned(),
                    profile: ShellProfile::Unix,
                    path_tag: Some("直连".to_owned()),
                    session,
                    _proxy: None,
                })
            })
        };
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let result = parse_target(&trimmed).and_then(|endpoint| {
            let label = endpoint.destination();
            let host = endpoint.host().as_str().to_owned();
            let port = endpoint.port();
            let user = endpoint.user().to_owned();
            let alias = if port == 22 {
                host.clone()
            } else {
                format!("[{host}]:{port}")
            };
            let session = session::Session::spawn_embedded_ssh(
                host,
                port,
                user,
                alias,
                self.data_dir.clone(),
                self.cols,
                self.rows,
                self.waker.clone(),
            )?;
            Ok(ActiveTerminal {
                label,
                target: raw.to_owned(),
                profile: ShellProfile::Unix,
                path_tag: Some("内置 SSH".to_owned()),
                session,
                _proxy: None,
            })
        });
        #[cfg(not(any(
            target_os = "macos",
            target_os = "linux",
            target_os = "windows",
            target_os = "android",
            target_os = "ios"
        )))]
        let result: Result<ActiveTerminal, String> =
            Err("当前平台不支持直连 SSH，请使用 pty:// 内置终端".to_owned());
        match result {
            Ok(s) => {
                self.record_recent(&trimmed);
                self.push_session(s);
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn connect(&mut self) {
        let t = self.target.clone();
        self.connect_target(&t);
    }

    /// 经 RustFlows 加密路径连接远端 `rustflows agent --ssh-forward` 并启动 OpenSSH（桌面）或内置 SSH（移动）。
    fn connect_over_rustflows(&mut self, user: &str, dest: &str) {
        use rf_link::{Fingerprint, RelayService};
        use rf_session::{LocalSshProxy, Prefs, normalize_addr, prefs_path};
        use std::sync::Arc;

        let result = (|| -> Result<ActiveTerminal, String> {
            let dir = self
                .data_dir
                .clone()
                .ok_or_else(|| "缺少本机数据目录，无法加载设备身份".to_owned())?;
            let (id, _) =
                rf_session::load_device_identity(&dir.join("identity")).map_err(|e| e.to_string())?;
            let prefs = Prefs::load(&prefs_path(&dir));

            let mut profile = ShellProfile::Unix;
            let link = if let Ok(fp) = Fingerprint::parse(dest) {
                let relay_addr = prefs.relay_addr();
                let relay_secret = prefs.relay_secret();
                let mut direct = None;
                if let Some(p) = &self.personal
                    && let Some(rec) = p.same_account(fp).or_else(|| p.shared_peer(fp))
                {
                    profile = ShellProfile::for_os(&rec.os).unwrap_or_default();
                    let port = rec
                        .services
                        .get("terminal")
                        .copied()
                        .unwrap_or(DEFAULT_AGENT_PORT);
                    for a in rf_personal::sort_peer_addrs(&rec.addrs) {
                        if let Some(target) = rf_session::format_host_port(&a, port)
                            && let Ok(l) = rf_link::connect_with_timeout(
                                &target,
                                std::time::Duration::from_millis(1200),
                                &id,
                                Some(fp),
                                None,
                            )
                        {
                            direct = Some(l);
                            break;
                        }
                    }
                }
                if let Some(l) = direct {
                    l
                } else if let Some(p) = &self.personal
                    && p.endpoint_for_peer(fp).is_some()
                {
                    let relay_cb = relay_addr.map(|r| {
                        let id_ref = &id;
                        let sec = relay_secret.clone();
                        move || {
                            rf_link::connect_via_relay(
                                &r,
                                fp,
                                RelayService::Terminal,
                                sec.as_deref(),
                                id_ref,
                                None,
                            )
                        }
                    });
                    p.connect_via_git("terminal", fp, &id, None, relay_cb)
                        .map_err(|e| e.to_string())?
                } else {
                    let relay = relay_addr.ok_or_else(|| {
                        "按指纹连接需要登录 Git 账号（P2P/Git 通道）或在设置中配置中继服务器"
                            .to_owned()
                    })?;
                    rf_link::connect_via_relay(
                        &relay,
                        fp,
                        RelayService::Terminal,
                        relay_secret.as_deref(),
                        &id,
                        None,
                    )
                    .map_err(|e| e.to_string())?
                }
            } else {
                let addr = normalize_addr(dest, DEFAULT_AGENT_PORT)
                    .ok_or_else(|| format!("无效的 RustFlows 目标：{dest}"))?;
                rf_link::connect(&addr, &id, None, None).map_err(|e| e.to_string())?
            };

            let fp = link.peer_fingerprint();
            let path_label = link.path_kind().label().to_owned();
            let alias: String = fp
                .as_bytes()
                .iter()
                .take(8)
                .map(|b| format!("{b:02x}"))
                .collect();
            let short_dest = if dest.len() > 20 {
                format!("{}…", &dest[..12])
            } else {
                dest.to_owned()
            };
            let proxy = LocalSshProxy::open(Arc::new(link))?;
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            let session = {
                use rf_ssh::{AuthMethod, OpenSshCommand, SshConfig};
                let endpoint = SshEndpoint::new(user, "127.0.0.1", proxy.local_addr().port())
                    .map_err(|e| e.to_string())?;
                let config = SshConfig::new(endpoint, AuthMethod::Auto)
                    .map_err(|e| e.to_string())?
                    .with_unknown_host_key_confirmation(true);
                let command = OpenSshCommand::direct(&config).map_err(|e| e.to_string())?;
                let mut args = vec!["-o".to_owned(), format!("HostKeyAlias=rf-{alias}")];
                args.extend_from_slice(command.args());
                session::Session::spawn(
                    command.program(),
                    &args,
                    self.cols,
                    self.rows,
                    self.waker.clone(),
                )?
            };
            #[cfg(any(target_os = "android", target_os = "ios"))]
            let session = session::Session::spawn_embedded_ssh(
                "127.0.0.1".to_owned(),
                proxy.local_addr().port(),
                user.to_owned(),
                format!("rf-{alias}"),
                Some(dir),
                self.cols,
                self.rows,
                self.waker.clone(),
            )?;
            #[cfg(not(any(
                target_os = "macos",
                target_os = "linux",
                target_os = "windows",
                target_os = "android",
                target_os = "ios"
            )))]
            let session: session::Session = {
                let _ = (alias, proxy);
                return Err("当前平台不支持经隧道 SSH，请使用 pty:// 内置终端".to_owned());
            };
            Ok(ActiveTerminal {
                label: format!("{user}@{short_dest}"),
                target: format!("{user}@rf://{dest}"),
                profile,
                path_tag: Some(path_label),
                session,
                _proxy: Some(proxy),
            })
        })();
        match result {
            Ok(s) => {
                self.record_recent(&format!("{user}@rf://{dest}"));
                self.push_session(s);
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// 经 RustFlows `RFSH` 内置协议直连远端受控 PTY（无需对方安装或配置 SSH 服务端）。
    fn connect_rf_pty(&mut self, dest: &str) {
        self.connect_rf_pty_inner(dest, false);
    }

    fn connect_rf_pty_inner(&mut self, dest: &str, auto_enable: bool) {
        use rf_link::{Fingerprint, RelayService};
        use rf_session::{
            GitConnector, KnownPeers, Prefs, RelayTarget, connect_smart, format_host_port, host_of,
            normalize_addr, prefs_path,
        };
        use std::sync::Arc;

        let result = (|| -> Result<ActiveTerminal, String> {
            let q = dest.trim();
            if q.is_empty() {
                return Err("请输入目标设备名、指纹或地址，例如 pty://MSI2024".to_owned());
            }
            let dir = self
                .data_dir
                .clone()
                .ok_or_else(|| "缺少本机数据目录，无法加载设备身份".to_owned())?;
            let id = Arc::new(
                rf_session::load_device_identity(&dir.join("identity"))
                    .map(|(id, _)| id)
                    .map_err(|e| e.to_string())?,
            );
            let prefs = Prefs::load(&prefs_path(&dir));
            let lower = q.to_ascii_lowercase();

            let matched_dev = self.personal.as_ref().and_then(|p| {
                let devs = p.visible_peers();
                devs.iter()
                    .find(|d| d.name.eq_ignore_ascii_case(q))
                    .or_else(|| {
                        if lower.len() >= 6 && lower.bytes().all(|b| b.is_ascii_hexdigit()) {
                            let mut hits = devs
                                .iter()
                                .filter(|d| d.fingerprint.to_ascii_lowercase().starts_with(&lower));
                            let first = hits.next();
                            if hits.next().is_none() { first } else { None }
                        } else {
                            None
                        }
                    })
                    .cloned()
            });

            let profile = matched_dev
                .as_ref()
                .and_then(|d| ShellProfile::for_os(&d.os))
                .unwrap_or_default();
            let (label, targets, expected, relay, use_git) = if let Some(dev) = matched_dev {
                let fp = Fingerprint::parse(&dev.fingerprint)
                    .map_err(|e| format!("设备 {} 指纹无效：{e}", dev.name))?;
                let port = dev
                    .services
                    .get("desktop")
                    .or_else(|| dev.services.get("terminal"))
                    .copied()
                    .unwrap_or(DEFAULT_DESKTOP_PORT);
                let targets = rf_personal::sort_peer_addrs(&dev.addrs)
                    .into_iter()
                    .filter_map(|a| format_host_port(&a, port))
                    .collect();
                let relay = dev
                    .relay
                    .as_deref()
                    .and_then(|r| normalize_addr(r, rf_link::DEFAULT_RELAY_PORT))
                    .or_else(|| prefs.relay_addr())
                    .map(|addr| RelayTarget {
                        addr,
                        service: RelayService::Desktop,
                        token: prefs.relay_secret(),
                    });
                (dev.name, targets, Some(fp), relay, true)
            } else if let Ok(fp) = Fingerprint::parse(q) {
                let relay = prefs.relay_addr().map(|addr| RelayTarget {
                    addr,
                    service: RelayService::Desktop,
                    token: prefs.relay_secret(),
                });
                let short = q.get(..12).unwrap_or(q);
                (format!("{short}…"), Vec::new(), Some(fp), relay, true)
            } else {
                let addr = normalize_addr(q, DEFAULT_DESKTOP_PORT)
                    .ok_or_else(|| format!("无效的内置终端目标：{q}"))?;
                let known = KnownPeers::load(dir.join("devices").join("known.txt"));
                let expected = known.get(host_of(&addr));
                (q.to_owned(), vec![addr], expected, None, false)
            };

            let git_connector: Option<GitConnector> = if use_git && expected.is_some() {
                self.personal.clone().map(|p| {
                    Box::new(
                        move |id: Arc<rf_link::Identity>,
                              fp: Fingerprint,
                              waker: Option<Waker>,
                              relay_opt: Option<RelayTarget>| {
                            let relay_cb = relay_opt.map(|r| {
                                let id2 = id.clone();
                                let w2 = waker.clone();
                                move || {
                                    rf_link::connect_via_relay(
                                        &r.addr,
                                        fp,
                                        r.service,
                                        r.token.as_deref(),
                                        &id2,
                                        w2,
                                    )
                                }
                            });
                            p.connect_via_git("desktop", fp, &id, waker, relay_cb)
                        },
                    ) as GitConnector
                })
            } else {
                None
            };

            let connecting = connect_smart(
                targets,
                relay,
                git_connector,
                id,
                expected,
                self.waker.clone(),
                String::new(),
            )
            .map_err(|e| format!("发起连接失败：{e}"))?;
            let session = session::Session::spawn_rf_shell(
                connecting,
                self.cols,
                self.rows,
                auto_enable,
                self.waker.clone(),
            )?;
            Ok(ActiveTerminal {
                label,
                target: format!("pty://{q}"),
                profile,
                path_tag: Some("内置 PTY".to_owned()),
                session,
                _proxy: None,
            })
        })();
        match result {
            Ok(s) => {
                self.record_recent(&format!("pty://{dest}"));
                self.push_session(s);
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn rf_terminal_devices(&self) -> Vec<rf_personal::DeviceRecord> {
        self.personal
            .as_ref()
            .map(|p| p.visible_peers())
            .unwrap_or_default()
            .into_iter()
            .filter(|d| d.services.contains_key("terminal") || d.services.contains_key("desktop"))
            .collect()
    }

    fn rf_terminal_paged(
        &self,
        mut filtered: Vec<rf_personal::DeviceRecord>,
    ) -> (Vec<rf_personal::DeviceRecord>, usize, usize, usize) {
        let q = self.rf_dev_search.trim().to_ascii_lowercase();
        if !q.is_empty() {
            filtered.retain(|d| {
                d.name.to_ascii_lowercase().contains(&q)
                    || d.os.to_ascii_lowercase().contains(&q)
                    || d.fingerprint.to_ascii_lowercase().contains(&q)
                    || d.addrs.iter().any(|a| a.to_ascii_lowercase().contains(&q))
            });
        }
        let total = filtered.len();
        let total_pages = total.div_ceil(DEV_PAGE_SIZE).max(1);
        let page = self.rf_dev_page.min(total_pages - 1);
        let start = page * DEV_PAGE_SIZE;
        let slice = filtered
            .into_iter()
            .skip(start)
            .take(DEV_PAGE_SIZE)
            .collect();
        (slice, page, total_pages, total)
    }

    fn session_tabs(&self) -> Option<Vec<TabItem>> {
        if self.sessions.is_empty() {
            return None;
        }
        let mut items: Vec<TabItem> = self
            .sessions
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let running = s.session.state == session::State::Running;
                TabItem {
                    label: s.label.clone(),
                    active: self.active_tab == Some(i),
                    action: SELECT_TAB[i],
                    badge: Some(Badge::new(
                        if running {
                            s.path_tag.as_deref().unwrap_or("在线")
                        } else {
                            "已结束"
                        },
                        if running { Tone::Positive } else { Tone::Neutral },
                    )),
                    close: Some(CLOSE_TAB[i]),
                }
            })
            .collect();
        if self.sessions.len() < MAX_TABS {
            items.push(TabItem {
                label: "+ 新建".to_owned(),
                active: self.active_tab.is_none(),
                action: NEW_TAB,
                badge: None,
                close: None,
            });
        }
        Some(items)
    }

    fn desktop_view(&self) -> View {
        let mut view = View::new();
        if let Some(tabs) = self.session_tabs() {
            view = view.tabs(tabs);
        }

        if let Some(active) = self.current_session() {
            let s = &active.session;
            let running = s.state == session::State::Running;
            let mut badges = vec![Badge::new(
                format!("{}×{}", s.term.size().cols, s.term.size().rows),
                Tone::Neutral,
            )];
            if s.scroll_offset > 0 {
                badges.push(Badge::new(
                    format!("回看 -{} 行", s.scroll_offset),
                    Tone::Warning,
                ));
            }
            if let session::State::Exited(why) = &s.state {
                let short = if why.chars().count() > 22 {
                    "已退出 · 见下方提示".to_owned()
                } else {
                    why.clone()
                };
                badges.push(Badge::new(short, Tone::Neutral));
            }
            let mut actions = Vec::new();
            if s.scroll_offset > 0 {
                actions.push(ToolbarAction::primary("回到底部", SCROLL_BOTTOM));
            }
            if running {
                if DESKTOP {
                    actions.push(ToolbarAction::new("复制屏幕", COPY_SCREEN));
                } else {
                    actions.push(ToolbarAction::primary("键盘", SHOW_SOFT_KEYBOARD));
                }
                actions.push(ToolbarAction::new("命令", TOGGLE_SNIPPETS).with_active(self.snippets_open));
                actions.push(ToolbarAction::new("工具", TOGGLE_TOOLS).with_active(self.tools_open));
                actions.push(ToolbarAction::danger("断开", DISCONNECT));
            } else {
                actions.push(ToolbarAction::new("复制屏幕", COPY_SCREEN));
                let needs_shell_perm = active.target.starts_with("pty://")
                    && matches!(&s.state, session::State::Exited(w) if w.contains("未授予内置命令行权限"));
                if needs_shell_perm {
                    actions.push(ToolbarAction::primary("远程开启并重连", ENABLE_AND_RECONNECT));
                } else if !active.target.is_empty() {
                    actions.push(ToolbarAction::primary("重连", RECONNECT));
                }
                actions.push(ToolbarAction::new("关闭标签", CLOSE));
            }
            view = view.toolbar(badges, actions);
            if self.tools_open || !running {
                let mut tools = vec![
                    ToolbarAction::new("上翻", SCROLL_UP),
                    ToolbarAction::new("下翻", SCROLL_DOWN),
                ];
                if !DESKTOP && running {
                    tools.push(ToolbarAction::new("复制屏幕", COPY_SCREEN));
                }
                if running {
                    tools.push(ToolbarAction::new("清屏", CLEAR_SCREEN));
                }
                view = view.toolbar(Vec::new(), tools);
            }
            if !DESKTOP && running {
                let count = if self.more_keys {
                    SOFT_KEYS.len()
                } else {
                    PRIMARY_KEYS
                };
                let mut keys: Vec<_> = SOFT_KEYS[..count]
                    .iter()
                    .map(|&(id, label, ..)| ToolbarAction::new(label, id))
                    .collect();
                keys.push(ToolbarAction::new(
                    if self.more_keys { "收起" } else { "更多" },
                    MORE_KEYS,
                ));
                view = view.toolbar(Vec::new(), keys);
            }
            if self.snippets_open && running {
                let mut actions = vec![ToolbarAction::primary(
                    format!("切换 · {}", active.profile.label()),
                    SWITCH_PROFILE,
                )];
                actions.extend(
                    PRESETS
                        .iter()
                        .zip(RUN_SNIPPET)
                        .filter(|(preset, _)| preset.command(active.profile).is_some())
                        .map(|(preset, id)| ToolbarAction::new(preset.label, id)),
                );
                view = view.toolbar(vec![Badge::new("点击执行", Tone::Accent)], actions);
            }
            return view.terminal(s.snapshot());
        }

        // 主机簿 / 新建连接视图。仅在有会话或主机时展示单行紧凑摘要，避免空页堆叠 4 个 0 指标卡。
        let rf_devs = self.rf_terminal_devices();
        let device_count = rf_devs.len();
        let has_any = !self.sessions.is_empty()
            || !self.saved_hosts.is_empty()
            || !self.ssh_config_hosts.is_empty()
            || !rf_devs.is_empty();
        if has_any {
            let mut badges = Vec::new();
            if !self.sessions.is_empty() {
                badges.push(Badge::new(
                    format!("会话 {}/{MAX_TABS}", self.sessions.len()),
                    Tone::Positive,
                ));
            }
            if !self.saved_hosts.is_empty() {
                badges.push(Badge::new(
                    format!("已保存 {}", self.saved_hosts.len()),
                    Tone::Neutral,
                ));
            }
            if DESKTOP && !self.ssh_config_hosts.is_empty() {
                badges.push(Badge::new(
                    format!("ssh/config {}", self.ssh_config_hosts.len()),
                    Tone::Neutral,
                ));
            }
            if !rf_devs.is_empty() {
                badges.push(Badge::new(
                    format!("隧道节点 {}", rf_devs.len()),
                    Tone::Accent,
                ));
            }
            let toolbar_actions = if DESKTOP {
                vec![ToolbarAction::new("刷新 SSH 配置", REFRESH_CONFIG)]
            } else {
                Vec::new()
            };
            view = view.toolbar(badges, toolbar_actions);
        }

        let placeholder = "pty://设备名 或 user@host";
        view = view.section("快速连接").field_button(
            TARGET,
            "",
            self.target.clone(),
            placeholder,
            "连接",
            CONNECT,
        );
        if !self.target.trim().is_empty() || !self.host_alias.is_empty() {
            view = view.field_button_secondary(
                HOST_ALIAS,
                "",
                self.host_alias.clone(),
                "可选别名（例如 生产网关）",
                "保存主机",
                SAVE_HOST,
            );
        }
        if let Some(e) = &self.error {
            view = view.notice(Tone::Negative, "无法连接", e.clone(), None, vec![]);
        }

        if !self.saved_hosts.is_empty() {
            let rows: Vec<ListRow> = self
                .saved_hosts
                .iter()
                .take(CONNECT_SAVED.len())
                .enumerate()
                .map(|(i, h)| ListRow {
                    badge: Some(Badge::new(h.group.clone(), Tone::Accent)),
                    title: h.name.clone(),
                    detail: h.target.clone(),
                    actions: vec![
                        ("连接".to_owned(), CONNECT_SAVED[i], true),
                        ("删除".to_owned(), DELETE_SAVED[i], false),
                    ],
                })
                .collect();
            view = view.section("已保存主机簿").list_rows(rows);
        }

        if DESKTOP && !self.ssh_config_hosts.is_empty() {
            let rows: Vec<ListRow> = self
                .ssh_config_hosts
                .iter()
                .take(CONNECT_SSH_CFG.len())
                .enumerate()
                .map(|(i, h)| ListRow {
                    badge: Some(Badge::new("SSH Config", Tone::Positive)),
                    title: h.alias.clone(),
                    detail: h.detail.clone(),
                    actions: vec![("连接".to_owned(), CONNECT_SSH_CFG[i], true)],
                })
                .collect();
            view = view.section("本机 ~/.ssh/config 主机").list_rows(rows);
        }

        if !rf_devs.is_empty() {
            let (page_devs, page, total_pages, filtered_total) = self.rf_terminal_paged(rf_devs);
            view = view.section(format!("远程终端设备 · {device_count}"));
            if device_count >= 5 || !self.rf_dev_search.is_empty() {
                view = view.field(
                    TERM_DEV_SEARCH,
                    "",
                    self.rf_dev_search.clone(),
                    "搜索设备名、系统、IP 或指纹",
                    None,
                );
            }
            if !page_devs.is_empty() {
                let rows: Vec<ListRow> = page_devs
                    .iter()
                    .enumerate()
                    .map(|(i, d)| {
                        let mut actions = Vec::new();
                        if d.services.contains_key("desktop") {
                            actions.push(("内置终端".to_owned(), CONNECT_RF_PTY[i], true));
                        }
                        if d.services.contains_key("terminal") {
                            actions.push((
                                "加密 SSH".to_owned(),
                                CONNECT_RF_DEV[i],
                                actions.is_empty(),
                            ));
                        }
                        ListRow {
                            badge: Some(Badge::new("RustFlows 隧道", Tone::Positive)),
                            title: d.name.clone(),
                            detail: format!(
                                "{} · pty://{} · {}…",
                                d.os,
                                d.name,
                                d.fingerprint.chars().take(12).collect::<String>()
                            ),
                            actions,
                        }
                    })
                    .collect();
                view = view.list_rows(rows);
            } else {
                view = view.text("没有匹配的终端设备。");
            }
            if total_pages > 1 {
                let mut pager = Vec::new();
                if page > 0 {
                    pager.push(ToolbarAction::new("← 上一页", TERM_DEV_PREV));
                }
                if page + 1 < total_pages {
                    pager.push(ToolbarAction::primary("下一页 →", TERM_DEV_NEXT));
                }
                view = view.toolbar(
                    vec![Badge::new(
                        format!("第 {} / {} 页 · 共 {} 台", page + 1, total_pages, filtered_total),
                        Tone::Neutral,
                    )],
                    pager,
                );
            }
        }

        if !self.recent.is_empty() {
            let rows: Vec<ListRow> = self
                .recent
                .iter()
                .take(CONNECT_RECENT.len())
                .enumerate()
                .filter(|(i, t)| {
                    !self.saved_hosts.iter().any(|h| &h.target == *t)
                        && !self
                            .ssh_config_hosts
                            .iter()
                            .take(CONNECT_SSH_CFG.len())
                            .any(|h| &h.alias == *t)
                        && !self.recent[..*i].contains(t)
                })
                .map(|(i, t)| ListRow {
                    badge: None,
                    title: t.clone(),
                    detail: String::new(),
                    actions: vec![("重连".to_owned(), CONNECT_RECENT[i], false)],
                })
                .collect();
            if !rows.is_empty() {
                view = view.section("最近连接").list_rows(rows);
            }
        }

        if self.saved_hosts.is_empty()
            && self.ssh_config_hosts.is_empty()
            && device_count == 0
            && self.recent.is_empty()
        {
            let hint = if DESKTOP {
                "用 pty://设备名 打开内置终端，或连接 user@host:端口、SSH 别名和 user@rf://指纹。填写地址后可保存主机。"
            } else {
                "用 pty://设备名 打开内置终端，也可连接 user@host:端口 或 user@rf://指纹。填写地址后可保存主机。"
            };
            view = view.empty("连接第一台设备", hint, None);
        }

        view
    }
}

impl Plugin for TerminalPlugin {
    fn manifest(&self) -> &Manifest {
        &MANIFEST
    }

    fn pages(&self) -> Vec<PageSpec> {
        vec![PageSpec {
            id: PAGE,
            title: "终端".to_owned(),
            order: 30,
            icon: rf_plugin::PageIcon::Terminal,
        }]
    }

    fn view(&mut self, _page: PageId) -> View {
        self.desktop_view()
    }

    fn act(&mut self, _page: PageId, action: ActionId) {
        match action {
            CONNECT => self.connect(),
            SAVE_HOST => self.save_current_host(),
            NEW_TAB => self.active_tab = None,
            REFRESH_CONFIG => {
                self.ssh_config_hosts = hosts::load_user_ssh_config();
                self.bus.toast(format!(
                    "已扫描 ~/.ssh/config（{} 项）",
                    self.ssh_config_hosts.len()
                ));
            }
            DISCONNECT => {
                if let Some(a) = self.current_session_mut() {
                    a.session.kill();
                }
            }
            CLOSE => {
                if let Some(i) = self.active_tab {
                    self.close_tab(i);
                }
            }
            RECONNECT => {
                if let Some(i) = self.active_tab
                    && let Some(target) = self.sessions.get(i).map(|s| s.target.clone())
                {
                    self.close_tab(i);
                    self.connect_target(&target);
                }
            }
            ENABLE_AND_RECONNECT => {
                if let Some(i) = self.active_tab
                    && let Some(target) = self.sessions.get(i).map(|s| s.target.clone())
                    && let Some(dest) = target.strip_prefix("pty://")
                {
                    self.close_tab(i);
                    self.connect_rf_pty_inner(dest, true);
                }
            }
            SCROLL_UP => {
                if let Some(a) = self.current_session_mut() {
                    let step = i32::from(a.session.term.size().rows / 2).max(5);
                    a.session.scroll_by(step);
                }
            }
            SCROLL_DOWN => {
                if let Some(a) = self.current_session_mut() {
                    let step = i32::from(a.session.term.size().rows / 2).max(5);
                    a.session.scroll_by(-step);
                }
            }
            SCROLL_BOTTOM => {
                if let Some(a) = self.current_session_mut() {
                    a.session.scroll_to_bottom();
                }
            }
            COPY_SCREEN => {
                if let Some(a) = self.current_session() {
                    let text = screen::visible_text(&a.session.snapshot());
                    self.bus.copy_text(&text, "当前终端内容");
                }
            }
            CLEAR_SCREEN => {
                if let Some(a) = self.current_session_mut() {
                    // 发送 Ctrl+L 让远端 shell 优雅清屏并重绘提示符。
                    a.session.write(b"\x0c");
                }
            }
            TOGGLE_TOOLS => {
                self.tools_open = !self.tools_open;
                self.snippets_open = false;
                self.more_keys = false;
            }
            TOGGLE_SNIPPETS => {
                self.snippets_open = !self.snippets_open;
                self.tools_open = false;
                self.more_keys = false;
            }
            TERM_DEV_PREV => {
                self.rf_dev_page = self.rf_dev_page.saturating_sub(1);
            }
            TERM_DEV_NEXT => {
                let (_, cur, total_pages, _) = self.rf_terminal_paged(self.rf_terminal_devices());
                if cur + 1 < total_pages {
                    self.rf_dev_page = cur + 1;
                }
            }
            MORE_KEYS => {
                self.more_keys = !self.more_keys;
                self.tools_open = false;
                self.snippets_open = false;
            }
            SWITCH_PROFILE => {
                if let Some(a) = self.current_session_mut() {
                    a.profile = a.profile.next();
                }
            }
            other => {
                if let Some(input) = soft_key(other) {
                    self.key_input(PAGE, input);
                } else if let Some(i) = SELECT_TAB.iter().position(|a| *a == other) {
                    if i < self.sessions.len() {
                        self.active_tab = Some(i);
                    }
                } else if let Some(i) = CLOSE_TAB.iter().position(|a| *a == other) {
                    self.close_tab(i);
                } else if let Some(i) = CONNECT_SAVED.iter().position(|a| *a == other) {
                    if let Some(target) = self.saved_hosts.get(i).map(|h| h.target.clone()) {
                        self.connect_target(&target);
                    }
                } else if let Some(i) = DELETE_SAVED.iter().position(|a| *a == other) {
                    if i < self.saved_hosts.len() {
                        let removed = self.saved_hosts.remove(i);
                        if let Some(dir) = &self.data_dir {
                            hosts::save_saved_hosts(dir, &self.saved_hosts);
                        }
                        self.bus.toast(format!("已删除主机「{}」", removed.name));
                    }
                } else if let Some(i) = CONNECT_SSH_CFG.iter().position(|a| *a == other) {
                    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
                    if let Some(alias) = self.ssh_config_hosts.get(i).map(|h| h.alias.clone()) {
                        self.connect_ssh_alias(&alias);
                    }
                    #[cfg(not(any(
                        target_os = "macos",
                        target_os = "linux",
                        target_os = "windows"
                    )))]
                    let _ = i;
                } else if let Some(i) = CONNECT_RF_PTY.iter().position(|a| *a == other) {
                    if let Some(dev) = self
                        .rf_terminal_paged(self.rf_terminal_devices())
                        .0
                        .into_iter()
                        .nth(i)
                    {
                        self.connect_rf_pty(&dev.fingerprint);
                    }
                } else if let Some(i) = CONNECT_RF_DEV.iter().position(|a| *a == other) {
                    if let Some(dev) = self
                        .rf_terminal_paged(self.rf_terminal_devices())
                        .0
                        .into_iter()
                        .nth(i)
                    {
                        let user = std::env::var("USER")
                            .or_else(|_| std::env::var("USERNAME"))
                            .unwrap_or_else(|_| "root".to_owned());
                        let target = format!("{user}@rf://{}", dev.fingerprint);
                        self.connect_target(&target);
                    }
                } else if let Some(i) = CONNECT_RECENT.iter().position(|a| *a == other) {
                    if let Some(target) = self.recent.get(i).cloned() {
                        self.connect_target(&target);
                    }
                } else if let Some(i) = RUN_SNIPPET.iter().position(|a| *a == other)
                    && let Some(a) = self.current_session_mut()
                    && let Some(cmd) = PRESETS.get(i).and_then(|p| p.command(a.profile))
                {
                    a.session.write(format!("{cmd}\r").as_bytes());
                }
            }
        }
    }

    fn field_changed(&mut self, _page: PageId, field: rf_plugin::FieldId, value: String) {
        if field == TARGET {
            self.target = value.chars().take(MAX_TARGET_LEN).collect();
            self.error = None;
        } else if field == HOST_ALIAS {
            self.host_alias = value.chars().take(64).collect();
        } else if field == TERM_DEV_SEARCH {
            self.rf_dev_search = value.chars().take(MAX_TARGET_LEN).collect();
            self.rf_dev_page = 0;
        }
    }

    fn key_input(&mut self, _page: PageId, input: KeyInput) {
        if let Some(a) = self.current_session_mut() {
            // Shift+PageUp / Shift+PageDown 快捷回看终端历史。
            if let KeyInput::Key { key, mods } = &input
                && mods.shift
            {
                let step = i32::from(a.session.term.size().rows / 2).max(5);
                match key {
                    rf_plugin::Key::PageUp => {
                        a.session.scroll_by(step);
                        return;
                    }
                    rf_plugin::Key::PageDown => {
                        a.session.scroll_by(-step);
                        return;
                    }
                    _ => {}
                }
            }
            let bytes = keys::encode(&input, a.session.term.modes().application_cursor_keys);
            a.session.write(&bytes);
        }
    }

    fn terminal_scroll(&mut self, _page: PageId, delta_lines: i32) {
        if let Some(a) = self.current_session_mut() {
            a.session.scroll_by(delta_lines);
        }
    }

    fn terminal_resize(&mut self, _page: PageId, cols: u16, rows: u16) {
        self.cols = cols;
        self.rows = rows;
        for a in &mut self.sessions {
            a.session.resize(cols, rows);
        }
    }

    fn tick(&mut self, _now_ms: u64) {
        if !self.restore_checked && self.waker.is_some() {
            self.restore_checked = true;
            if let Some(dir) = self.data_dir.clone()
                && let Some(lines) = rf_session::restore::take_lines(&dir, "terminal")
            {
                for line in lines {
                    if let Some(target) = line.strip_prefix("target=") {
                        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
                        if self.ssh_config_hosts.iter().any(|h| h.alias == target) {
                            self.connect_ssh_alias(target);
                            continue;
                        }
                        self.connect_target(target);
                    }
                }
            }
        }
        if let Some(target) = self.bus.take_terminal_launch() {
            self.attention = true;
            self.target = target.clone();
            self.connect_target(&target);
        }
        let mut auto_reconnect: Vec<(usize, String)> = Vec::new();
        for (idx, a) in self.sessions.iter_mut().enumerate() {
            a.session.pump();
            if a.session.pending_reconnect {
                a.session.pending_reconnect = false;
                auto_reconnect.push((idx, a.target.clone()));
            }
        }
        for (idx, target) in auto_reconnect.into_iter().rev() {
            self.close_tab(idx);
            if let Some(dest) = target.strip_prefix("pty://") {
                self.connect_rf_pty_inner(dest, false);
            }
        }
        let running = self
            .sessions
            .iter()
            .any(|s| s.session.state == session::State::Running);
        self.bus.set_remote_busy(rf_plugin::BUSY_TERMINAL, running);
    }

    fn wants_attention(&mut self) -> bool {
        std::mem::take(&mut self.attention)
    }

    fn set_waker(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    fn stop(&mut self) {
        self.bus.set_remote_busy(rf_plugin::BUSY_TERMINAL, false);
        if self.bus.is_update_restarting()
            && let Some(dir) = &self.data_dir
        {
            let lines: Vec<String> = self
                .sessions
                .iter()
                .filter(|s| s.session.state == session::State::Running && !s.target.is_empty())
                .map(|s| format!("target={}", s.target))
                .collect();
            rf_session::restore::save_lines(dir, "terminal", &lines);
        }
        self.sessions.clear();
        self.active_tab = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mobile_keys_follow_application_cursor_mode() {
        for (idx, &(action, _, _, _)) in SOFT_KEYS.iter().enumerate() {
            assert!(!SOFT_KEYS[..idx].iter().any(|(id, ..)| *id == action));
            let key = soft_key(action).unwrap();
            assert!(!keys::encode(&key, false).is_empty());
            if let Some(letter) = match action.0 {
                "terminal-key-up" => Some('A'),
                "terminal-key-down" => Some('B'),
                "terminal-key-right" => Some('C'),
                "terminal-key-left" => Some('D'),
                _ => None,
            } {
                assert_eq!(
                    keys::encode(&key, false),
                    format!("\x1b[{letter}").as_bytes()
                );
                assert_eq!(
                    keys::encode(&key, true),
                    format!("\x1bO{letter}").as_bytes()
                );
            }
        }
        assert!(PRESETS.len() <= RUN_SNIPPET.len());
    }

    #[test]
    fn hiding_duplicate_recents_preserves_the_remaining_target_index() {
        let plugin = TerminalPlugin {
            saved_hosts: vec![hosts::SavedHost {
                name: "dev".into(),
                target: "user@dev".into(),
                group: "SSH".into(),
            }],
            recent: vec!["user@dev".into(), "user@mac".into(), "user@mac".into()],
            ..Default::default()
        };
        let view = plugin.desktop_view();
        let rows: Vec<_> = view
            .blocks
            .iter()
            .filter_map(|block| match block {
                rf_plugin::Block::ListRows(rows) => Some(rows),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].title, "user@mac");
        assert_eq!(rows[1].actions[0].1, CONNECT_RECENT[1]);
    }

    #[test]
    fn targets() {
        let e = parse_target("alice@example.com").unwrap();
        assert_eq!((e.user(), e.port()), ("alice", 22));
        let e = parse_target("alice@example.com:2222").unwrap();
        assert_eq!(e.port(), 2222);
        let e = parse_target("bob@[::1]:2200").unwrap();
        assert_eq!((e.user(), e.port()), ("bob", 2200));
        assert!(parse_target("").is_err());
        assert!(parse_target("a@host:99999").is_err());
        assert!(parse_target("a@-oProxyCommand=evil").is_err());
        assert_eq!(
            parse_rf_target("alice@rf://10.0.0.5:47803"),
            Some(("alice".to_owned(), "10.0.0.5:47803".to_owned()))
        );
        assert_eq!(parse_rf_target("alice@example.com"), None);
    }

    #[test]
    fn manifest_matches_platform() {
        let p = plugin();
        assert_eq!(p.manifest().maturity, Maturity::Ready);
        assert_eq!(p.pages().len(), 1);
    }

    /// 真实 SSH 登录（默认不运行，需要一个可用的 sshd）：
    /// `RF_SSH_TEST_PORT`、`RF_SSH_TEST_KEY`（私钥路径）、`RF_SSH_TEST_KNOWN_HOSTS`（含该主机密钥）。
    /// 以公钥登录，执行命令并退出，检查输出与退出状态。
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    #[ignore = "需要可用的 sshd，见注释中的环境变量"]
    fn real_ssh_login() {
        use rf_ssh::{AuthMethod, OpenSshCommand, SshConfig};
        let env = |k: &str| std::env::var(k).expect("缺少本测试所需的环境变量（见测试注释）");
        let port: u16 = env("RF_SSH_TEST_PORT").parse().unwrap();
        let user = env("USER");
        let endpoint = SshEndpoint::new(&user, "127.0.0.1", port).unwrap();
        let config = SshConfig::new(
            endpoint,
            AuthMethod::PublicKey {
                identity_file: Some(env("RF_SSH_TEST_KEY").into()),
            },
        )
        .unwrap()
        .with_known_hosts_file(env("RF_SSH_TEST_KNOWN_HOSTS").into())
        .unwrap();
        let cmd = OpenSshCommand::direct(&config).unwrap();
        let mut s = session::Session::spawn(cmd.program(), cmd.args(), 80, 24, None).unwrap();
        let screen = |s: &session::Session| {
            (0..24)
                .filter_map(|r| s.term.row_text(r))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let wait_for = |s: &mut session::Session, needle: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !screen(s).contains(needle) && std::time::Instant::now() < deadline {
                s.pump();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            screen(s).contains(needle)
        };
        assert!(
            wait_for(&mut s, "Last login"),
            "未登录成功：\n{}",
            screen(&s)
        );
        let settle = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        while std::time::Instant::now() < settle {
            s.pump();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        s.write(b"echo RF_$((40+2))_OK; exit\r");
        assert!(
            wait_for(&mut s, "RF_42_OK"),
            "未看到命令输出：\n{}",
            screen(&s)
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while s.state == session::State::Running && std::time::Instant::now() < deadline {
            s.pump();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(s.state, session::State::Exited("已正常结束".to_owned()));
    }

    /// 桌面平台：在伪终端中运行一个真实进程，确认输出进入终端模型并在结束后报告状态。
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn pty_session_runs_a_real_process() {
        let mut s = session::Session::spawn(
            "/bin/sh",
            &["-c".to_owned(), "printf 'hello\\033[31m red'".to_owned()],
            40,
            5,
            None,
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while s.state == session::State::Running && std::time::Instant::now() < deadline {
            s.pump();
            std::thread::yield_now();
        }
        assert!(
            matches!(s.state, session::State::Exited(_)),
            "{:?}",
            s.state
        );
        let view = screen::snapshot(&s.term);
        let text: String = view.lines[0].iter().map(|r| r.text.as_str()).collect();
        assert_eq!(text, "hello red");
        assert_eq!(view.lines[0][1].fg, Some(screen::palette(1)));
    }
}
