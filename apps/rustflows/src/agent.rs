//! 独立被控端进程（`rustflows agent`，README §1.2、§7.2、§7.3）。
//!
//! 不依赖任何图形界面，可在无图形 Linux 服务器（`linux-headless` musl 静态二进制）和桌面系统运行：
//! - 同时监听局域网直连端口与可选的零信任密文中继；
//! - 默认仅自动同意同一 Git 账号的设备或本地白名单（`--allow-fingerprint` / `allowed.txt`）；
//!   `--unattended` 只允许自动接入，不授予同账号身份；
//! - 可选通过 `--ssh-forward 127.0.0.1:22` 暴露受限本机回环 SSH 转发（拒绝任何非回环目标）；
//! - 仅输出会话审计元数据（指纹前缀、路径、授权能力、结束原因），不记录按键、剪贴板或终端正文。

use std::sync::Arc;
use std::time::{Duration, Instant};

use rf_link::{Fingerprint, RelayService};
use rf_platform::PlatformBackend;
use rf_proto::{Capability, CapabilitySet};
use rf_session::{
    Agent, AgentOptions as SessionAgentOptions, AllowedControllers, LoopbackAddr, Prefs,
    RemoteSettingsHost, downloads_dir, normalize_addr, prefs_path,
};

struct HeadlessSettingsHost(rf_personal::Personal);

impl RemoteSettingsHost for HeadlessSettingsHost {
    fn device_name(&self) -> String {
        self.0.me().name
    }

    fn auto_accept(&self) -> Option<bool> {
        Some(self.0.view().auto_accept)
    }

    fn set_auto_accept(&self, on: bool) -> Result<(), String> {
        self.0.set_auto_accept(on);
        Ok(())
    }

    fn on_relay_updated(&self, relay: &str) {
        let trimmed = relay.trim();
        self.0.set_relay((!trimmed.is_empty()).then_some(trimmed));
    }
}

use crate::{RunError, data_dir};

/// 独立被控端默认监听端口（与桌面插件端口错开，避免同机冲突）。
pub const DEFAULT_AGENT_PORT: u16 = 47803;

/// 独立被控端命令行选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCliOptions {
    /// 默认主监听端口（未指定 `--listen` / `--listen-range` 时生效）。
    pub port: u16,
    /// 可重复指定的多端口/多地址监听列表（如 `0.0.0.0:47803`、`127.0.0.1:47900`）。
    pub listen_addrs: Vec<std::net::SocketAddr>,
    /// 可选端口区间自动分配（`start..=end`，解决同机多实例端口冲突）。
    pub listen_range: Option<(u16, u16)>,
    /// 并发辅助会话上限（支持人机/AI/SI/隧道并发访问同一设备，共享单一输入租约）。
    pub max_sessions: usize,
    /// 是否允许加密隧道转发至非回环地址（默认 `false`，仅本机回环）。
    pub allow_lan_tunnel: bool,
    /// 可选的中继服务器地址（未指定时沿用本机偏好）。
    pub relay: Option<String>,
    /// 可选的中继访问口令（也支持 `RUSTFLOWS_RELAY_TOKEN` 环境变量）。
    pub relay_token: Option<String>,
    /// 显式开启的本机回环 SSH 转发目标（例如 `127.0.0.1:22`）。
    pub ssh_forward: Option<LoopbackAddr>,
    /// 管理员显式批准的控制端公钥指纹列表。
    pub allowed_fingerprints: Vec<Fingerprint>,
    /// 管理员显式开启的无人值守模式（允许未经交互确认的新设备按允许能力接入）。
    pub unattended: bool,
    /// 允许独立被控端共享桌面画面（供 Windows SYSTEM 服务会话工作进程使用，支持锁屏/UAC）。
    pub enable_view: bool,
    /// 可选数据目录覆盖（优先级高于 `RUSTFLOWS_DATA_DIR` / 默认目录，供 SYSTEM 服务共享用户身份）。
    pub data_dir: Option<std::path::PathBuf>,
}

impl Default for AgentCliOptions {
    fn default() -> Self {
        Self {
            port: DEFAULT_AGENT_PORT,
            listen_addrs: Vec::new(),
            listen_range: None,
            max_sessions: 16,
            allow_lan_tunnel: false,
            relay: None,
            relay_token: std::env::var("RUSTFLOWS_RELAY_TOKEN")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            ssh_forward: None,
            allowed_fingerprints: Vec::new(),
            unattended: false,
            enable_view: false,
            data_dir: None,
        }
    }
}

impl AgentCliOptions {
    /// 解析 `rustflows agent [...]` 参数。
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut opts = Self::default();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--port" | "-p" => {
                    let raw = it.next().ok_or_else(|| "--port 需要端口号".to_owned())?;
                    opts.port = raw
                        .parse::<u16>()
                        .map_err(|_| format!("无效的端口号：{raw}"))?;
                }
                "--listen" | "-l" => {
                    let raw = it
                        .next()
                        .ok_or_else(|| "--listen 需要地址列表，例如 0.0.0.0:47803,127.0.0.1:47900".to_owned())?;
                    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        let cleaned = part.strip_prefix("tcp://").unwrap_or(part);
                        let addr = if let Ok(port) = cleaned.parse::<u16>() {
                            std::net::SocketAddr::from(([0, 0, 0, 0], port))
                        } else {
                            cleaned
                                .parse::<std::net::SocketAddr>()
                                .map_err(|_| format!("无效的监听地址：{part}"))?
                        };
                        opts.listen_addrs.push(addr);
                    }
                }
                "--listen-range" => {
                    let raw = it
                        .next()
                        .ok_or_else(|| "--listen-range 需要端口区间，例如 47810-47899".to_owned())?;
                    let (lo_s, hi_s) = raw
                        .split_once('-')
                        .ok_or_else(|| format!("无效的端口区间：{raw}（示例：47810-47899）"))?;
                    let lo = lo_s
                        .trim()
                        .parse::<u16>()
                        .map_err(|_| format!("无效起始端口：{lo_s}"))?;
                    let hi = hi_s
                        .trim()
                        .parse::<u16>()
                        .map_err(|_| format!("无效结束端口：{hi_s}"))?;
                    opts.listen_range = Some((lo.min(hi), lo.max(hi)));
                }
                "--max-sessions" => {
                    let raw = it
                        .next()
                        .ok_or_else(|| "--max-sessions 需要并发上限数字".to_owned())?;
                    opts.max_sessions = raw
                        .parse::<usize>()
                        .map_err(|_| format!("无效的并发上限：{raw}"))?;
                }
                "--allow-lan-tunnel" => opts.allow_lan_tunnel = true,
                "--relay" => {
                    let raw = it
                        .next()
                        .ok_or_else(|| "--relay 需要中继地址，例如 relay.example.com:47800".to_owned())?;
                    let addr = normalize_addr(raw, rf_link::DEFAULT_RELAY_PORT)
                        .ok_or_else(|| format!("无效的中继地址：{raw}"))?;
                    opts.relay = Some(addr);
                }
                "--relay-token" => {
                    let tok = it
                        .next()
                        .ok_or_else(|| "--relay-token 需要访问口令".to_owned())?;
                    let t = tok.trim();
                    opts.relay_token = (!t.is_empty()).then(|| t.to_owned());
                }
                "--ssh-forward" => {
                    let raw = it
                        .next()
                        .ok_or_else(|| "--ssh-forward 需要本机回环地址，例如 127.0.0.1:22".to_owned())?;
                    opts.ssh_forward = Some(LoopbackAddr::parse(raw)?);
                }
                "--allow-fingerprint" => {
                    let raw = it
                        .next()
                        .ok_or_else(|| "--allow-fingerprint 需要 64 位十六进制指纹".to_owned())?;
                    let fp = Fingerprint::parse(raw).map_err(|e| e.to_string())?;
                    opts.allowed_fingerprints.push(fp);
                }
                "--unattended" => opts.unattended = true,
                "--enable-view" => opts.enable_view = true,
                "--data-dir" => {
                    let raw = it
                        .next()
                        .ok_or_else(|| "--data-dir 需要目录路径".to_owned())?;
                    opts.data_dir = Some(std::path::PathBuf::from(raw));
                }
                other => return Err(format!("无法识别的 agent 参数：{other}")),
            }
        }
        Ok(opts)
    }
}

fn short_fp(fp: Fingerprint) -> String {
    fp.to_string().chars().take(19).collect()
}

/// 接入许可与设备归属是两个独立判断。白名单和无人值守不能代替账号目录。
fn agent_approval(
    personal: &rf_personal::Personal,
    fp: Fingerprint,
    listed: bool,
    unattended: bool,
) -> (bool, bool, Option<String>) {
    let same_account = personal.same_account(fp).is_some();
    let label = personal.auto_accept(fp).map(|device| device.name);
    (label.is_some() || listed || unattended, same_account, label)
}

/// 启动独立被控端并常驻运行。
pub fn run_agent(opts: AgentCliOptions) -> Result<(), RunError> {
    let dir = opts.data_dir.unwrap_or_else(data_dir);
    crate::updater::cleanup_previous_update();
    let identity = Arc::new(
        rf_session::load_device_identity(&dir.join("identity"))
            .map(|(id, _)| id)
            .map_err(|e| RunError::Agent(e.to_string()))?,
    );
    let prefs = Prefs::load(&prefs_path(&dir));
    let relay = opts.relay.or_else(|| prefs.relay_addr());
    let relay_token = opts.relay_token.or_else(|| prefs.relay_secret());
    let allowed = AllowedControllers::load(dir.join("devices").join("allowed.txt"));

    let profile = rf_platform::device_profile();
    let personal = rf_personal::Personal::open(&dir, &profile.os_label);
    if let Some(prof) = crate::active_profile() {
        let base_name = personal.me().name;
        personal.set_name(&format!("{base_name} ({prof})"));
    }
    let backend = rf_platform::platform_backend();
    let caps = backend.info().capabilities;

    let mut grantable = CapabilitySet::EMPTY
        .with(Capability::ClipboardIn)
        .with(Capability::ClipboardOut)
        .with(Capability::FileIn)
        .with(Capability::FileOut)
        .with(Capability::Audio)
        .with(Capability::Terminal)
        .with(Capability::DeviceAdmin);
    if opts.enable_view && caps.capture {
        grantable = grantable.with(Capability::View);
    }
    if caps.inject_keyboard && caps.inject_pointer {
        grantable = grantable.with(Capability::Input);
    }
    if opts.ssh_forward.is_some() {
        grantable = grantable.with(Capability::SshForward);
    }

    let required = if opts.ssh_forward.is_some() {
        Capability::SshForward
    } else if opts.enable_view && grantable.contains(Capability::View) {
        Capability::View
    } else if grantable.contains(Capability::Input) {
        Capability::Input
    } else {
        return Err(RunError::Agent(
            "当前无图形平台不支持键鼠注入，请至少通过 --ssh-forward 127.0.0.1:22 启用受限 SSH 转发"
                .to_owned(),
        ));
    };

    let service = if opts.ssh_forward.is_some() {
        RelayService::Terminal
    } else if opts.enable_view && grantable.contains(Capability::View) {
        RelayService::Desktop
    } else {
        RelayService::Kvm
    };

    let mut agent = Agent::new(SessionAgentOptions {
        grantable,
        required,
        thread_name: "rf-standalone-agent",
    })
    .with_transfers(prefs_path(&dir), downloads_dir(&dir))
    .with_remote_settings_host(Arc::new(HeadlessSettingsHost(personal.clone())))
    .with_concurrent_sessions(opts.max_sessions)
    .with_non_loopback_tunnel(opts.allow_lan_tunnel);
    if opts.enable_view && grantable.contains(Capability::View) {
        let media = rf_session::video::local_media();
        agent = agent.with_view(Box::new(move |link, displays| {
            rf_session::video::start_stream(link, displays, media.clone(), false)
        }));
    }
    if let Some(target) = opts.ssh_forward {
        agent = agent.with_ssh_forward(target);
    }

    if !opts.listen_addrs.is_empty() {
        agent.start_addrs(&identity, None, &opts.listen_addrs);
    } else if let Some((lo, hi)) = opts.listen_range {
        let _ = agent.start_range(&identity, None, lo, hi);
    } else {
        agent.start(&identity, None, opts.port);
    }
    let Some(listening) = agent.listening() else {
        return Err(RunError::Agent(
            agent
                .message
                .take()
                .unwrap_or_else(|| format!("无法监听端口 {}", opts.port)),
        ));
    };
    let all_listening = agent.listening_addrs();
    let loopback_only = !all_listening.is_empty()
        && all_listening.iter().all(|a| a.ip().is_loopback())
        && relay.is_none();
    let dir = data_dir();
    let ui_active = ui_primary_running(&dir);
    if loopback_only || ui_active {
        // 仅监听回环地址，或同机桌面 GUI 主实例已在运行（拥有 47801/47802 端口）时，
        // 不得向 Git 设备目录回写单端口覆盖 GUI 的 desktop/kvm 服务记录。
        personal.set_publish_self(false);
    }

    if let Some(ref r) = relay {
        agent.sync_relay(identity.clone(), None, service, Some(r.clone()), relay_token);
        personal.set_relay(Some(r));
    }
    if !loopback_only {
        let issue_rx = personal.register_issue_listener(service.as_str(), identity.clone(), None);
        agent.set_external_incoming(Some(issue_rx));
        personal.set_service(service.as_str(), Some(listening.port()));
        if opts.enable_view && grantable.contains(Capability::View) {
            personal.set_service("desktop", Some(listening.port()));
        }
        if !ui_active {
            personal.sync();
        }
    }

    eprintln!("RustFlows 独立被控端已启动");
    eprintln!("  设备指纹  {}", identity.fingerprint());
    let listen_summary: Vec<String> = all_listening.iter().map(ToString::to_string).collect();
    eprintln!("  直连监听  {}（支持多端口与 IPv4/IPv6 双栈）", listen_summary.join(", "));
    eprintln!("  并发会话  最多 {} 路并行（共享唯一输入租约）", opts.max_sessions);
    eprintln!("  跨网通道  Git Issue P2P 打洞优先 + Git 密文兜底（已就绪）");
    eprintln!(
        "  密文中继  {}",
        relay.as_deref().unwrap_or("未启用（仅直连 / P2P / Git 通道）")
    );
    eprintln!(
        "  SSH 转发  {}",
        opts.ssh_forward
            .map_or_else(|| "未启用".to_owned(), |a| a.socket_addr().to_string())
    );
    eprintln!(
        "  接入策略  {}",
        if opts.unattended {
            "无人值守（显式开启，允许所有已认证连接）"
        } else {
            "同账号自动允许 + 本地白名单（拒绝陌生设备）"
        }
    );

    let mut last_sync = Instant::now();
    let mut logged_active = false;
    let update_repo = crate::updater::configured_repo();
    let mut next_update_check = Instant::now() + Duration::from_secs(20);
    type UpdateCheckResult = Result<Option<(std::path::PathBuf, String)>, String>;
    let mut update_rx: Option<std::sync::mpsc::Receiver<UpdateCheckResult>> = None;
    let mut pending_update: Option<(std::path::PathBuf, String)> = None;
    loop {
        if last_sync.elapsed() >= Duration::from_secs(300) {
            if !loopback_only {
                let ui_now = ui_primary_running(&dir);
                personal.set_publish_self(!ui_now);
            }
            personal.sync();
            last_sync = Instant::now();
        }
        if crate::updater::can_self_update() && pending_update.is_none() {
            if let Some(rx) = &update_rx {
                match rx.try_recv() {
                    Ok(Ok(Some((path, tag)))) => {
                        update_rx = None;
                        eprintln!("[update] 已下载并校验新版本 {tag}，等待空闲后自动替换重启");
                        pending_update = Some((path, tag));
                    }
                    Ok(Ok(None)) => {
                        update_rx = None;
                        next_update_check = Instant::now() + Duration::from_secs(300);
                    }
                    Ok(Err(e)) => {
                        update_rx = None;
                        eprintln!("[update] 自动更新检查/下载失败（60 秒后重试）：{e}");
                        next_update_check = Instant::now() + Duration::from_secs(60);
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        update_rx = None;
                        next_update_check = Instant::now() + Duration::from_secs(60);
                    }
                }
            } else if Instant::now() >= next_update_check {
                let uprefs = crate::updater::UpdatePrefs::load(&dir);
                if uprefs.auto_install {
                    let repo = update_repo.clone();
                    let dest = crate::updater::updates_dir(&dir);
                    let (tx, rx) = std::sync::mpsc::channel();
                    update_rx = Some(rx);
                    let _ = std::thread::Builder::new()
                        .name("rf-agent-update".to_owned())
                        .spawn(move || {
                            let res = match crate::updater::check_latest(
                                &repo,
                                crate::updater::CURRENT_VERSION,
                            ) {
                                Ok(crate::updater::CheckOutcome::Available(info)) => {
                                    match crate::updater::download_release(&info, &dest) {
                                        Ok(dl) if dl.verified_against_checksums => {
                                            Ok(Some((dl.path, info.tag)))
                                        }
                                        Ok(_) => Err("缺少官方 SHA-256 校验，已跳过".to_owned()),
                                        Err(e) => Err(e),
                                    }
                                }
                                Ok(_) => Ok(None),
                                Err(e) => Err(e),
                            };
                            let _ = tx.send(res);
                        });
                } else {
                    next_update_check = Instant::now() + Duration::from_secs(300);
                }
            }
        }
        if agent.conn.is_none()
            && let Some((archive, tag)) = pending_update.take()
        {
            match crate::updater::stage_binary_replacement(&archive, true, &tag) {
                Ok(exe) => {
                    eprintln!("[update] 已替换可执行文件为 {tag}，正在优雅重启独立被控端…");
                    personal.unregister_issue_listener(service.as_str());
                    agent.stop();
                    drop(agent);
                    if let Err(e) = crate::updater::spawn_restarted_self(&exe) {
                        return Err(RunError::Agent(e));
                    }
                    return Ok(());
                }
                Err(e) => {
                    eprintln!("[update] 自动替换失败（5 分钟后重试）：{e}");
                    next_update_check = Instant::now() + Duration::from_secs(300);
                }
            }
        }
        agent.tick(&backend);

        let listed =
            |fp: Fingerprint| opts.allowed_fingerprints.contains(&fp) || allowed.contains(fp);
        let approve = |fp| agent_approval(&personal, fp, listed(fp), opts.unattended);
        agent.approve_aux_where(&backend, approve);

        if let Some(conn) = &mut agent.conn {
            let fp = conn.peer_fingerprint();
            if let Some(requested) = conn.prompt {
                let path = conn.path_kind().label();
                let (allow, same, label) = approve(fp);
                conn.same_account = same;
                let why = if let Some(name) = label {
                    format!("同账号设备「{name}」")
                } else if listed(fp) {
                    "管理员白名单".to_owned()
                } else if opts.unattended {
                    "无人值守策略".to_owned()
                } else {
                    "未授权设备（已拒绝）".to_owned()
                };
                eprintln!(
                    "[audit] 收到连接 {} · 路径={path} · 请求={requested:?} · 判定={} ({why})",
                    short_fp(fp),
                    if allow { "允许" } else { "拒绝" }
                );
                agent.decide(allow, &backend);
            } else {
                conn.same_account = personal.same_account(fp).is_some();
                if conn.active && !logged_active {
                    logged_active = true;
                    eprintln!(
                        "[audit] 会话激活 {} · 路径={} · 授予={:?}",
                        short_fp(fp),
                        conn.path_kind().label(),
                        conn.granted
                    );
                }
            }
        } else if logged_active {
            logged_active = false;
            eprintln!("[audit] 会话结束");
        }

        std::thread::sleep(Duration::from_millis(15));
    }
}

fn ui_primary_running(dir: &std::path::Path) -> bool {
    #[cfg(all(feature = "controller", not(any(target_os = "android", target_os = "ios"))))]
    {
        crate::instance::is_ui_running(dir)
    }
    #[cfg(not(all(feature = "controller", not(any(target_os = "android", target_os = "ios")))))]
    {
        let _ = dir;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_admission_does_not_confer_account_ownership() {
        let fp = rf_link::Identity::generate().unwrap().fingerprint();
        let dir = std::env::temp_dir()
            .join(format!("rf-approval-{}", rf_personal::fingerprint_hex(fp)));
        let personal = rf_personal::Personal::open(&dir, "test");
        for listed in [false, true] {
            for unattended in [false, true] {
                assert_eq!(
                    agent_approval(&personal, fp, listed, unattended),
                    (listed || unattended, false, None)
                );
            }
        }
        drop(personal);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parses_agent_cli_options_and_enforces_loopback() {
        let id = rf_link::Identity::generate().unwrap();
        let fp_str = id.fingerprint().to_string();
        let args: Vec<String> = [
            "--port",
            "48888",
            "--relay",
            "relay.example.com",
            "--relay-token",
            "tok",
            "--ssh-forward",
            "127.0.0.1:2222",
            "--allow-fingerprint",
            &fp_str,
            "--unattended",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let opts = AgentCliOptions::parse(&args).unwrap();
        assert_eq!(opts.port, 48888);
        assert_eq!(opts.relay.as_deref(), Some("relay.example.com:47800"));
        assert_eq!(opts.relay_token.as_deref(), Some("tok"));
        assert_eq!(
            opts.ssh_forward.unwrap().socket_addr(),
            "127.0.0.1:2222".parse().unwrap()
        );
        assert_eq!(opts.allowed_fingerprints, vec![id.fingerprint()]);
        assert!(opts.unattended);

        // 非回环 SSH 转发必须被拒绝。
        let bad: Vec<String> = ["--ssh-forward", "192.168.1.5:22"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert!(AgentCliOptions::parse(&bad).is_err());

        // 多端口、端口区间与并发会话上限解析。
        let multi: Vec<String> = [
            "--listen",
            "0.0.0.0:47803,127.0.0.1:47903",
            "--listen-range",
            "47810-47899",
            "--max-sessions",
            "24",
            "--allow-lan-tunnel",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let mopts = AgentCliOptions::parse(&multi).unwrap();
        assert_eq!(mopts.listen_addrs.len(), 2);
        assert_eq!(mopts.listen_range, Some((47810, 47899)));
        assert_eq!(mopts.max_sessions, 24);
        assert!(mopts.allow_lan_tunnel);
    }
}
