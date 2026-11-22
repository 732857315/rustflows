//! SSH 终端插件（README §7）。
//!
//! 桌面平台：在伪终端中运行系统 OpenSSH 连接标准 sshd，终端画面由 `rf-terminal`
//! 解析，统一 UI 绘制。沿用用户的 `~/.ssh/config`、密钥、ssh-agent 和 known_hosts；
//! 未知主机由 OpenSSH 在终端中显示指纹，用户核对后输入 yes 才会继续（不使用
//! `accept-new` 或 `no`），主机密钥变化时拒绝连接。密码只由 OpenSSH 从终端读取。
//!
//! 移动平台不允许 App 启动外部进程，需要内置 SSH 实现，尚未完成。

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod keys;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod screen;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod session;

use rf_plugin::{
    ActionId, Capability, CapabilitySet, FieldId, KeyInput, Manifest, Maturity, PageId, PageSpec,
    Plugin, View, Waker,
};
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use rf_plugin::{Badge, Tone};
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
        "通过系统 OpenSSH 连接标准 sshd，主机密钥按 known_hosts 校验，未知主机需在终端中核对指纹。"
    } else {
        "移动平台需要内置 SSH 实现，尚未实现。"
    },
    maturity: if DESKTOP {
        Maturity::Ready
    } else {
        Maturity::NotImplemented
    },
    capabilities: CapabilitySet::EMPTY
        .with(Capability::Terminal)
        .with(Capability::SshForward),
    platforms: rf_plugin::ALL_PLATFORMS,
};

/// 终端页面。
pub const PAGE: PageId = PageId("terminal");
/// 目标输入框。
pub const TARGET: FieldId = FieldId("target");
/// 连接。
pub const CONNECT: ActionId = ActionId("connect");
/// 断开。
pub const DISCONNECT: ActionId = ActionId("disconnect");
/// 返回输入页。
pub const CLOSE: ActionId = ActionId("close");

const MAX_TARGET_LEN: usize = 256;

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

#[derive(Default)]
struct TerminalPlugin {
    target: String,
    error: Option<String>,
    cols: u16,
    rows: u16,
    waker: Option<Waker>,
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    session: Option<(String, session::Session)>,
}

/// 创建插件实例。
pub fn plugin() -> Box<dyn Plugin> {
    Box::new(TerminalPlugin {
        cols: 80,
        rows: 24,
        ..TerminalPlugin::default()
    })
}

impl TerminalPlugin {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    fn connect(&mut self) {
        use rf_ssh::{AuthMethod, OpenSshCommand, SshConfig};
        let result = parse_target(&self.target).and_then(|endpoint| {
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
            Ok((label, session))
        });
        match result {
            Ok(s) => {
                self.session = Some(s);
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    fn desktop_view(&self) -> View {
        let Some((label, s)) = &self.session else {
            let mut view = View::new()
                .field_button(
                    TARGET,
                    "",
                    self.target.clone(),
                    "user@host 或 user@host:端口",
                    "连接",
                    CONNECT,
                )
                .text("使用这台电脑的 OpenSSH：沿用 ~/.ssh 中的配置、密钥和 ssh-agent；第一次连接的主机会在终端里显示指纹，确认后输入 yes。");
            if let Some(e) = &self.error {
                view = view.notice(Tone::Negative, "无法连接", e.clone(), None, vec![]);
            }
            return view;
        };
        let (title, tone, button) = match &s.state {
            session::State::Running => {
                (format!("ssh {label}"), Tone::Positive, ("断开", DISCONNECT))
            }
            session::State::Exited(why) => (
                format!("ssh {label} · {why}"),
                Tone::Neutral,
                ("返回", CLOSE),
            ),
        };
        View::new()
            .summary(
                Badge::new(
                    if tone == Tone::Positive {
                        "已连接"
                    } else {
                        "已结束"
                    },
                    tone,
                ),
                title,
            )
            .button(button.0, button.1, false)
            .terminal(screen::snapshot(&s.term))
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
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        {
            self.desktop_view()
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            View::new().text("移动平台不允许 App 启动外部进程，SSH 需要内置实现，尚未完成。")
        }
    }

    fn act(&mut self, _page: PageId, action: ActionId) {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        match action {
            CONNECT if self.session.is_none() => self.connect(),
            DISCONNECT => {
                if let Some((_, s)) = &mut self.session {
                    s.kill();
                }
            }
            CLOSE => self.session = None,
            _ => {}
        }
        let _ = action;
    }

    fn field_changed(&mut self, _page: PageId, field: rf_plugin::FieldId, value: String) {
        if field == TARGET {
            self.target = value.chars().take(MAX_TARGET_LEN).collect();
            self.error = None;
        }
    }

    fn key_input(&mut self, _page: PageId, input: KeyInput) {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        if let Some((_, s)) = &mut self.session {
            let bytes = keys::encode(&input, s.term.modes().application_cursor_keys);
            s.write(&bytes);
        }
        let _ = input;
    }

    fn terminal_resize(&mut self, _page: PageId, cols: u16, rows: u16) {
        self.cols = cols;
        self.rows = rows;
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        if let Some((_, s)) = &mut self.session {
            s.resize(cols, rows);
        }
    }

    fn tick(&mut self, _now_ms: u64) {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        if let Some((_, s)) = &mut self.session {
            s.pump();
        }
    }

    fn set_waker(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    fn stop(&mut self) {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        {
            self.session = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }

    #[test]
    fn manifest_matches_platform() {
        let p = plugin();
        assert_eq!(p.manifest().maturity == Maturity::Ready, DESKTOP);
        assert_eq!(p.pages().len(), 1);
    }

    /// 真实 SSH 登录（默认不运行，需要一个可用的 sshd）：
    /// `RF_SSH_TEST_PORT`、`RF_SSH_TEST_KEY`（私钥路径）、`RF_SSH_TEST_KNOWN_HOSTS`（含该主机密钥）。
    /// 以公钥登录，执行命令并退出，检查输出与退出状态。
    #[cfg(unix)]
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
        // 登录成功后（sshd 打印 Last login）给 shell 一点初始化时间，再经与界面相同的写入路径发送命令。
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
    #[cfg(unix)]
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
