//! 工作台（设备中心）与分类设置页：
//!
//! - 顶部：紧急连接请求 / 当前键鼠会话（含屏幕排列与文件传输）优先展示；
//! - 状态总览：4 格可交互 KPI（本机 IP 一键复制、设备指纹一键复制、键鼠共享开关、互联网络状态）；
//! - 统一快速直连：输入 IP / 64 位指纹 / `user@host`，一键发起远程桌面、键鼠共享或 SSH；
//! - 设备中心：支持按「全部 / 本人设备 / 共享设备」筛选，每台设备卡片内置服务标签与一键多操作；
//! - 分类设置：拆分为「常规与共享」「账号与协作」「跨网中继」三组，与宿主设置标签栏自动合并。

use rf_personal::lan_addresses;
use rf_platform::{FormFactor, Permission, PermissionState, PlatformBackend};
use rf_plugin::{
    ActionId, Badge, DeviceKind, FieldId, ListRow, MetricCard, TabItem, Tile, Tone, ToolbarAction,
    View,
};

use crate::{
    ADDR, ALLOW, CANCEL_STOP_SHARE, CONFIRM_STOP_SHARE, CONNECT, CONNECT_DEVICE, COPY_LOCAL_FP,
    COPY_LOCAL_IP, DEFAULT_PORT, DENY, DISCONNECT, DROP_PEER, DeviceFilter, FILTER_ALL, FILTER_OWN,
    FILTER_SHARED, KvmPlugin, LAUNCH_DESKTOP_ADDR, LAUNCH_DESKTOP_DEVICE, LAUNCH_SSH_ADDR,
    LAUNCH_SSH_DEVICE, REVERIFY, RS_CYCLE_DWELL, RS_REFRESH, RS_RELAY_FIELD, RS_SAVE_RELAY,
    RS_TOGGLE_AUTO_ACCEPT, RS_TOGGLE_AUTOSTART, RS_TOGGLE_AUTOSTART_AGENT, RS_TOGGLE_CLIPBOARD,
    RS_TOGGLE_FILES, RS_TOGGLE_SWAP, RS_TOGGLE_VIEW_ONLY, SNAP_BOTTOM, SNAP_LEFT, SNAP_RIGHT,
    SNAP_TOP, SYNC_DEVICES, TOGGLE_KVM_LOCK, TOGGLE_REMOTE_SETTINGS, TOGGLE_SHARE_QUICK, platform,
};

/// 设置：允许其他设备连接本机。
pub(crate) const TOGGLE_SHARE: ActionId = ActionId("kvm-share");
/// 设置：跨系统互换 Command / Ctrl。
pub(crate) const TOGGLE_SWAP: ActionId = ActionId("kvm-swap-shortcut-keys");
/// 设置：切换键鼠越边防误触延时档位（120ms / 250ms / 0ms）。
pub(crate) const CYCLE_DWELL: ActionId = ActionId("kvm-cycle-dwell");
/// 设置：我的设备可以直接控制本机。
pub(crate) const TOGGLE_AUTO: ActionId = ActionId("kvm-auto-accept");
/// 设置：用账号识别我的设备。
pub(crate) const TOGGLE_ACCOUNT: ActionId = ActionId("kvm-account");

/// 设置：令牌输入框。
pub(crate) const TOKEN: FieldId = FieldId("kvm-token");
/// 设置：自建 Git 实例地址输入框。
pub(crate) const CUSTOM_GIT_URL: FieldId = FieldId("kvm-custom-git-url");
/// 设置：跨账号共享仓库（通过 Git 协作者权限互联）。
pub(crate) const SHARED_REPO: FieldId = FieldId("kvm-shared-repo");
pub(crate) const ADD_SHARED_REPO: ActionId = ActionId("kvm-shared-repo-add");
pub(crate) const REMOVE_SHARED_REPO: [ActionId; 8] = [
    ActionId("kvm-shared-repo-rm-0"),
    ActionId("kvm-shared-repo-rm-1"),
    ActionId("kvm-shared-repo-rm-2"),
    ActionId("kvm-shared-repo-rm-3"),
    ActionId("kvm-shared-repo-rm-4"),
    ActionId("kvm-shared-repo-rm-5"),
    ActionId("kvm-shared-repo-rm-6"),
    ActionId("kvm-shared-repo-rm-7"),
];
/// 设置：中继服务器地址与访问口令。
pub(crate) const RELAY_ADDR: FieldId = FieldId("kvm-relay-addr");
pub(crate) const RELAY_TOKEN: FieldId = FieldId("kvm-relay-token");
pub(crate) const SAVE_RELAY: ActionId = ActionId("kvm-relay-save");
/// 设置：用令牌登录 GitHub / Gitee / GitLab / 自建实例。
pub(crate) const USE_GITHUB: ActionId = ActionId("kvm-token-github");
pub(crate) const USE_GITEE: ActionId = ActionId("kvm-token-gitee");
pub(crate) const USE_GITLAB: ActionId = ActionId("kvm-token-gitlab");
pub(crate) const USE_CUSTOM_GITEA: ActionId = ActionId("kvm-token-custom-gitea");
pub(crate) const USE_CUSTOM_GITLAB: ActionId = ActionId("kvm-token-custom-gitlab");
/// 设置：不再使用某个账号。
pub(crate) const FORGET_GITHUB: ActionId = ActionId("kvm-forget-github");
pub(crate) const FORGET_GITEE: ActionId = ActionId("kvm-forget-gitee");
pub(crate) const FORGET_GITLAB: ActionId = ActionId("kvm-forget-gitlab");
pub(crate) const FORGET_CUSTOM: ActionId = ActionId("kvm-forget-custom");

/// 本机能否控制其他设备（需要全局捕获本机键鼠）。
pub(crate) fn can_control() -> bool {
    platform().info().capabilities.global_input_capture
}

/// 本机能否被其他设备控制（需要注入键鼠）。
pub(crate) fn can_share() -> bool {
    let c = platform().info().capabilities;
    c.inject_pointer && c.inject_keyboard
}

fn short_fp_display(hex: &str) -> String {
    let up = hex.to_ascii_uppercase();
    if up.len() >= 8 {
        format!("{}-{}", &up[..4], &up[4..8])
    } else {
        up
    }
}

impl KvmPlugin {
    /// 工作台主页。
    pub(crate) fn home(&self) -> View {
        let mut view = View::new();
        if let (None, Some(e)) = (&self.identity, &self.identity_error) {
            return view.notice(Tone::Negative, "无法读取本机身份", e.clone(), None, vec![]);
        }
        view = self.incoming_notice(view);
        let (mut view, connected) = self.outgoing(view);
        view = self.permission_notice(view);
        view = self.overview_metrics(view);
        if !connected && self.core.is_none() && self.connecting.is_none() {
            view = self.quick_connect(view);
        }
        view = self.devices(view);
        view
    }

    fn overview_metrics(&self, view: View) -> View {
        let ip = lan_addresses().into_iter().next().unwrap_or_default();
        let fp_hex = self
            .identity
            .as_ref()
            .map(|id| rf_personal::fingerprint_hex(id.fingerprint()));
        let fp_short = fp_hex
            .as_deref()
            .map(short_fp_display)
            .unwrap_or_else(|| "初始化中".to_owned());

        let sharing = self.agent.listening().is_some();
        let share_card = if !can_share() {
            MetricCard {
                label: "共享状态".to_owned(),
                value: "仅控制".to_owned(),
                detail: "本机系统不支持被控注入".to_owned(),
                tone: Tone::Neutral,
                action: None,
            }
        } else if sharing {
            MetricCard {
                label: "本机键鼠共享".to_owned(),
                value: "已开启".to_owned(),
                detail: if self.agent.relay_connected() {
                    "中继就绪 · 点击暂停".to_owned()
                } else {
                    "P2P / Git 兜底 · 点击暂停".to_owned()
                },
                tone: Tone::Positive,
                action: Some(TOGGLE_SHARE_QUICK),
            }
        } else {
            MetricCard {
                label: "本机键鼠共享".to_owned(),
                value: "已暂停".to_owned(),
                detail: "点击开启允许其他设备连接".to_owned(),
                tone: Tone::Warning,
                action: Some(TOGGLE_SHARE_QUICK),
            }
        };

        let peers = self.my_devices();
        let account_view = self.personal.as_ref().map(|p| p.view());
        let net_card = match account_view {
            Some(ref a) if !a.accounts.is_empty() => {
                let first = &a.accounts[0];
                let repo_hint = if a.shared_repos.is_empty() {
                    format!("{} · 点击同步", first.login)
                } else {
                    format!("{} · {} 个共享库 · 同步", first.login, a.shared_repos.len())
                };
                MetricCard {
                    label: format!("{} 互联", first.provider.label()),
                    value: if peers.is_empty() {
                        "已登录".to_owned()
                    } else {
                        format!("{} 台设备", peers.len())
                    },
                    detail: repo_hint,
                    tone: if peers.is_empty() {
                        Tone::Accent
                    } else {
                        Tone::Positive
                    },
                    action: Some(SYNC_DEVICES),
                }
            }
            Some(ref a) if a.enabled && !a.synced => MetricCard {
                label: "互联网络".to_owned(),
                value: "同步中…".to_owned(),
                detail: "正在读取 Git 账号设备目录".to_owned(),
                tone: Tone::Accent,
                action: None,
            },
            _ => MetricCard {
                label: "互联网络".to_owned(),
                value: "局域网直连".to_owned(),
                detail: "设置 → 账号与协作 可启用跨公网互联".to_owned(),
                tone: Tone::Neutral,
                action: None,
            },
        };

        view.metrics(vec![
            MetricCard {
                label: "本机地址".to_owned(),
                value: if ip.is_empty() {
                    "仅本地".to_owned()
                } else {
                    ip
                },
                detail: "点击复制本机局域网 IP".to_owned(),
                tone: Tone::Accent,
                action: Some(COPY_LOCAL_IP),
            },
            MetricCard {
                label: "本机设备码".to_owned(),
                value: fp_short,
                detail: "点击复制完整 64 位设备指纹".to_owned(),
                tone: Tone::Accent,
                action: Some(COPY_LOCAL_FP),
            },
            share_card,
            net_card,
        ])
    }

    /// 统一快速直连栏：支持 IP、设备短码/64 位指纹或 `user@host`，一键直达远程桌面 / KVM / SSH。
    fn quick_connect(&self, view: View) -> View {
        let port_hint = match self.agent.listening().map(|a| a.port()) {
            Some(p) if p != DEFAULT_PORT => format!("本机 KVM 端口 {p}"),
            _ => "直连 · P2P 打洞 · Git 兜底".to_owned(),
        };
        let mut actions = Vec::new();
        if can_control() {
            actions.push(ToolbarAction::new("键鼠共享 (KVM)", CONNECT));
        }
        actions.push(ToolbarAction::new("SSH 终端", LAUNCH_SSH_ADDR));
        if self
            .personal
            .as_ref()
            .is_some_and(|p| !p.view().accounts.is_empty())
        {
            actions.push(ToolbarAction::new("同步设备", SYNC_DEVICES));
        }

        view.section("快速直连")
            .field_button(
                ADDR,
                "",
                self.addr.clone(),
                "输入对方 IP（192.168.1.20）、设备短码 / 64 位指纹，或 user@host",
                "远程桌面",
                LAUNCH_DESKTOP_ADDR,
            )
            .toolbar(vec![Badge::new(port_hint, Tone::Neutral)], actions)
    }

    fn permission_notice(&self, view: View) -> View {
        let p = platform();
        if !can_control() && !can_share() {
            let detail = match rf_platform::device_profile().form {
                FormFactor::Headset => {
                    "头显系统不允许应用捕获或注入全局键鼠，仍可使用远程桌面与设备目录。"
                }
                FormFactor::Phone | FormFactor::Tablet => {
                    "手机和平板系统不允许应用捕获或注入全局键鼠，仍可使用远程桌面与设备目录。"
                }
                FormFactor::Computer => {
                    "当前图形会话不支持全局键鼠捕获或注入（Linux 需在 X11 会话并安装 libXtst）。"
                }
            };
            return view.notice(Tone::Neutral, "这台设备仅限查看模式", detail, None, vec![]);
        }
        if p.permission(Permission::Accessibility) != PermissionState::Granted {
            let detail = match rf_platform::Os::current() {
                rf_platform::Os::MacOs => {
                    "在 系统设置 → 隐私与安全性 → 辅助功能 中允许 RustFlows（或启动它的终端），然后重新打开。"
                }
                _ => "当前系统尚未授予全局键鼠控制权限，请检查系统权限设置后重试。",
            };
            return view.notice(Tone::Warning, "需要“辅助功能”权限以启用键鼠共享", detail, None, vec![]);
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
                    vec![(
                        if self.is_armed(DROP_PEER) {
                            "确认断开对方?"
                        } else {
                            "断开"
                        }
                        .to_owned(),
                        DROP_PEER,
                        false,
                    )],
                );
            }
        }
        if self.confirm_stop_share {
            let active_warn = if self.agent.conn.is_some() {
                "当前正有设备控制本机，暂停将立即中断连接！"
            } else {
                "暂停后其他设备将无法用键鼠控制本机，可在上方卡片或设置中重新开启。"
            };
            view = view.notice(
                Tone::Warning,
                "确认暂停本机键鼠共享？",
                active_warn,
                None,
                vec![
                    ("保持开启".to_owned(), CANCEL_STOP_SHARE, true),
                    ("确认暂停".to_owned(), CONFIRM_STOP_SHARE, false),
                ],
            );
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
                    c.is_locked(),
                    c.arrange_view(),
                    c.layout_error.clone(),
                    c.link().verification_code(),
                    c.link().peer_fingerprint(),
                    c.link().remote_addr().ip().to_string(),
                    c.link().path_kind().label(),
                    c.remote_settings.clone(),
                    c.remote_settings_relay.clone(),
                )
            })
        });
        let mut connected = false;
        match state {
            Some((
                true,
                _,
                remote,
                locked,
                arrangement,
                layout_error,
                _,
                peer,
                ip,
                path,
                remote_settings,
                remote_relay,
            )) => {
                connected = true;
                let name = self
                    .personal
                    .as_ref()
                    .and_then(|p| p.same_account(peer))
                    .map_or(ip, |d| d.name);
                let now = if locked {
                    "已锁定在本机（暂停越边）"
                } else if remote {
                    "正在控制对方"
                } else {
                    "鼠标在这台电脑上"
                };
                let escape_hint = if rf_platform::Os::current().is_apple() {
                    "Control+Option+Esc"
                } else {
                    "Ctrl+Alt+Esc"
                };
                view = view.toolbar(
                    vec![
                        Badge::new(
                            format!("{name} · {path}"),
                            if locked { Tone::Warning } else { Tone::Positive },
                        ),
                        Badge::new(now, if remote { Tone::Accent } else { Tone::Neutral }),
                    ],
                    vec![
                        ToolbarAction::new("放左侧", SNAP_LEFT),
                        ToolbarAction::new("放右侧", SNAP_RIGHT),
                        ToolbarAction::new("放上方", SNAP_TOP),
                        ToolbarAction::new("放下方", SNAP_BOTTOM),
                        ToolbarAction::new(
                            if locked { "恢复越边" } else { "锁定本机" },
                            TOGGLE_KVM_LOCK,
                        )
                        .with_active(locked),
                        ToolbarAction::new("远程设置", TOGGLE_REMOTE_SETTINGS)
                            .with_active(self.remote_settings_open),
                        ToolbarAction::danger(
                            if self.is_armed(DISCONNECT) {
                                "确认断开?"
                            } else {
                                "断开 KVM"
                            },
                            DISCONNECT,
                        ),
                    ],
                );
                if self.remote_settings_open {
                    view = self.remote_settings_panel(
                        view,
                        remote_settings.as_ref(),
                        &remote_relay,
                    );
                }
                view = self.transfers(view);
                match arrangement {
                    Some(mut a) => {
                        for s in &mut a.screens {
                            if s.group == 1 {
                                s.label = s.label.replacen("对方", &name, 1);
                            }
                        }
                        view = view
                            .section(format!("屏幕位置（按 {escape_hint} 随时回到本机）"))
                            .arrange(a);
                    }
                    None => view = view.text("正在获取对方的屏幕…"),
                }
                if let Some(e) = layout_error {
                    view = view.notice(Tone::Negative, e, "", None, vec![]);
                }
            }
            Some((false, true, .., code, peer, ip, _, _, _)) => {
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
        if let Some(m) = &self.ctl_message
            && self.agent.message.as_deref() != Some(m.as_str())
        {
            view = view.notice(Tone::Neutral, m.clone(), "", None, vec![]);
        }
        (view, connected)
    }

    fn remote_settings_panel(
        &self,
        mut view: View,
        snap: Option<&rf_session::RemoteSettingsSnapshot>,
        relay_draft: &str,
    ) -> View {
        view = view.section("远程设备设置（仅限同一 Git 账号且对方已授权）");
        let Some(snap) = snap else {
            return view.toolbar(
                vec![Badge::new("正在读取远端设备设置…", Tone::Accent)],
                vec![
                    ToolbarAction::new("重试读取", RS_REFRESH),
                    ToolbarAction::new("收起", TOGGLE_REMOTE_SETTINGS),
                ],
            );
        };
        view = view.toolbar(
            vec![Badge::new(
                format!("{} · {} {}", snap.device_name, snap.os_label, snap.version),
                if snap.writable {
                    Tone::Positive
                } else {
                    Tone::Warning
                },
            )],
            vec![
                ToolbarAction::new("刷新", RS_REFRESH),
                ToolbarAction::new("收起设置", TOGGLE_REMOTE_SETTINGS),
            ],
        );
        if !snap.writable {
            return view.notice(
                Tone::Warning,
                "当前无法修改该远端设备设置",
                snap.deny_reason.clone(),
                None,
                vec![("重新检测".to_owned(), RS_REFRESH, false)],
            );
        }
        view = view
            .toggle(
                "远端：连接时同步剪贴板",
                "修改后对后续新连接生效",
                snap.clipboard,
                RS_TOGGLE_CLIPBOARD,
            )
            .toggle(
                "远端：允许接收文件与远端文件浏览",
                "关闭后不再授予文件收发权限",
                snap.receive_files,
                RS_TOGGLE_FILES,
            )
            .toggle(
                "远端：Mac 与 Windows/Linux 互换 ⌘ 和 Ctrl",
                "跨系统快捷键自动映射",
                snap.swap_shortcut_keys,
                RS_TOGGLE_SWAP,
            )
            .toggle(
                "远端：远程桌面新连接默认开启只读保护",
                "防止误点远端窗口，需手动解锁后才转发键鼠",
                snap.default_view_only,
                RS_TOGGLE_VIEW_ONLY,
            );
        if let Some(auto_acc) = snap.auto_accept {
            view = view.toggle(
                "远端：同账号本人设备免确认直连",
                "关闭后同账号设备连接时也需要在对方屏幕点击允许",
                auto_acc,
                RS_TOGGLE_AUTO_ACCEPT,
            );
        }
        if snap.autostart_supported {
            view = view.toggle(
                "远端：开机自动启动 RustFlows",
                "确保远端重启后依然可以随时恢复连接",
                snap.autostart_enabled,
                RS_TOGGLE_AUTOSTART,
            );
            if snap.autostart_enabled {
                view = view.toggle(
                    "远端：开机仅静默启动后台被控端",
                    "以 rustflows agent 模式无界面后台常驻",
                    snap.autostart_agent,
                    RS_TOGGLE_AUTOSTART_AGENT,
                );
            }
        }
        let dwell_label = match snap.kvm_edge_dwell_ms {
            0 => "即时（0ms）",
            1..=160 => "推荐防误触（120ms）",
            _ => "强防误触（250ms）",
        };
        view.toolbar(
            vec![Badge::new(
                format!("远端 KVM 越边防误触：{dwell_label}"),
                Tone::Neutral,
            )],
            vec![ToolbarAction::new("切换防误触档位", RS_CYCLE_DWELL)],
        )
        .field_button_secondary(
            RS_RELAY_FIELD,
            "远端跨网中继服务器地址（留空则走 P2P / Git 兜底；访问口令仅在目标本机保存）",
            relay_draft.to_owned(),
            "例如 relay.example.com:47800",
            "保存远端中继",
            RS_SAVE_RELAY,
        )
    }

    fn is_shared_device(&self, fingerprint: &str) -> bool {
        self.personal.as_ref().is_some_and(|p| {
            rf_link::Fingerprint::parse(fingerprint)
                .ok()
                .and_then(|fp| p.shared_peer(fp))
                .is_some()
        })
    }

    /// 我的设备：本机与同一账号/共享仓库的其他设备。
    fn devices(&self, mut view: View) -> View {
        let all_peers = self.my_devices();
        let own_count = all_peers
            .iter()
            .filter(|d| !self.is_shared_device(&d.fingerprint))
            .count();
        let shared_count = all_peers.len().saturating_sub(own_count);

        view = view.section("我的设备");
        if shared_count > 0 {
            view = view.tabs(vec![
                TabItem {
                    label: format!("全部 ({})", all_peers.len()),
                    active: self.device_filter == DeviceFilter::All,
                    action: FILTER_ALL,
                    badge: None,
                    close: None,
                },
                TabItem {
                    label: format!("本人设备 ({own_count})"),
                    active: self.device_filter == DeviceFilter::Own,
                    action: FILTER_OWN,
                    badge: None,
                    close: None,
                },
                TabItem {
                    label: format!("共享设备 ({shared_count})"),
                    active: self.device_filter == DeviceFilter::Shared,
                    action: FILTER_SHARED,
                    badge: None,
                    close: None,
                },
            ]);
        }

        let ip = lan_addresses().into_iter().next().unwrap_or_default();
        let sharing = self.agent.listening().is_some();
        let me = self.personal.as_ref().map(|p| p.me());
        let profile = rf_platform::device_profile();
        let mut tiles = Vec::new();

        // 仅在尚未发现任何远端设备时显示本机状态卡，避免把“本机”伪装成可连接设备卡片干扰视线。
        if all_peers.is_empty() && self.device_filter != DeviceFilter::Shared {
            let mut local_chips = Vec::new();
            if can_share() {
                local_chips.push(if sharing {
                    Badge::new("KVM 就绪", Tone::Positive)
                } else {
                    Badge::new("KVM 暂停", Tone::Warning)
                });
            }
            if let Some(a) = self.agent.listening() {
                local_chips.push(Badge::new(format!("端口 {}", a.port()), Tone::Neutral));
            }
            if self.agent.relay_connected() {
                local_chips.push(Badge::new("中继就绪", Tone::Positive));
            } else {
                local_chips.push(Badge::new("P2P + Git", Tone::Neutral));
            }
            // 本机卡片不放置破坏性的大蓝色“暂停被控”按钮，避免误点把本机锁死在外面；
            // 仅在暂停状态下提供安全的单键“开启被控”，正常运行中改在顶部卡片二次确认或设置页关闭。
            let local_action = if can_share() && !sharing {
                Some(("开启被控".to_owned(), TOGGLE_SHARE_QUICK))
            } else {
                None
            };
            let local_secondary = if self
                .personal
                .as_ref()
                .is_some_and(|p| !p.view().accounts.is_empty())
            {
                vec![("同步设备目录".to_owned(), SYNC_DEVICES)]
            } else {
                Vec::new()
            };
            tiles.push(Tile {
                kind: match profile.form {
                    FormFactor::Headset => DeviceKind::Headset,
                    FormFactor::Phone => DeviceKind::Phone,
                    FormFactor::Tablet => DeviceKind::Tablet,
                    FormFactor::Computer => DeviceKind::guess(&profile.os_label),
                },
                title: me
                    .as_ref()
                    .map_or_else(|| "这台电脑".to_owned(), |m| m.name.clone()),
                detail: if ip.is_empty() {
                    profile.os_label.clone()
                } else {
                    format!("{} · {ip}", profile.os_label)
                },
                online: Some(true),
                badge: Some(Badge::new("本机", Tone::Accent)),
                chips: local_chips,
                action: local_action,
                secondary_actions: local_secondary,
                highlight: false,
            });
        }

        let connected_to = self
            .core
            .as_ref()
            .and_then(|c| c.lock().ok().map(|c| c.link().peer_fingerprint()))
            .map(rf_personal::fingerprint_hex);

        for (i, d) in all_peers.iter().enumerate() {
            let is_shared = self.is_shared_device(&d.fingerprint);
            match self.device_filter {
                DeviceFilter::All => {}
                DeviceFilter::Own if is_shared => continue,
                DeviceFilter::Shared if !is_shared => continue,
                _ => {}
            }
            let has_desktop = d.services.contains_key("desktop");
            let has_kvm = d.services.contains_key("kvm");
            let has_ssh =
                d.services.contains_key("terminal") || d.services.contains_key("ssh");
            let online = if has_kvm {
                self.prober.online(&d.fingerprint)
            } else {
                None
            };
            let addr = rf_personal::preferred_peer_addr(&d.addrs).unwrap_or_default();
            let this = connected_to.as_deref() == Some(d.fingerprint.as_str());

            let mut chips = Vec::new();
            if has_desktop {
                chips.push(Badge::new("远程桌面", Tone::Accent));
            }
            if has_kvm {
                chips.push(Badge::new("键鼠", Tone::Positive));
            }
            if has_ssh {
                chips.push(Badge::new("SSH", Tone::Neutral));
            }
            if d.relay.is_some() {
                chips.push(Badge::new("中继", Tone::Neutral));
            } else {
                chips.push(Badge::new("P2P/Git", Tone::Neutral));
            }

            let can_kvm_now =
                has_kvm && can_control() && self.core.is_none() && self.connecting.is_none();
            let (action, secondary_actions) = if this {
                let mut sec = Vec::new();
                if has_desktop {
                    sec.push(("远程桌面".to_owned(), LAUNCH_DESKTOP_DEVICE[i]));
                }
                (Some(("断开 KVM".to_owned(), DISCONNECT)), sec)
            } else if has_desktop {
                let mut sec = Vec::new();
                if can_kvm_now {
                    sec.push(("键鼠".to_owned(), CONNECT_DEVICE[i]));
                }
                sec.push(("SSH".to_owned(), LAUNCH_SSH_DEVICE[i]));
                (
                    Some(("远程桌面".to_owned(), LAUNCH_DESKTOP_DEVICE[i])),
                    sec,
                )
            } else if can_kvm_now {
                (
                    Some(("键鼠共享".to_owned(), CONNECT_DEVICE[i])),
                    vec![("SSH".to_owned(), LAUNCH_SSH_DEVICE[i])],
                )
            } else {
                (Some(("SSH 终端".to_owned(), LAUNCH_SSH_DEVICE[i])), Vec::new())
            };

            let badge = if this {
                Some(Badge::new("KVM 已连接", Tone::Positive))
            } else if is_shared {
                Some(Badge::new("共享设备", Tone::Warning))
            } else {
                Some(Badge::new("本人设备", Tone::Accent))
            };
            tiles.push(Tile {
                kind: DeviceKind::guess(&d.os),
                title: d.name.clone(),
                detail: if addr.is_empty() {
                    format!("{} · {}", d.os, short_fp_display(&d.fingerprint))
                } else {
                    format!("{} · {addr}", d.os)
                },
                online: if this { Some(true) } else { online },
                badge,
                chips,
                action,
                secondary_actions,
                highlight: this,
            });
        }

        if tiles.is_empty() && self.device_filter == DeviceFilter::Shared {
            view = view.empty(
                "暂无跨账号共享设备",
                "在「设置 → 账号与协作」添加任意私有 Git 共享仓库（如 alice/rustflows-team），协作者设备将自动出现在这里。",
                None,
            );
        } else {
            view = view.tiles(tiles);
        }

        let account = self.personal.as_ref().map(|p| p.view());
        match account {
            Some(a) if a.enabled && a.accounts.is_empty() && a.synced => {
                view = view.notice(
                    Tone::Neutral,
                    "登录 Git 账号即可免服务器跨公网互联",
                    "在本机用 git / gh 登录 GitHub / Gitee / GitLab，或前往「设置 → 账号与协作」粘贴令牌；同账号设备自动发现，加入共享仓库即可跨账号互联。",
                    None,
                    vec![],
                );
            }
            Some(a) if a.enabled && !a.accounts.is_empty() && all_peers.is_empty() => {
                view = view.notice(
                    Tone::Neutral,
                    "还没有发现其他在线设备",
                    "在另一台电脑登录同一个 Git 账号（或在「设置 → 账号与协作」加入共享仓库）后自动显示，支持直连 / P2P 打洞 / Git 兜底。",
                    None,
                    vec![],
                );
            }
            Some(a) if a.enabled && a.accounts.is_empty() => {
                view = view.text("正在识别你的其他设备…");
            }
            _ => {}
        }
        view
    }

    /// 分类设置页：拆分为「常规与共享」「账号与协作」「跨网中继」三组，供宿主顶部标签栏展示。
    pub(crate) fn settings_sections_view(&self) -> Vec<(String, View)> {
        let mut sections = Vec::new();

        // 1. 常规与共享（与远程桌面的「常规与共享」自动合并）
        let sharing = self.agent.listening().is_some();
        let prefs = rf_session::Prefs::load(&rf_session::prefs_path(&self.data_dir));
        let mut general = View::new();
        if can_share() {
            general = general.toggle(
                "允许其他设备用键鼠控制这台电脑",
                "你的设备直接连接；其他设备需要你在这里同意",
                sharing,
                TOGGLE_SHARE,
            );
        }
        let dwell_label = match prefs.kvm_edge_dwell_ms {
            0 => "即时切换（0ms）",
            1..=160 => "推荐防误触（120ms）",
            _ => "强防误触（250ms）",
        };
        general = general
            .toggle(
                "在 Mac 与 Windows、Linux 之间互换 ⌘ 和 Ctrl",
                "控制另一种系统时，按 ⌘C 就是对方的 Ctrl+C，反之亦然",
                prefs.swap_shortcut_keys,
                TOGGLE_SWAP,
            )
            .toolbar(
                vec![Badge::new(
                    format!("键鼠越边防误触延时：{dwell_label}"),
                    Tone::Accent,
                )],
                vec![ToolbarAction::new("切换防误触档位", CYCLE_DWELL)],
            );
        sections.push(("常规与共享".to_owned(), general));

        // 2. 账号与协作（Git 账号 + 跨账号共享仓库）
        if let Some(personal) = &self.personal {
            let v = personal.view();
            let mut account = View::new().toggle(
                "用 Git 账号识别我的设备（GitHub / Gitee / GitLab / Gitea）",
                "设备目录保存在私有仓库 rustflows-account 中，同时支持零服务器 STUN P2P 打洞与 Git 密文兜底",
                v.enabled,
                TOGGLE_ACCOUNT,
            );
            if v.enabled {
                if !v.accounts.is_empty() {
                    account = account.toggle(
                        "我的设备可以直接控制这台电脑",
                        "同一账号下的本人设备免验证码直连；共享仓库设备默认仍需本机同意",
                        v.auto_accept,
                        TOGGLE_AUTO,
                    );
                    let account_rows: Vec<ListRow> = v
                        .accounts
                        .iter()
                        .map(|a| {
                            let how = if a.from_git {
                                "本机 git / CLI 登录"
                            } else {
                                "个人访问令牌"
                            };
                            let (label, forget_act) = if let Some(h) = &a.host {
                                (format!("{} ({h})", a.provider.label()), FORGET_CUSTOM)
                            } else {
                                let act = match a.provider {
                                    rf_personal::AccountProvider::GitHub => FORGET_GITHUB,
                                    rf_personal::AccountProvider::Gitee => FORGET_GITEE,
                                    rf_personal::AccountProvider::GitLab => FORGET_GITLAB,
                                    rf_personal::AccountProvider::Gitea => FORGET_CUSTOM,
                                };
                                (a.provider.label().to_owned(), act)
                            };
                            ListRow {
                                title: format!("{} · {label}", a.login),
                                detail: how.to_owned(),
                                badge: Some(Badge::new("已连接", Tone::Positive)),
                                actions: vec![(
                                    if self.is_armed(forget_act) {
                                        "确认退出?"
                                    } else {
                                        "退出"
                                    }
                                    .to_owned(),
                                    forget_act,
                                    false,
                                )],
                            }
                        })
                        .collect();
                    account = account.section("已登录账号").list_rows(account_rows);

                    account = account
                        .section("跨账号共享仓库（通过 Git 协作者权限互联）")
                        .text(
                            "把协作方加入同一个私有仓库（如 alice/rustflows-team）即可跨账号发现、P2P 打洞与 Git 兜底互联；移出仓库协作者即撤销访问。",
                        )
                        .field_button(
                            SHARED_REPO,
                            "添加共享仓库",
                            self.shared_repo.clone(),
                            "例如 alice/rustflows-team 或 gitee:alice/team",
                            "添加",
                            ADD_SHARED_REPO,
                        );
                    if !v.shared_repos.is_empty() {
                        let repo_rows: Vec<ListRow> = v
                            .shared_repos
                            .iter()
                            .take(REMOVE_SHARED_REPO.len())
                            .enumerate()
                            .map(|(i, sr)| {
                                let title = if sr.account_key.is_empty() {
                                    format!("{}/{}", sr.owner, sr.repo)
                                } else {
                                    format!("{}:{}/{}", sr.account_key, sr.owner, sr.repo)
                                };
                                ListRow {
                                    title,
                                    detail: "私有仓库协作者互联 · 端到端加密".to_owned(),
                                    badge: Some(Badge::new("已加入", Tone::Accent)),
                                    actions: vec![(
                                        if self.is_armed(REMOVE_SHARED_REPO[i]) {
                                            "确认移除?"
                                        } else {
                                            "移除"
                                        }
                                        .to_owned(),
                                        REMOVE_SHARED_REPO[i],
                                        false,
                                    )],
                                }
                            })
                            .collect();
                        account = account.list_rows(repo_rows);
                    }
                } else if v.synced {
                    account = account
                        .section("粘贴令牌登录")
                        .text(
                            "未检测到本机的 GitHub / Gitee / GitLab CLI 登录。可粘贴个人访问令牌（仅需仓库权限），或接入自建 Gitea / Forgejo / GitLab。",
                        )
                        .secret_field(
                            TOKEN,
                            "访问令牌",
                            self.token.clone(),
                            "粘贴个人访问令牌（仅保存在本机）",
                            None,
                        )
                        .toolbar(
                            vec![Badge::new("公有平台", Tone::Neutral)],
                            vec![
                                ToolbarAction::primary("登录 GitHub", USE_GITHUB),
                                ToolbarAction::new("登录 Gitee", USE_GITEE),
                                ToolbarAction::new("登录 GitLab", USE_GITLAB),
                            ],
                        )
                        .field(
                            CUSTOM_GIT_URL,
                            "自建 Git 实例地址（可选）",
                            self.custom_git_url.clone(),
                            "例如 https://git.example.com",
                            None,
                        )
                        .toolbar(
                            vec![Badge::new("自建实例", Tone::Neutral)],
                            vec![
                                ToolbarAction::new("接入 Gitea / Forgejo", USE_CUSTOM_GITEA),
                                ToolbarAction::new("接入自建 GitLab", USE_CUSTOM_GITLAB),
                            ],
                        );
                } else {
                    account = account.text("正在检测本机 Git 凭据…");
                }
                if let Some(e) = &v.error {
                    account = account.notice(
                        Tone::Negative,
                        "同步设备列表失败",
                        e.clone(),
                        None,
                        vec![],
                    );
                }
            }
            sections.push(("账号与协作".to_owned(), account));
        }

        // 3. 跨网中继（可选）
        let mut relay = View::new();
        if self.agent.relay_connected() {
            relay = relay.summary(
                Badge::new("中继已就绪", Tone::Positive),
                "局域网 / IPv6 与 P2P 打洞不可用时自动走端到端加密中继",
            );
        } else {
            relay = relay.summary(
                Badge::new("零服务器模式", Tone::Accent),
                "留空即可自动走 局域网/IPv6 直连 → STUN UDP P2P 打洞 → Git Issue 密文通道兜底",
            );
        }
        relay = relay
            .section("自建盲中继服务器（可选）")
            .field(
                RELAY_ADDR,
                "中继服务器地址",
                self.relay_addr.clone(),
                "例如 relay.example.com:47800（留空则仅使用 P2P / Git 兜底）",
                Some(SAVE_RELAY),
            )
            .secret_field(
                RELAY_TOKEN,
                "访问口令（可选）",
                self.relay_token.clone(),
                "与 rustflows server --token 一致，仅保存在本机",
                Some(SAVE_RELAY),
            )
            .button("保存中继设置", SAVE_RELAY, true);
        sections.push(("跨网中继".to_owned(), relay));

        sections
    }
}
