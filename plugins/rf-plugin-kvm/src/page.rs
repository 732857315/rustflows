//! 设备页与设置：以设备为中心，说明文字尽量少。
//!
//! - 顶部是需要处理或正在进行的事（连接请求、正在控制、等待同意、错误），用通知卡片；
//! - 控制对方时显示屏幕排列；
//! - “我的设备”以卡片网格列出本机和同一账号的其他设备，一键控制；
//! - 账号之外的设备只需输入 IP。

use rf_personal::lan_addresses;
use rf_platform::{FormFactor, Permission, PermissionState, PlatformBackend};
use rf_plugin::{ActionId, Badge, DeviceKind, FieldId, Tile, Tone, View};

use crate::{
    ADDR, ALLOW, CONNECT, CONNECT_DEVICE, DEFAULT_PORT, DENY, DISCONNECT, DROP_PEER, KvmPlugin,
    REVERIFY, platform,
};

/// 设置：允许其他设备连接本机。
pub(crate) const TOGGLE_SHARE: ActionId = ActionId("kvm-share");
/// 设置：我的设备可以直接控制本机。
pub(crate) const TOGGLE_SWAP: ActionId = ActionId("kvm-swap-shortcut-keys");
pub(crate) const TOGGLE_AUTO: ActionId = ActionId("kvm-auto-accept");
/// 设置：用账号识别我的设备。
pub(crate) const TOGGLE_ACCOUNT: ActionId = ActionId("kvm-account");

/// 设置：令牌输入框。
pub(crate) const TOKEN: FieldId = FieldId("kvm-token");
/// 设置：用令牌登录 GitHub / Gitee。
pub(crate) const USE_GITHUB: ActionId = ActionId("kvm-token-github");
/// 设置：用令牌登录 Gitee。
pub(crate) const USE_GITEE: ActionId = ActionId("kvm-token-gitee");
/// 设置：不再使用 GitHub / Gitee 账号。
pub(crate) const FORGET_GITHUB: ActionId = ActionId("kvm-forget-github");
/// 设置：不再使用 Gitee 账号。
pub(crate) const FORGET_GITEE: ActionId = ActionId("kvm-forget-gitee");

/// 本机能否控制其他设备（需要全局捕获本机键鼠）。
pub(crate) fn can_control() -> bool {
    platform().info().capabilities.global_input_capture
}

/// 本机能否被其他设备控制（需要注入键鼠）。
pub(crate) fn can_share() -> bool {
    let c = platform().info().capabilities;
    c.inject_pointer && c.inject_keyboard
}

impl KvmPlugin {
    /// 设备页。
    pub(crate) fn home(&self) -> View {
        let mut view = View::new();
        if let (None, Some(e)) = (&self.identity, &self.identity_error) {
            return view.notice(Tone::Negative, "无法读取本机身份", e.clone(), None, vec![]);
        }
        view = self.permission_notice(view);
        view = self.incoming_notice(view);
        let (view, connected) = self.outgoing(view);
        let mut view = self.devices(view);
        if !connected && can_control() && self.core.is_none() && self.connecting.is_none() {
            view = self.other_device(view);
        }
        view
    }

    fn permission_notice(&self, view: View) -> View {
        let p = platform();
        if !can_control() && !can_share() {
            let detail = match rf_platform::device_profile().form {
                FormFactor::Headset => {
                    "头显系统不允许应用捕获或注入全局键鼠。你可以在这里查看和管理自己的设备。"
                }
                FormFactor::Phone | FormFactor::Tablet => {
                    "手机和平板系统不允许应用捕获或注入全局键鼠。你可以在这里查看和管理自己的设备。"
                }
                FormFactor::Computer => "这个系统的键鼠捕获与注入尚未实现，目前支持 macOS 和 Windows。",
            };
            return view.notice(Tone::Neutral, "这台设备不能共享键鼠", detail, None, vec![]);
        }
        if p.permission(Permission::Accessibility) != PermissionState::Granted {
            let detail = match rf_platform::Os::current() {
                rf_platform::Os::MacOs => {
                    "在 系统设置 → 隐私与安全性 → 辅助功能 中允许 RustFlows（或启动它的终端），然后重新打开。"
                }
                _ => "当前系统尚未授予全局键鼠控制权限，请检查系统权限设置后重试。",
            };
            return view.notice(Tone::Negative, "需要“辅助功能”权限", detail, None, vec![]);
        }
        view
    }

    /// 其他设备连接本机：请求、正在被控制。
    fn incoming_notice(&self, mut view: View) -> View {
        if let Some(conn) = &self.agent.conn {
            if conn.prompt.is_some() {
                let known = if self.allowed.contains(conn.peer_fingerprint()) {
                    "之前允许过这台设备。"
                } else {
                    "这是一台新设备。"
                };
                view = view.notice(
                    Tone::Accent,
                    format!("{} 想控制这台电脑的键盘和鼠标", conn.remote()),
                    format!("{known}请确认对方屏幕上显示的是同一个验证码。"),
                    Some(conn.code()),
                    vec![
                        ("允许".to_owned(), ALLOW, true),
                        ("拒绝".to_owned(), DENY, false),
                    ],
                );
            } else if conn.active {
                let who = match &conn.trusted {
                    Some(name) => format!("你的设备「{name}」"),
                    None => conn.remote(),
                };
                view = view.notice(
                    Tone::Positive,
                    format!("{who} 正在控制这台电脑"),
                    format!("已接收 {} 个键鼠事件。", conn.injected),
                    None,
                    vec![("断开".to_owned(), DROP_PEER, false)],
                );
            }
        }
        if let Some(m) = &self.agent.message {
            view = view.notice(Tone::Neutral, m.clone(), "", None, vec![]);
        }
        if let Some(rx) = self.agent.conn.as_ref().and_then(|c| c.files.as_ref()) {
            for (name, got, total) in rx.progress() {
                let pct = (got * 100).checked_div(total).unwrap_or(100);
                view = view.summary(
                    Badge::new("接收中", Tone::Accent),
                    format!("{name} · {pct}%"),
                );
            }
        }
        if let Some(last) = self.received.last() {
            let name = last
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let more = if self.received.len() > 1 {
                format!(" 等 {} 个文件", self.received.len())
            } else {
                String::new()
            };
            view = view.summary(
                Badge::new("已收到", Tone::Positive),
                format!("{name}{more} · 保存在 下载/RustFlows"),
            );
        }
        view
    }

    /// 连接中发给对方的文件（最近 3 个）与提示。
    fn transfers(&self, mut view: View) -> View {
        let Some(core) = &self.core else {
            return view;
        };
        let Ok(c) = core.lock() else {
            return view;
        };
        if c.can_send_files() {
            view = view.text("把文件拖到窗口中即可发送给对方；两台电脑之间可以直接复制粘贴。");
        }
        let items: Vec<_> = c.outbox.items.iter().rev().take(3).collect();
        for o in items.into_iter().rev() {
            let (badge, text) = match (&o.result, o.error().as_ref()) {
                (Some(Ok(saved)), _) => (
                    Badge::new("已发送", Tone::Positive),
                    format!("{} → {saved}", o.name),
                ),
                (Some(Err(e)), _) | (None, Some(e)) => (
                    Badge::new("发送失败", Tone::Negative),
                    format!("{}：{e}", o.name),
                ),
                (None, None) => {
                    let pct = (o.sent() * 100).checked_div(o.size).unwrap_or(100);
                    (
                        Badge::new("发送中", Tone::Accent),
                        format!("{} · {pct}%", o.name),
                    )
                }
            };
            view = view.summary(badge, text);
        }
        view
    }

    /// 本机控制其他设备：等待同意、正在控制（含屏幕排列）、身份变化、错误。返回是否已连接。
    fn outgoing(&self, mut view: View) -> (View, bool) {
        let state = self.core.as_ref().and_then(|c| {
            c.lock().ok().map(|c| {
                (
                    c.active,
                    c.awaiting_consent,
                    c.remote_active(),
                    c.arrange_view(),
                    c.layout_error.clone(),
                    c.link().verification_code(),
                    c.link().peer_fingerprint(),
                    c.link().remote_addr().ip().to_string(),
                )
            })
        });
        let mut connected = false;
        match state {
            Some((true, _, remote, arrangement, layout_error, _, peer, ip)) => {
                connected = true;
                let name = self
                    .personal
                    .as_ref()
                    .and_then(|p| p.same_account(peer))
                    .map_or(ip, |d| d.name);
                let now = if remote {
                    "正在控制对方"
                } else {
                    "鼠标在这台电脑上"
                };
                let escape_hint = if rf_platform::Os::current().is_apple() {
                    "Control+Option+Esc"
                } else {
                    "Ctrl+Alt+Esc"
                };
                view = view.notice(
                    Tone::Positive,
                    format!("已连接 {name} · {now}"),
                    format!("把鼠标移出与对方屏幕相邻的边缘即可控制对方；按 {escape_hint} 立即回到这台电脑。"),
                    None,
                    vec![("断开".to_owned(), DISCONNECT, false)],
                );
                view = self.transfers(view);
                match arrangement {
                    Some(a) => {
                        view = view
                            .section("屏幕排列")
                            .arrange(a)
                            .text("拖动对方的屏幕到实际摆放的位置，松手后会贴到最近的屏幕边上。");
                    }
                    None => view = view.text("正在获取对方的屏幕…"),
                }
                if let Some(e) = layout_error {
                    view = view.notice(Tone::Negative, e, "", None, vec![]);
                }
            }
            Some((false, true, .., code, peer, ip)) => {
                let own = self.personal.as_ref().and_then(|p| p.same_account(peer));
                let (title, detail, code) = match own {
                    Some(d) => (format!("正在连接 {}", d.name), String::new(), None),
                    None => (
                        format!("等待 {ip} 同意"),
                        "对方屏幕上会显示同一个验证码，两边一致才说明连上的是对方的设备。"
                            .to_owned(),
                        Some(code),
                    ),
                };
                view = view.notice(
                    Tone::Accent,
                    title,
                    detail,
                    code,
                    vec![("取消".to_owned(), DISCONNECT, false)],
                );
            }
            Some(_) => {
                view = view.notice(
                    Tone::Accent,
                    "正在建立会话…",
                    "",
                    None,
                    vec![("取消".to_owned(), DISCONNECT, false)],
                );
            }
            None if self.connecting.is_some() => {
                view = view.notice(Tone::Accent, "正在连接…", "", None, vec![]);
            }
            None => {}
        }
        if let Some(addr) = &self.mismatch {
            view = view.notice(
                Tone::Negative,
                format!("{addr} 上的设备和上次不是同一台"),
                "如果对方重装过系统或换了设备，可以重新验证；否则可能有人在冒充对方。",
                None,
                vec![("重新验证".to_owned(), REVERIFY, false)],
            );
        }
        if let Some(m) = &self.ctl_message {
            view = view.notice(Tone::Neutral, m.clone(), "", None, vec![]);
        }
        (view, connected)
    }

    /// 我的设备：本机和同一账号的其他设备。
    fn devices(&self, view: View) -> View {
        let view = view.section("我的设备");
        let ip = lan_addresses().into_iter().next().unwrap_or_default();
        let sharing = self.agent.listening().is_some();
        let me = self.personal.as_ref().map(|p| p.me());
        let profile = rf_platform::device_profile();
        let mut tiles = vec![Tile {
            kind: match profile.form {
                FormFactor::Headset => DeviceKind::Headset,
                FormFactor::Phone => DeviceKind::Phone,
                FormFactor::Tablet => DeviceKind::Tablet,
                FormFactor::Computer => DeviceKind::guess(&profile.os_label),
            },
            title: me
                .as_ref()
                .map_or_else(|| "这台电脑".to_owned(), |m| m.name.clone()),
            detail: match (ip.is_empty(), sharing) {
                (true, true) => "允许连接".to_owned(),
                (true, false) => "不允许连接".to_owned(),
                (false, true) => format!("{ip} · 允许连接"),
                (false, false) => format!("{ip} · 不允许连接"),
            },
            online: None,
            badge: Some(Badge::new("这台电脑", Tone::Accent)),
            action: None,
            highlight: false,
        }];
        let connected_to = self
            .core
            .as_ref()
            .and_then(|c| c.lock().ok().map(|c| c.link().peer_fingerprint()))
            .map(rf_personal::fingerprint_hex);
        for (i, d) in self.my_devices().iter().enumerate() {
            let shares = d.services.contains_key("kvm");
            let online = if shares {
                self.prober.online(&d.fingerprint)
            } else {
                Some(false)
            };
            let addr = d.addrs.first().cloned().unwrap_or_default();
            let this = connected_to.as_deref() == Some(d.fingerprint.as_str());
            let action = if this {
                Some(("断开".to_owned(), DISCONNECT))
            } else if shares && can_control() && self.core.is_none() && self.connecting.is_none() {
                Some(("控制".to_owned(), CONNECT_DEVICE[i]))
            } else {
                None
            };
            tiles.push(Tile {
                kind: DeviceKind::guess(&d.os),
                title: d.name.clone(),
                detail: if addr.is_empty() {
                    d.os.clone()
                } else {
                    format!("{} · {addr}", d.os)
                },
                online: if this { None } else { online },
                badge: this.then(|| Badge::new("已连接", Tone::Positive)),
                action,
                highlight: this,
            });
        }
        let mut view = view.tiles(tiles);
        let account = self.personal.as_ref().map(|p| p.view());
        match account {
            Some(a) if a.enabled && a.accounts.is_empty() && a.synced => {
                view = view.text(
                    "在这台电脑上用 git 或 gh 登录 GitHub / Gitee 后，同一账号的设备会自动出现在这里，可以直接控制。",
                );
            }
            Some(a) if a.enabled && a.accounts.is_empty() => {
                view = view.text("正在识别你的其他设备…");
            }
            _ => {}
        }
        view
    }

    /// 账号之外的设备：输入 IP 连接。
    fn other_device(&self, view: View) -> View {
        let port = match self.agent.listening().map(|a| a.port()) {
            Some(p) if p != DEFAULT_PORT => format!("（本机端口 {p}）"),
            _ => String::new(),
        };
        view.section("连接其他设备")
            .field_button(
                ADDR,
                "",
                self.addr.clone(),
                "对方的 IP，例如 192.168.1.20",
                "连接",
                CONNECT,
            )
            .text(format!(
                "第一次连接时两边会显示同一个验证码，之后自动识别这台设备。{port}"
            ))
    }

    /// 设置页中的一节。
    pub(crate) fn settings_section(&self) -> (String, View) {
        let sharing = self.agent.listening().is_some();
        let mut view = View::new();
        if can_share() {
            view = view.toggle(
                "允许其他设备用键鼠控制这台电脑",
                "你的设备直接连接；其他设备需要你在这里同意",
                sharing,
                TOGGLE_SHARE,
            );
        }
        let prefs = rf_session::Prefs::load(&rf_session::prefs_path(&self.data_dir));
        view = view.toggle(
            "在 Mac 与 Windows、Linux 之间互换 ⌘ 和 Ctrl",
            "控制另一种系统时，按 ⌘C 就是对方的 Ctrl+C，反之亦然",
            prefs.swap_shortcut_keys,
            TOGGLE_SWAP,
        );
        let Some(personal) = &self.personal else {
            return ("键鼠共享".to_owned(), view);
        };
        let v = personal.view();
        if v.enabled && !v.accounts.is_empty() {
            view = view.toggle(
                "我的设备可以直接控制这台电脑",
                "不需要验证码，也不需要在这里同意",
                v.auto_accept,
                TOGGLE_AUTO,
            );
        }
        view = view.toggle(
            "用 GitHub / Gitee 账号识别我的设备",
            "设备列表保存在账号的私有仓库 rustflows-account 中",
            v.enabled,
            TOGGLE_ACCOUNT,
        );
        if v.enabled {
            for a in &v.accounts {
                let how = if a.from_git {
                    "使用这台电脑的 git 登录"
                } else {
                    "使用令牌"
                };
                view = view.summary(
                    Badge::new(a.provider.label(), Tone::Positive),
                    format!("{} · {how}", a.login),
                );
            }
            if v.accounts.is_empty() && v.synced {
                view = view
                    .text("没有检测到这台电脑上的 GitHub / Gitee 登录。没有 git 的设备可以用令牌登录（只需要仓库权限）。")
                    .secret_field(TOKEN, "令牌", self.token.clone(), "粘贴令牌", None)
                    .button("用 GitHub 令牌登录", USE_GITHUB, true)
                    .button("用 Gitee 令牌登录", USE_GITEE, false);
            }
            for a in &v.accounts {
                let action = match a.provider {
                    rf_personal::AccountProvider::GitHub => FORGET_GITHUB,
                    rf_personal::AccountProvider::Gitee => FORGET_GITEE,
                };
                view = view.button(
                    format!("这台电脑不再使用 {}", a.provider.label()),
                    action,
                    false,
                );
            }
            if let Some(e) = &v.error {
                view = view.notice(Tone::Negative, "同步设备列表失败", e.clone(), None, vec![]);
            }
        }
        ("设备与账号".to_owned(), view)
    }
}
