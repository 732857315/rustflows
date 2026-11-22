//! 软件 KVM 插件（README §6）：一套键盘鼠标控制多台设备。
//!
//! - 控制端：全局捕获本机键鼠；双方的全部屏幕在排列视图中按实际摆放位置排好，鼠标移出与
//!   对方屏幕相邻的边缘时切换到对方，移回或按 Control+Option+Esc 回到本机；
//! - 被控端：监听加密连接，每次连接都需要本机用户核对对方指纹并同意，之后注入收到的键鼠；
//! - 连接为 TLS 1.3（rf-link）。控制端只需输入对方 IP：首次连接时两边显示同一个验证码供核对，
//!   之后按公钥指纹自动识别该设备；会话协议、输入序号、心跳、
//!   看门狗与按键释放由 rf-core / rf-input 保证，越边判断由 rf-kvm 完成。
//!
//! 平台能力通过 rf-platform 调用；目前 macOS 已实现，其他平台的后端尚未实现时页面会说明。

mod agent;
mod controller;
mod layout;
mod trust;
mod wire;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rf_link::{Fingerprint, Identity, Link, LinkError};
use rf_personal::{DeviceRecord, Personal, lan_addresses};
use rf_platform::{CaptureVerdict, InputCapture, Os, Permission, PermissionState, PlatformBackend};
use rf_plugin::{
    ActionId, Badge, Capability, CapabilitySet, FieldId, Manifest, Maturity, PageId, PageSpec,
    Plugin, Tone, View, Waker,
};

use crate::agent::{Agent, DEFAULT_PORT};
use crate::controller::ControllerCore;
use crate::layout::local_screens;
use crate::trust::{AllowedControllers, KnownPeers};

const SUPPORTED: bool = cfg!(target_os = "macos");

const MANIFEST: Manifest = Manifest {
    id: "rustflows.kvm",
    name: "软件 KVM",
    summary: if SUPPORTED {
        "一套键鼠跨设备：越过屏幕边缘切换，经加密连接转发，被控端每次需本机同意。"
    } else {
        "一套键鼠跨设备、统一屏幕拓扑与越边切换（本平台的全局捕获与注入尚未实现）。"
    },
    maturity: if SUPPORTED {
        Maturity::Ready
    } else {
        Maturity::NotImplemented
    },
    capabilities: CapabilitySet::EMPTY.with(Capability::Input),
    platforms: &[Os::MacOs, Os::Windows, Os::Linux, Os::Android],
};

/// 页面。
pub const PAGE: PageId = PageId("kvm");
/// 对方地址。
pub const ADDR: FieldId = FieldId("addr");
/// 开启被控。
pub const START_SHARE: ActionId = ActionId("share");
/// 停止被控。
pub const STOP_SHARE: ActionId = ActionId("unshare");
/// 允许请求。
pub const ALLOW: ActionId = ActionId("allow");
/// 拒绝请求。
pub const DENY: ActionId = ActionId("deny");
/// 断开当前控制本机的设备。
pub const DROP_PEER: ActionId = ActionId("drop");
/// 连接对方。
pub const CONNECT: ActionId = ActionId("connect");
/// 断开对方。
pub const DISCONNECT: ActionId = ActionId("disconnect");
/// 对方身份变化后，重新核对验证码连接。
pub const REVERIFY: ActionId = ActionId("reverify");
/// 允许 / 不允许我的其他设备直接控制本机。
pub const TOGGLE_AUTO: ActionId = ActionId("auto-accept");
/// 连接“我的设备”中的第 i 台。
pub const CONNECT_DEVICE: [ActionId; 8] = [
    ActionId("device-0"),
    ActionId("device-1"),
    ActionId("device-2"),
    ActionId("device-3"),
    ActionId("device-4"),
    ActionId("device-5"),
    ActionId("device-6"),
    ActionId("device-7"),
];
/// 定期同步账号中的设备目录。
const ACCOUNT_SYNC: Duration = Duration::from_secs(5 * 60);
const MAX_FIELD: usize = 256;

/// 控制期间检查本机显示器变化的间隔（毫秒）。
const DISPLAY_POLL_MS: u64 = 2000;

struct KvmPlugin {
    data_dir: PathBuf,
    identity: Option<Arc<Identity>>,
    identity_error: Option<String>,
    waker: Option<Waker>,
    agent: Agent,
    addr: String,
    displays_polled: u64,
    connecting: Option<Connecting>,
    /// 已知设备（控制端）与曾允许过的控制端（被控端）。
    known: KnownPeers,
    allowed: AllowedControllers,
    /// 本次连接的地址，会话被对方同意后记住它对应的指纹。
    session_addr: Option<String>,
    /// 该地址上的设备身份与记住的不同，等待用户选择重新验证。
    mismatch: Option<String>,
    core: Option<Arc<Mutex<ControllerCore>>>,
    capture: Option<Box<dyn InputCapture>>,
    ctl_message: Option<String>,
    /// 账号中的本人设备（同一 GitHub/Gitee 账号）。
    personal: Option<Personal>,
    /// 用户关闭了“允许其他设备连接本机”。
    share_off: bool,
    /// 启动后在第一次定时驱动时开始监听（此时界面已经设置好唤醒器）。
    auto_share: bool,
}

/// 正在建立的连接。
struct Connecting {
    rx: Receiver<Result<Link, LinkError>>,
    addr: String,
}

/// 补全默认端口。
fn normalize_addr(input: &str) -> Option<String> {
    let addr = input.trim();
    if addr.is_empty() {
        return None;
    }
    // 不带端口的 IPv4/主机名，或带方括号的 IPv6。
    if !addr.contains(':') || addr.ends_with(']') {
        return Some(format!("{addr}:{DEFAULT_PORT}"));
    }
    // 不带方括号的 IPv6。
    if addr.matches(':').count() > 1 && !addr.starts_with('[') {
        return Some(format!("[{addr}]:{DEFAULT_PORT}"));
    }
    Some(addr.to_owned())
}

fn share_off_path(data_dir: &Path) -> PathBuf {
    data_dir.join("kvm").join("share-off")
}

/// 创建插件。设备身份保存在 `data_dir/identity` 下。`personal` 为本人设备目录：
/// 同一 GitHub/Gitee 账号的设备之间不需要验证码或确认即可直接控制。
pub fn plugin(data_dir: PathBuf, personal: Option<Personal>) -> Box<dyn Plugin> {
    let share_off = share_off_path(&data_dir).exists();
    Box::new(KvmPlugin {
        personal,
        share_off,
        auto_share: !share_off,
        data_dir: data_dir.clone(),
        identity: None,
        identity_error: None,
        waker: None,
        agent: Agent::default(),
        addr: String::new(),
        displays_polled: 0,
        connecting: None,
        known: KnownPeers::load(data_dir.join("kvm").join("peers.txt")),
        allowed: AllowedControllers::load(data_dir.join("kvm").join("allowed.txt")),
        session_addr: None,
        mismatch: None,
        core: None,
        capture: None,
        ctl_message: None,
    })
}

/// 本人的其他设备请求控制本机：本机允许时直接同意，不弹出确认。返回是否已直接同意。
/// 对方还不在本机缓存的目录中时先同步一次（可能是刚登录的新设备），期间照常显示确认请求。
fn accept_own_device(
    agent: &mut Agent,
    personal: &Personal,
    platform: &dyn PlatformBackend,
) -> bool {
    let Some(fp) = agent
        .conn
        .as_ref()
        .filter(|c| c.prompt.is_some())
        .map(|c| c.peer_fingerprint())
    else {
        return false;
    };
    match personal.auto_accept(fp) {
        Some(device) => {
            if let Some(conn) = &mut agent.conn {
                conn.trusted = Some(device.name);
            }
            // 不需要用户处理，不打断当前操作。
            let _ = agent.take_attention();
            agent.decide(true, platform);
            true
        }
        None => {
            if personal.same_account(fp).is_none() {
                personal.sync_if_stale(Duration::from_secs(20));
            }
            false
        }
    }
}

fn platform() -> impl PlatformBackend {
    rf_platform::platform_backend()
}

/// 与某台设备的屏幕排列保存在 `data_dir/kvm/layout-<指纹>.txt`：对方屏幕组的位置。
fn layout_path(data_dir: &Path, peer: Fingerprint) -> PathBuf {
    let hex: String = peer.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
    data_dir.join("kvm").join(format!("layout-{hex}.txt"))
}

fn load_layout(path: &Path) -> Option<(f64, f64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut it = text.split_whitespace().map(str::parse::<f64>);
    let (x, y) = (it.next()?.ok()?, it.next()?.ok()?);
    (x.is_finite() && y.is_finite() && x.abs() < 1.0e7 && y.abs() < 1.0e7).then_some((x, y))
}

fn save_layout(path: &Path, (x, y): (f64, f64)) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, format!("{x} {y}\n"))
}

impl KvmPlugin {
    fn identity(&mut self) -> Option<Arc<Identity>> {
        if self.identity.is_none() && self.identity_error.is_none() {
            match Identity::load_or_create(&self.data_dir.join("identity")) {
                Ok(id) => self.identity = Some(Arc::new(id)),
                Err(e) => self.identity_error = Some(e.to_string()),
            }
        }
        self.identity.clone()
    }

    /// 连接对方。已知设备自动核对指纹；首次连接（或用户选择重新验证）时双方核对验证码。
    fn connect(&mut self, reverify: bool) {
        if self.core.is_some() || self.connecting.is_some() {
            return;
        }
        let Some(identity) = self.identity() else {
            return;
        };
        let Some(addr) = normalize_addr(&self.addr) else {
            self.ctl_message = Some("请输入对方地址，例如 192.168.1.20".to_owned());
            return;
        };
        let expected = if reverify {
            None
        } else {
            self.known.get(&addr)
        };
        self.mismatch = None;
        let (tx, rx) = mpsc::channel();
        let waker = self.waker.clone();
        let target = addr.clone();
        let spawned = thread::Builder::new()
            .name("rf-kvm-connect".to_owned())
            .spawn(move || {
                let result = rf_link::connect(&target, &identity, expected, waker.clone());
                let _ = tx.send(result);
                if let Some(w) = waker {
                    w();
                }
            });
        match spawned {
            Ok(_) => {
                self.connecting = Some(Connecting { rx, addr });
                self.ctl_message = None;
            }
            Err(e) => self.ctl_message = Some(e.to_string()),
        }
    }

    /// 开始允许其他设备连接本机。默认端口被占用时（例如同一台机器上的第二个实例）改用随机端口，
    /// 端口通过账号设备目录告知本人的其他设备。
    fn start_sharing(&mut self) {
        let Some(id) = self.identity() else {
            return;
        };
        self.agent.start(&id, self.waker.clone(), DEFAULT_PORT);
        if self.agent.listening().is_none() {
            self.agent.message = None;
            self.agent.start(&id, self.waker.clone(), 0);
        }
        if let Some(addr) = self.agent.listening() {
            if let Some(p) = &self.personal {
                p.set_service("kvm", Some(addr.port()));
            }
            if self.share_off {
                self.share_off = false;
                let _ = std::fs::remove_file(share_off_path(&self.data_dir));
            }
        }
    }

    fn stop_sharing(&mut self) {
        self.agent.stop();
        if let Some(p) = &self.personal {
            p.set_service("kvm", None);
        }
        self.share_off = true;
        let path = share_off_path(&self.data_dir);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, b"");
    }

    /// 我的其他设备中正在提供键鼠共享的。
    fn my_devices(&self) -> Vec<DeviceRecord> {
        self.personal
            .as_ref()
            .map(|p| p.view().devices)
            .unwrap_or_default()
            .into_iter()
            .filter(|d| d.services.contains_key("kvm") && !d.addrs.is_empty())
            .take(CONNECT_DEVICE.len())
            .collect()
    }

    /// 连接我的某台设备：按账号中的公钥指纹核对身份，不需要验证码；依次尝试它的各个地址。
    fn connect_device(&mut self, index: usize) {
        if self.core.is_some() || self.connecting.is_some() {
            return;
        }
        let Some(device) = self.my_devices().into_iter().nth(index) else {
            return;
        };
        let (Some(identity), Ok(fp)) = (self.identity(), Fingerprint::parse(&device.fingerprint))
        else {
            return;
        };
        let port = device.services.get("kvm").copied().unwrap_or(DEFAULT_PORT);
        let targets: Vec<String> = device
            .addrs
            .iter()
            .filter_map(|a| normalize_addr(&format!("{a}:{port}")))
            .collect();
        let (tx, rx) = mpsc::channel();
        let waker = self.waker.clone();
        let spawned = thread::Builder::new()
            .name("rf-kvm-connect".to_owned())
            .spawn(move || {
                let mut result = Err(LinkError::Closed);
                for t in &targets {
                    result = rf_link::connect(t, &identity, Some(fp), waker.clone());
                    if result.is_ok() {
                        break;
                    }
                }
                let _ = tx.send(result);
                if let Some(w) = waker {
                    w();
                }
            });
        match spawned {
            Ok(_) => {
                self.connecting = Some(Connecting {
                    rx,
                    addr: String::new(),
                });
                self.ctl_message = None;
            }
            Err(e) => self.ctl_message = Some(e.to_string()),
        }
    }

    /// 先停止全局捕获（不能持有控制端锁），再断开。
    fn disconnect(&mut self) {
        self.capture = None;
        if let Some(core) = self.core.take()
            && let Ok(mut c) = core.lock()
        {
            c.disconnect(&platform());
        }
        self.connecting = None;
    }

    fn controller_tick(&mut self, now_ms: u64) {
        if let Some(pending) = &self.connecting {
            match pending.rx.try_recv() {
                Ok(Ok(link)) => {
                    self.session_addr = Some(pending.addr.clone()).filter(|a| !a.is_empty());
                    self.connecting = None;
                    let local = local_screens(&platform());
                    let saved = load_layout(&layout_path(&self.data_dir, link.peer_fingerprint()));
                    match (local.is_empty(), self.identity.clone()) {
                        (false, Some(id)) => {
                            match ControllerCore::new(
                                Arc::new(link),
                                local,
                                id.fingerprint(),
                                saved,
                            ) {
                                Some(core) => self.core = Some(Arc::new(Mutex::new(core))),
                                None => self.ctl_message = Some("无法建立屏幕拓扑".to_owned()),
                            }
                        }
                        _ => self.ctl_message = Some("无法获取本机显示器".to_owned()),
                    }
                }
                Ok(Err(LinkError::FingerprintMismatch)) if pending.addr.is_empty() => {
                    self.connecting = None;
                    self.ctl_message =
                        Some("该地址上现在是另一台设备，请等它的网络信息更新后再试".to_owned());
                }
                Ok(Err(LinkError::FingerprintMismatch)) => {
                    self.mismatch = Some(pending.addr.clone());
                    self.connecting = None;
                    self.ctl_message = None;
                }
                Ok(Err(e)) => {
                    self.connecting = None;
                    self.ctl_message = Some(e.to_string());
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.connecting = None,
            }
        }
        let Some(core) = self.core.clone() else {
            return;
        };
        let (active, closed, peer) = {
            let Ok(mut c) = core.lock() else {
                return;
            };
            let p = platform();
            while let Some(event) = c.link().try_recv() {
                c.on_link(event, &p);
            }
            c.tick();
            if now_ms.saturating_sub(self.displays_polled) >= DISPLAY_POLL_MS {
                self.displays_polled = now_ms;
                c.set_local(local_screens(&p));
            }
            (c.active, c.closed.clone(), c.link().peer_fingerprint())
        };
        // 对方同意后记住这个地址上的设备，以后连接自动核对。
        if active
            && let Some(addr) = self.session_addr.take()
            && let Err(e) = self.known.remember(&addr, peer)
        {
            self.ctl_message = Some(format!("无法保存已知设备：{e}"));
        }
        if let Some(reason) = closed {
            self.capture = None;
            self.core = None;
            self.ctl_message = Some(reason);
            return;
        }
        if active && self.capture.is_none() {
            let shared = core.clone();
            let handler = Box::new(move |input| match shared.lock() {
                Ok(mut c) => c.on_input(input, &platform()),
                Err(_) => CaptureVerdict::Pass,
            });
            match platform().capture_input(handler) {
                Ok(capture) => self.capture = Some(capture),
                Err(e) => {
                    self.ctl_message = Some(format!("无法捕获本机键鼠：{e}"));
                    self.disconnect();
                }
            }
        }
    }

    fn permission_note(&self, view: View) -> View {
        let p = platform();
        let info = p.info().capabilities;
        if !info.global_input_capture || !info.inject_pointer {
            return view.summary(
                Badge::new("不支持", Tone::Neutral),
                "本平台的全局键鼠捕获与注入尚未实现，目前只能在 macOS 上使用。",
            );
        }
        if p.permission(Permission::Accessibility) != PermissionState::Granted {
            return view.summary(
                Badge::new("缺少权限", Tone::Negative),
                "请在 系统设置 → 隐私与安全性 → 辅助功能 中允许本程序（或启动它的终端），然后重新打开。",
            );
        }
        view
    }

    /// 账号：使用本机已有的 GitHub/Gitee 登录识别本人的设备。
    fn account_view(&self, mut view: View) -> View {
        let Some(personal) = &self.personal else {
            return view;
        };
        let v = personal.view();
        if !v.enabled {
            return view;
        }
        view = view.section("我的设备");
        if v.accounts.is_empty() {
            let text = if v.synced {
                "本机没有登录 GitHub 或 Gitee。登录后（例如用 git 或 gh 登录），同一账号的设备之间可以直接控制，不需要验证码。"
            } else {
                "正在通过本机的 GitHub / Gitee 登录识别你的设备…"
            };
            view = view.summary(Badge::new("账号", Tone::Neutral), text);
        } else {
            let names: Vec<String> = v
                .accounts
                .iter()
                .map(|a| format!("{} {}", a.provider.label(), a.login))
                .collect();
            view = view.summary(
                Badge::new("账号", Tone::Positive),
                format!("{}：同一账号的设备自动互相识别", names.join("、")),
            );
            let (state, label) = if v.auto_accept {
                ("允许你的其他设备直接控制本机", "关闭")
            } else {
                ("你的其他设备控制本机前也需要你在这里同意", "改为直接允许")
            };
            view = view
                .summary(
                    Badge::new(
                        if v.auto_accept {
                            "已开启"
                        } else {
                            "已关闭"
                        },
                        Tone::Neutral,
                    ),
                    state,
                )
                .button(label, TOGGLE_AUTO, false);
        }
        if let Some(e) = &v.error {
            view = view.summary(Badge::new("同步", Tone::Negative), e.clone());
        }
        view
    }

    fn agent_view(&self, mut view: View) -> View {
        view = view.section("允许其他设备控制本机");
        match self.agent.listening() {
            Some(addr) => {
                let ips = lan_addresses();
                let ip = match ips.as_slice() {
                    [] => "本机 IP".to_owned(),
                    [one] => one.clone(),
                    [first, rest @ ..] => format!("{first}（或 {}）", rest.join("、")),
                };
                let port = match addr.port() {
                    DEFAULT_PORT => String::new(),
                    p => format!("，端口 {p}"),
                };
                let own = self.personal.as_ref().is_some_and(|p| {
                    let v = p.view();
                    v.enabled && v.auto_accept && !v.accounts.is_empty()
                });
                let rule = if own {
                    "你的设备可以直接控制本机；其他设备需要你在这里核对验证码并同意。"
                } else {
                    "每个连接都需要你在这里核对验证码并同意。"
                };
                view = view.summary(
                    Badge::new("已开启", Tone::Positive),
                    format!("其他设备输入 {ip}{port} 即可连接。{rule}"),
                );
                if let Some(conn) = &self.agent.conn {
                    if conn.prompt.is_some() {
                        let seen = if self.allowed.contains(conn.peer_fingerprint()) {
                            Badge::new("曾允许过", Tone::Neutral)
                        } else {
                            Badge::new("新设备", Tone::Accent)
                        };
                        view = view
                            .summary(seen, format!("{} 请求控制本机键鼠", conn.remote()))
                            .summary(Badge::new("验证码", Tone::Accent), conn.code())
                            .text("请确认对方屏幕上显示的验证码与这里完全相同，再点“允许”。不一致时请拒绝：可能有人在冒充对方。")
                            .button("允许", ALLOW, true)
                            .button("拒绝", DENY, false);
                    } else if conn.active {
                        let who = match &conn.trusted {
                            Some(name) => format!("你的设备「{name}」"),
                            None => conn.remote(),
                        };
                        view = view
                            .summary(
                                Badge::new("被控中", Tone::Accent),
                                format!(
                                    "{who} 正在控制本机键鼠，已注入 {} 个事件。",
                                    conn.injected
                                ),
                            )
                            .button("断开", DROP_PEER, true);
                    } else {
                        view = view.summary(Badge::new("握手中", Tone::Neutral), conn.remote());
                    }
                }
                view = view.button("停止", STOP_SHARE, false);
            }
            None => {
                view = view
                    .summary(
                        Badge::new("未开启", Tone::Neutral),
                        "开启后，你的其他设备可以直接控制本机；其他人的设备需要你在这里同意。",
                    )
                    .button("开启", START_SHARE, true);
            }
        }
        if let Some(m) = &self.agent.message {
            view = view.summary(Badge::new("提示", Tone::Neutral), m.clone());
        }
        view
    }

    fn controller_view(&self, mut view: View) -> View {
        view = view.section("控制其他设备");
        let state = self.core.as_ref().and_then(|c| {
            c.lock().ok().map(|c| {
                (
                    c.active,
                    c.awaiting_consent,
                    c.remote_active(),
                    c.forwarded,
                    c.arrange_view(),
                    c.layout_error.clone(),
                    c.link().verification_code(),
                )
            })
        });
        match state {
            Some((true, _, remote, forwarded, arrangement, layout_error, _)) => {
                let now = if remote { "对方" } else { "本机" };
                view = view.summary(
                    Badge::new("已连接", Tone::Positive),
                    format!("当前控制：{now} · 已转发 {forwarded} 个事件"),
                );
                match arrangement {
                    Some(arrangement) => {
                        view = view.arrange(arrangement).text(
                            "把“对方”的屏幕拖到它们实际摆放的位置，松手后会贴到最近的屏幕边上。鼠标移出与对方屏幕相邻的边缘即可控制对方；按 Control+Option+Esc 立即回到本机。",
                        );
                    }
                    None => {
                        view = view
                            .summary(Badge::new("排列", Tone::Neutral), "正在等待对方的屏幕信息…");
                    }
                }
                if let Some(e) = layout_error {
                    view = view.summary(Badge::new("排列", Tone::Negative), e);
                }
                view = view.button("断开", DISCONNECT, true);
            }
            Some((false, true, .., code)) => {
                view = view
                    .summary(
                        Badge::new("等待同意", Tone::Accent),
                        "请在对方设备上点“允许”。",
                    )
                    .summary(Badge::new("验证码", Tone::Accent), code)
                    .text("对方屏幕上会显示同一个验证码，两边一致才说明连上的是对方本人的设备。")
                    .button("取消", DISCONNECT, false);
            }
            Some(_) => {
                view = view
                    .summary(Badge::new("握手中", Tone::Neutral), "正在建立会话…")
                    .button("取消", DISCONNECT, false);
            }
            None if self.connecting.is_some() => {
                view = view.summary(Badge::new("连接中", Tone::Neutral), "正在建立加密连接…");
            }
            None => {
                for (i, d) in self.my_devices().iter().enumerate() {
                    let addr = d.addrs.first().cloned().unwrap_or_default();
                    view = view
                        .summary(
                            Badge::new(d.os.clone(), Tone::Accent),
                            format!("{} · {addr}", d.name),
                        )
                        .button(format!("控制 {}", d.name), CONNECT_DEVICE[i], true);
                }
                view = view
                    .field(
                        ADDR,
                        "对方地址",
                        self.addr.clone(),
                        "对方的 IP，例如 192.168.1.20",
                        Some(CONNECT),
                    )
                    .button("连接", CONNECT, self.my_devices().is_empty());
                if let Some(addr) = &self.mismatch {
                    view = view
                        .summary(
                            Badge::new("身份已变化", Tone::Negative),
                            format!(
                                "{addr} 上的设备与上次连接的不是同一台。如果对方重装过系统或换了设备，可以重新验证：连接后核对两边的验证码。否则可能有人在冒充对方。"
                            ),
                        )
                        .button("重新验证", REVERIFY, false);
                } else {
                    view = view.text("只需输入对方的 IP。第一次连接时两边会显示同一个验证码供核对，之后自动识别这台设备。");
                }
            }
        }
        if let Some(m) = &self.ctl_message {
            view = view.summary(Badge::new("提示", Tone::Neutral), m.clone());
        }
        view
    }
}

impl Plugin for KvmPlugin {
    fn manifest(&self) -> &Manifest {
        &MANIFEST
    }

    fn pages(&self) -> Vec<PageSpec> {
        vec![PageSpec {
            id: PAGE,
            title: "键鼠共享".to_owned(),
            order: 20,
        }]
    }

    fn start(&mut self) -> std::io::Result<()> {
        let _ = self.identity();
        Ok(())
    }

    fn view(&mut self, _page: PageId) -> View {
        let mut view = View::new().text(
            "一套键盘鼠标控制多台电脑：鼠标移出屏幕边缘即切换到另一台设备。同一 GitHub/Gitee 账号的设备之间直接控制；其他设备只需输入 IP，第一次连接时核对验证码。",
        );
        if let (None, Some(e)) = (&self.identity, &self.identity_error) {
            return view.summary(Badge::new("身份错误", Tone::Negative), e.clone());
        }
        view = self.permission_note(view);
        view = self.account_view(view);
        view = self.agent_view(view);
        self.controller_view(view)
    }

    fn act(&mut self, _page: PageId, action: ActionId) {
        let p = platform();
        match action {
            START_SHARE => self.start_sharing(),
            STOP_SHARE => self.stop_sharing(),
            TOGGLE_AUTO => {
                if let Some(p) = &self.personal {
                    p.set_auto_accept(!p.view().auto_accept);
                }
            }
            ALLOW => {
                if let Some(fp) = self.agent.conn.as_ref().map(|c| c.peer_fingerprint())
                    && let Err(e) = self.allowed.insert(fp)
                {
                    self.agent.message = Some(format!("无法保存允许记录：{e}"));
                }
                self.agent.decide(true, &p);
            }
            DENY => self.agent.decide(false, &p),
            DROP_PEER => self.agent.disconnect(),
            CONNECT => self.connect(false),
            REVERIFY => self.connect(true),
            DISCONNECT => self.disconnect(),
            other => {
                if let Some(i) = CONNECT_DEVICE.iter().position(|a| *a == other) {
                    self.connect_device(i);
                }
            }
        }
    }

    fn field_changed(&mut self, _page: PageId, field: FieldId, value: String) {
        let value: String = value.chars().take(MAX_FIELD).collect();
        if field == ADDR {
            self.addr = value;
            self.mismatch = None;
        }
    }

    fn tick(&mut self, now_ms: u64) {
        if std::mem::take(&mut self.auto_share) {
            self.start_sharing();
        }
        if let Some(p) = &self.personal {
            p.sync_if_stale(ACCOUNT_SYNC);
        }
        self.agent.tick(&platform());
        if let Some(p) = &self.personal {
            accept_own_device(&mut self.agent, p, &platform());
        }
        self.controller_tick(now_ms);
    }

    fn set_waker(&mut self, waker: Waker) {
        if let Some(p) = &self.personal {
            p.set_waker(waker.clone());
        }
        self.waker = Some(waker);
    }

    fn arrange_drag(&mut self, _page: PageId, group: u32, dx: f64, dy: f64) {
        if group == 1
            && let Some(core) = &self.core
            && let Ok(mut c) = core.lock()
        {
            c.drag(dx, dy);
        }
    }

    fn arrange_drop(&mut self, _page: PageId, group: u32) {
        if group != 1 {
            return;
        }
        let Some(core) = self.core.clone() else {
            return;
        };
        let (offset, peer) = match core.lock() {
            Ok(mut c) => (c.drop_arrangement(), c.link().peer_fingerprint()),
            Err(_) => return,
        };
        if let Some(offset) = offset
            && let Err(e) = save_layout(&layout_path(&self.data_dir, peer), offset)
        {
            self.ctl_message = Some(format!("无法保存屏幕排列：{e}"));
        }
    }

    fn wants_attention(&mut self) -> bool {
        self.agent.take_attention()
    }

    fn commands(&self) -> Vec<rf_plugin::CommandSpec> {
        vec![rf_plugin::CommandSpec {
            name: "kvm-id",
            summary: "显示本机设备指纹（供对方核对或填写）",
        }]
    }

    fn run_command(
        &mut self,
        _name: &str,
        _args: &[String],
        out: &mut dyn std::io::Write,
    ) -> std::io::Result<rf_plugin::CommandOutcome> {
        match self.identity() {
            Some(id) => {
                writeln!(out, "{}", id.fingerprint())?;
                Ok(rf_plugin::CommandOutcome::Success)
            }
            None => {
                writeln!(out, "{}", self.identity_error.clone().unwrap_or_default())?;
                Ok(rf_plugin::CommandOutcome::Failure)
            }
        }
    }

    fn stop(&mut self) {
        self.disconnect();
        self.agent.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use rf_platform::{
        BackendInfo, CaptureVerdict, CapturedInput, DisplayDesc, InputInjector, Permission,
        PermissionState, PlatformBackend, PlatformError, ScreenRect,
    };

    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Injected {
        Abs(u32, u16, u16),
        Rel(i32, i32),
        Button(u8, bool),
        Wheel(i32, i32),
        Key(u16, bool),
    }

    /// 模拟平台：记录注入、光标移动与冻结，不触碰真实输入。
    #[derive(Clone, Default)]
    struct Mock {
        injected: Arc<Mutex<Vec<Injected>>>,
        frozen: Arc<Mutex<bool>>,
        warps: Arc<Mutex<Vec<(f64, f64)>>>,
    }

    struct MockInjector(Arc<Mutex<Vec<Injected>>>);

    impl InputInjector for MockInjector {
        fn pointer_absolute(&mut self, display: u32, x: u16, y: u16) {
            self.0.lock().unwrap().push(Injected::Abs(display, x, y));
        }
        fn pointer_relative(&mut self, dx: i32, dy: i32) {
            self.0.lock().unwrap().push(Injected::Rel(dx, dy));
        }
        fn button(&mut self, button: u8, pressed: bool) {
            self.0
                .lock()
                .unwrap()
                .push(Injected::Button(button, pressed));
        }
        fn wheel(&mut self, dx: i32, dy: i32) {
            self.0.lock().unwrap().push(Injected::Wheel(dx, dy));
        }
        fn key(&mut self, usage: u16, pressed: bool) {
            self.0.lock().unwrap().push(Injected::Key(usage, pressed));
        }
    }

    impl PlatformBackend for Mock {
        fn info(&self) -> BackendInfo {
            BackendInfo::unimplemented("mock")
        }
        fn permission(&self, _p: Permission) -> PermissionState {
            PermissionState::Granted
        }
        /// 主屏 1000×800，左侧另有一块 800×600 的屏幕（编号 7）。
        fn displays(&self) -> Vec<DisplayDesc> {
            let d = |id, x, width, height, primary| DisplayDesc {
                id,
                rect: ScreenRect {
                    x,
                    y: 0.0,
                    width,
                    height,
                },
                primary,
            };
            vec![
                d(1, 0.0, 1000.0, 800.0, true),
                d(7, -800.0, 800.0, 600.0, false),
            ]
        }
        fn input_injector(&self) -> Result<Box<dyn InputInjector>, PlatformError> {
            Ok(Box::new(MockInjector(self.injected.clone())))
        }
        fn warp_pointer(&self, x: f64, y: f64) -> Result<(), PlatformError> {
            self.warps.lock().unwrap().push((x, y));
            Ok(())
        }
        fn freeze_pointer(&self, frozen: bool) -> Result<(), PlatformError> {
            *self.frozen.lock().unwrap() = frozen;
            Ok(())
        }
    }

    fn pump(
        agent: &mut Agent,
        core: &mut ControllerCore,
        mock: &Mock,
        done: impl Fn(&Agent, &ControllerCore) -> bool,
    ) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            agent.tick(mock);
            while let Some(ev) = core.link().try_recv() {
                core.on_link(ev, mock);
            }
            core.tick();
            if done(agent, core) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    fn mv(x: f64, dx: i32) -> CapturedInput {
        mv_xy(x, 400.0, dx, 0)
    }

    fn mv_xy(x: f64, y: f64, dx: i32, dy: i32) -> CapturedInput {
        CapturedInput::PointerMove { x, y, dx, dy }
    }

    fn key(usage: u16, pressed: bool) -> CapturedInput {
        CapturedInput::Key { usage, pressed }
    }

    #[test]
    fn address_gets_default_port() {
        assert_eq!(
            normalize_addr(" 192.168.1.20 ").as_deref(),
            Some("192.168.1.20:47801")
        );
        assert_eq!(
            normalize_addr("192.168.1.20:9000").as_deref(),
            Some("192.168.1.20:9000")
        );
        assert_eq!(
            normalize_addr("mac-mini.local").as_deref(),
            Some("mac-mini.local:47801")
        );
        assert_eq!(
            normalize_addr("fe80::1").as_deref(),
            Some("[fe80::1]:47801")
        );
        assert_eq!(
            normalize_addr("[fe80::1]").as_deref(),
            Some("[fe80::1]:47801")
        );
        assert_eq!(
            normalize_addr("[fe80::1]:9000").as_deref(),
            Some("[fe80::1]:9000")
        );
        assert_eq!(normalize_addr("  "), None);
    }

    fn injected(mock: &Mock) -> Vec<Injected> {
        mock.injected.lock().unwrap().clone()
    }

    fn personal(
        dir: &std::path::Path,
        hub: &rf_personal::memory::MemoryHub,
        logged_in: bool,
    ) -> Personal {
        let hub = hub.clone();
        Personal::with_backend(
            dir,
            "macOS",
            Box::new(move |p| {
                (logged_in && p == rf_personal::AccountProvider::GitHub).then(|| "alice".to_owned())
            }),
            Box::new(move |_, token| hub.repo(token)),
        )
    }

    fn synced(p: &Personal) {
        p.sync();
        std::thread::sleep(Duration::from_millis(30));
        let deadline = Instant::now() + Duration::from_secs(5);
        while p.view().busy && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn connect_to(agent: &Agent, dir: &std::path::Path, mock: &Mock) -> ControllerCore {
        let id = Identity::load_or_create(&dir.join("identity")).unwrap();
        let port = agent.listening().unwrap().port();
        let link = rf_link::connect(&format!("127.0.0.1:{port}"), &id, None, None).unwrap();
        ControllerCore::new(Arc::new(link), local_screens(mock), id.fingerprint(), None).unwrap()
    }

    /// 同一账号的设备直接获得控制权；账号外的设备仍需本机同意；本机可以关闭直接控制。
    #[test]
    fn own_devices_are_accepted_directly_and_others_still_asked() {
        let base = std::env::temp_dir().join(format!("rf-kvm-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let hub = rf_personal::memory::MemoryHub::default();
        let (da, db, dc) = (base.join("a"), base.join("b"), base.join("c"));
        let a = personal(&da, &hub, true);
        let b = personal(&db, &hub, true);
        let _c = personal(&dc, &hub, false);
        synced(&a);
        synced(&b);
        synced(&a);

        let mock = Mock::default();
        let mut agent = Agent::default();
        let a_id = Identity::load_or_create(&da.join("identity")).unwrap();
        agent.start(&a_id, None, 0);

        // 本人的设备：没有确认请求，直接进入控制。
        let mut core = connect_to(&agent, &db, &mock);
        assert!(pump(&mut agent, &mut core, &mock, |a, _| a
            .conn
            .as_ref()
            .is_some_and(|c| c.prompt.is_some())));
        assert!(accept_own_device(&mut agent, &a, &mock));
        assert!(!agent.take_attention(), "直接允许时不应打断用户");
        assert!(
            pump(&mut agent, &mut core, &mock, |_, c| c.active),
            "本人设备应直接获得控制"
        );
        assert_eq!(
            agent.conn.as_ref().and_then(|c| c.trusted.clone()),
            Some(b.me().name)
        );
        core.disconnect(&mock);
        assert!(pump(&mut agent, &mut core, &mock, |a, _| a.conn.is_none()));

        // 账号外的设备：仍然需要确认。
        let mut stranger = connect_to(&agent, &dc, &mock);
        assert!(pump(&mut agent, &mut stranger, &mock, |a, _| a
            .conn
            .as_ref()
            .is_some_and(|c| c.prompt.is_some())));
        assert!(!accept_own_device(&mut agent, &a, &mock));
        assert!(agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()));
        assert!(!stranger.active);
        agent.decide(false, &mock);
        assert!(pump(&mut agent, &mut stranger, &mock, |a, _| a
            .conn
            .is_none()));

        // 本机关闭直接控制后，本人的设备也需要确认。
        a.set_auto_accept(false);
        let mut core = connect_to(&agent, &db, &mock);
        assert!(pump(&mut agent, &mut core, &mock, |a, _| a
            .conn
            .as_ref()
            .is_some_and(|c| c.prompt.is_some())));
        assert!(!accept_own_device(&mut agent, &a, &mock));
        agent.stop();
        let _ = std::fs::remove_dir_all(base);
    }

    /// 被控端与控制端经真实的 TLS 连接通信，平台层为模拟对象。
    #[test]
    fn kvm_end_to_end_over_tls_with_mock_platform() {
        let agent_id = Identity::generate().unwrap();
        let ctl_id = Identity::generate().unwrap();
        let mock = Mock::default();
        let mut agent = Agent::default();
        agent.start(&agent_id, None, 0);
        let port = agent.listening().unwrap().port();
        let link = rf_link::connect(&format!("127.0.0.1:{port}"), &ctl_id, None, None).unwrap();
        let mut core = ControllerCore::new(
            Arc::new(link),
            local_screens(&mock),
            ctl_id.fingerprint(),
            None,
        )
        .unwrap();

        // 1. 被控端收到同意请求，显示的是控制端的真实指纹。
        assert!(
            pump(&mut agent, &mut core, &mock, |a, _| a
                .conn
                .as_ref()
                .is_some_and(|c| c.prompt.is_some())),
            "没有出现同意请求"
        );
        assert!(agent.take_attention(), "同意请求应要求界面关注");
        // 被控端看到的是控制端的真实身份，双方验证码一致。
        let conn = agent.conn.as_ref().unwrap();
        assert_eq!(conn.peer_fingerprint(), ctl_id.fingerprint());
        assert_eq!(conn.code(), core.link().verification_code());
        // 同意之前，控制端的输入不会生效。
        assert_eq!(core.on_input(mv(999.0, 8), &mock), CaptureVerdict::Pass);

        agent.decide(true, &mock);
        assert!(
            pump(&mut agent, &mut core, &mock, |_, c| c.active
                && c.arrangement().is_some()),
            "会话未激活或没有收到对方屏幕"
        );
        // 默认排列：对方两块屏幕整体放在本机右侧，对方的左屏（编号 7）贴着本机主屏右边。
        let placed = core.arrangement().unwrap().placed_remote();
        let left = placed.iter().find(|s| s.id == 7).unwrap();
        assert_eq!((left.x, left.y), (1000.0, 0.0));
        let view = core.arrange_view().unwrap();
        assert_eq!(view.screens.len(), 4);
        assert_eq!(view.screens.iter().filter(|s| s.movable).count(), 2);

        // 2. 光标在本机时输入照常交给本机；在本机两块屏幕之间移动不会切换。
        assert_eq!(core.on_input(mv(500.0, 0), &mock), CaptureVerdict::Pass);
        assert_eq!(core.on_input(mv(0.0, -8), &mock), CaptureVerdict::Pass);
        assert_eq!(core.on_input(mv(-400.0, -8), &mock), CaptureVerdict::Pass);
        // 本机左屏的左边缘没有邻居：顶住也不会切换。
        assert_eq!(core.on_input(mv(-800.0, -8), &mock), CaptureVerdict::Pass);
        assert!(!core.remote_active());
        // 回到主屏，顶到右边缘再右移时切换到对方的屏幕 7。
        assert_eq!(core.on_input(mv(999.0, 0), &mock), CaptureVerdict::Pass);
        assert!(!core.remote_active());
        assert_eq!(core.on_input(mv(999.0, 8), &mock), CaptureVerdict::Swallow);
        assert!(core.remote_active(), "应切换到对方");
        assert!(*mock.frozen.lock().unwrap(), "本机光标应冻结");

        // 3. 在对方输入：本机拦截，对方按序注入。
        assert_eq!(
            core.on_input(key(0x04, true), &mock),
            CaptureVerdict::Swallow
        );
        assert_eq!(
            core.on_input(key(0x04, false), &mock),
            CaptureVerdict::Swallow
        );
        assert!(pump(&mut agent, &mut core, &mock, |_, _| injected(&mock)
            .contains(&Injected::Key(0x04, false))));
        let log = injected(&mock);
        assert!(
            matches!(log[0], Injected::Abs(7, ..)),
            "进入对方时先把指针定位到对方的屏幕 7：{log:?}"
        );
        let a_down = log
            .iter()
            .position(|e| *e == Injected::Key(0x04, true))
            .unwrap();
        let a_up = log
            .iter()
            .position(|e| *e == Injected::Key(0x04, false))
            .unwrap();
        assert!(a_down < a_up);

        // 4. Control+Option+Esc 回到本机：Esc 不发给对方，修饰键在对方释放，本机光标复位。
        core.on_input(key(0xE0, true), &mock);
        core.on_input(key(0xE2, true), &mock);
        assert_eq!(
            core.on_input(key(0x29, true), &mock),
            CaptureVerdict::Swallow
        );
        assert!(!core.remote_active(), "退出热键应回到本机");
        assert!(!*mock.frozen.lock().unwrap());
        assert!(!mock.warps.lock().unwrap().is_empty());
        for u in [0x29, 0xE2, 0xE0] {
            assert_eq!(core.on_input(key(u, false), &mock), CaptureVerdict::Pass);
        }
        assert!(pump(&mut agent, &mut core, &mock, |_, _| {
            let log = injected(&mock);
            log.contains(&Injected::Key(0xE0, false)) && log.contains(&Injected::Key(0xE2, false))
        }));
        assert!(
            !injected(&mock)
                .iter()
                .any(|e| matches!(e, Injected::Key(0x29, _)))
        );

        // 5. 把对方屏幕拖到本机主屏上方（略有重叠）后松手：吸附到主屏上边，之后从主屏
        //    上边缘移出进入对方的主屏（编号 1）。
        core.drag(-1800.0, -790.0);
        assert!(core.drop_arrangement().is_some());
        let placed = core.arrangement().unwrap().placed_remote();
        let top = placed.iter().find(|s| s.id == 1).unwrap();
        assert_eq!((top.x, top.y + top.h), (0.0, 0.0));
        assert_eq!(core.on_input(mv(999.0, 8), &mock), CaptureVerdict::Pass);
        assert!(!core.remote_active(), "右侧已经没有对方屏幕");
        assert_eq!(
            core.on_input(mv_xy(500.0, 0.0, 0, -8), &mock),
            CaptureVerdict::Swallow
        );
        assert!(core.remote_active(), "应从上边缘进入对方");
        assert!(pump(&mut agent, &mut core, &mock, |_, _| injected(&mock)
            .iter()
            .any(|e| matches!(e, Injected::Abs(1, ..)))));

        // 6. 在对方按住 B，然后断开：对方必须收到 B 的松开。
        core.on_input(key(0x05, true), &mock);
        assert!(pump(&mut agent, &mut core, &mock, |_, _| injected(&mock)
            .contains(&Injected::Key(0x05, true))));
        core.disconnect(&mock);
        assert!(
            pump(&mut agent, &mut core, &mock, |a, _| a.conn.is_none()),
            "被控端应结束会话"
        );
        let log = injected(&mock);
        assert!(
            log.contains(&Injected::Key(0x05, false)),
            "B 没有被释放：{log:?}"
        );
        // 每个按下都有对应的松开。
        for e in &log {
            if let Injected::Key(u, true) = e {
                assert!(log.contains(&Injected::Key(*u, false)), "{u:#x} 未释放");
            }
        }
        agent.stop();
    }
}
