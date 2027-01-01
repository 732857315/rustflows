//! 工作台（设备中心）与分类设置页：
//!
//! - 顶部：紧急连接请求 / 当前键鼠会话（含屏幕排列与文件传输）优先展示；
//! - 状态总览：4 格可交互 KPI（本机 IP 一键复制、设备指纹一键复制、键鼠共享开关、互联网络状态）；
//! - 统一快速直连：输入 IP / 64 位指纹 / `user@host`，一键发起远程桌面、键鼠共享或 SSH；
//! - 设备中心：支持按「全部 / 本人设备 / 共享设备」筛选，每台设备卡片内置服务标签与一键多操作；
//! - 分类设置：拆分为「常规」「键位」「协同」「账号」「网络」五组，与宿主设置标签栏自动合并排序。

use rf_platform::{FormFactor, Os, PlatformBackend};
use rf_plugin::{
    ActionId, ArrangeScreen, ArrangeView, Badge, DeviceKind, FieldId, Item, ListRow,
    SHOW_SOFT_KEYBOARD, TabItem, Tile, Tone, ToolbarAction, VideoAdjust, View,
};
use rf_session::{CapsLockMode, KeymapProfile, LocalKeyStyle};

use crate::{
    ADDR, ALLOW, CANCEL_RECONNECT, CANCEL_STOP_SHARE, CLEAR_SEARCH, CONFIRM_STOP_SHARE, CONNECT,
    CONNECT_DEVICE, COPY_LOCAL_FP, COPY_LOCAL_IP, CYCLE_SCALE, DEFAULT_PORT, DENY, DEVICE_SEARCH,
    DISCONNECT, DISCONNECT_PEER, DROP_PEER, DeviceFilter, FILTER_ALL, FILTER_ONLINE, FILTER_OWN,
    FILTER_SHARED, KVM_PAGE_NEXT, KVM_PAGE_PREV, KvmPlugin, LAUNCH_DESKTOP_ADDR,
    LAUNCH_DESKTOP_DEVICE, LAUNCH_SSH_ADDR, LAUNCH_SSH_DEVICE, MAX_KVM_PEERS, OPEN_AX_SETTINGS,
    OPEN_KEYMAP_PAGE, OPEN_KVM_PAGE, OPEN_UPDATE_PAGE, PAGE_NEXT, PAGE_PREV, PAGE_SIZE,
    RECONNECT_MAX_ATTEMPTS, RETRY_RECONNECT_NOW, REVERIFY, RS_CYCLE_DWELL, RS_REFRESH,
    RS_RELAY_FIELD, RS_SAVE_RELAY, RS_TOGGLE_AUTO_ACCEPT, RS_TOGGLE_AUTOSTART,
    RS_TOGGLE_AUTOSTART_AGENT, RS_TOGGLE_CLIPBOARD, RS_TOGGLE_FILES, RS_TOGGLE_PRIVACY_DEFAULT,
    RS_TOGGLE_SLEEP_ON_END, RS_TOGGLE_SWAP, RS_TOGGLE_VIEW_ONLY, SELECT_PEER, SEND_RIGHT_CLICK,
    SNAP_BOTTOM, SNAP_LEFT, SNAP_RIGHT, SNAP_TOP, SYNC_DEVICES, TOGGLE_KVM_LOCK,
    TOGGLE_PRIVACY_SCREEN, TOGGLE_REMOTE_SCREEN, TOGGLE_REMOTE_SETTINGS, TOGGLE_SHARE_QUICK,
    TOGGLE_SLEEP_ON_DISCONNECT, TOGGLE_TOUCHPAD_MODE, TOGGLE_VIEW_MODE, platform,
};

/// 设置：允许其他设备连接本机。
pub(crate) const TOGGLE_SHARE: ActionId = ActionId("kvm-share");
/// 设置：跨系统互换 Command / Ctrl（兼容旧动作）。
pub(crate) const TOGGLE_SWAP: ActionId = ActionId("kvm-swap-shortcut-keys");
/// 设置：统一键位方案与精细修饰键映射。
pub(crate) const KM_PROFILE_AUTO: ActionId = ActionId("kvm-km-auto");
pub(crate) const KM_PROFILE_MAC: ActionId = ActionId("kvm-km-mac");
pub(crate) const KM_PROFILE_WIN: ActionId = ActionId("kvm-km-win");
pub(crate) const KM_PROFILE_NATIVE: ActionId = ActionId("kvm-km-native");
pub(crate) const KM_SWAP_ALT_GUI: ActionId = ActionId("kvm-km-alt-gui");
pub(crate) const KM_INVERT_WHEEL: ActionId = ActionId("kvm-km-wheel");
pub(crate) const KM_CAPS_NATIVE: ActionId = ActionId("kvm-km-caps-native");
pub(crate) const KM_CAPS_CTRL: ActionId = ActionId("kvm-km-caps-ctrl");
pub(crate) const KM_CAPS_ESC: ActionId = ActionId("kvm-km-caps-esc");
pub(crate) const KM_LOCAL_NATIVE: ActionId = ActionId("kvm-km-local-native");
pub(crate) const KM_LOCAL_WIN: ActionId = ActionId("kvm-km-local-win");
pub(crate) const KM_LOCAL_MAC_ALT: ActionId = ActionId("kvm-km-local-mac-alt");
pub(crate) const KM_LOCAL_MAC_GUI: ActionId = ActionId("kvm-km-local-mac-gui");
pub(crate) const KM_LOCAL_EXTRAS: ActionId = ActionId("kvm-km-local-extras");
/// 设置：切换键鼠越边防误触延时档位（120ms / 250ms / 0ms）。
pub(crate) const CYCLE_DWELL: ActionId = ActionId("kvm-cycle-dwell");
/// 设置：我的设备可以直接控制本机。
pub(crate) const TOGGLE_AUTO: ActionId = ActionId("kvm-auto-accept");
/// 设置：用账号识别我的设备。
pub(crate) const TOGGLE_ACCOUNT: ActionId = ActionId("kvm-account");

/// 设置：令牌输入框。
pub(crate) const TOKEN: FieldId = FieldId("kvm-token");
/// 设置：备份通道备注名输入框。
pub(crate) const BACKUP_LABEL: FieldId = FieldId("kvm-backup-label");
/// 设置：自建 Git 实例地址输入框。
pub(crate) const CUSTOM_GIT_URL: FieldId = FieldId("kvm-custom-git-url");
/// 设置：展开/收起「添加备用账号 / 备用平台」表单。
pub(crate) const TOGGLE_ADD_ACCOUNT: ActionId = ActionId("kvm-toggle-add-account");
/// 设置：按索引精准移除单个 Git 账号 / 备份通道（最多 16 个）。
pub(crate) const REMOVE_ACCOUNT: [ActionId; 16] = [
    ActionId("kvm-rm-account-0"),
    ActionId("kvm-rm-account-1"),
    ActionId("kvm-rm-account-2"),
    ActionId("kvm-rm-account-3"),
    ActionId("kvm-rm-account-4"),
    ActionId("kvm-rm-account-5"),
    ActionId("kvm-rm-account-6"),
    ActionId("kvm-rm-account-7"),
    ActionId("kvm-rm-account-8"),
    ActionId("kvm-rm-account-9"),
    ActionId("kvm-rm-account-10"),
    ActionId("kvm-rm-account-11"),
    ActionId("kvm-rm-account-12"),
    ActionId("kvm-rm-account-13"),
    ActionId("kvm-rm-account-14"),
    ActionId("kvm-rm-account-15"),
];
/// 设置：跨账号共享仓库（通过 Git 协作者权限互联）。
pub(crate) const SHARED_REPO: FieldId = FieldId("kvm-shared-repo");
pub(crate) const ADD_SHARED_REPO: ActionId = ActionId("kvm-shared-repo-add");
pub(crate) const REMOVE_SHARED_REPO: [ActionId; 16] = [
    ActionId("kvm-shared-repo-rm-0"),
    ActionId("kvm-shared-repo-rm-1"),
    ActionId("kvm-shared-repo-rm-2"),
    ActionId("kvm-shared-repo-rm-3"),
    ActionId("kvm-shared-repo-rm-4"),
    ActionId("kvm-shared-repo-rm-5"),
    ActionId("kvm-shared-repo-rm-6"),
    ActionId("kvm-shared-repo-rm-7"),
    ActionId("kvm-shared-repo-rm-8"),
    ActionId("kvm-shared-repo-rm-9"),
    ActionId("kvm-shared-repo-rm-10"),
    ActionId("kvm-shared-repo-rm-11"),
    ActionId("kvm-shared-repo-rm-12"),
    ActionId("kvm-shared-repo-rm-13"),
    ActionId("kvm-shared-repo-rm-14"),
    ActionId("kvm-shared-repo-rm-15"),
];
/// 设置：一键清理账号中的本机旧记录与同机重复旧记录。
pub(crate) const PRUNE_SHADOW_DEVICES: ActionId = ActionId("kvm-prune-shadow-devices");
/// 设置：从本人全部 Git 账号目录永久移除单台旧/退役设备记录。
pub(crate) const REMOVE_ACCOUNT_DEVICE: [ActionId; 32] = [
    ActionId("kvm-rm-dev-0"),
    ActionId("kvm-rm-dev-1"),
    ActionId("kvm-rm-dev-2"),
    ActionId("kvm-rm-dev-3"),
    ActionId("kvm-rm-dev-4"),
    ActionId("kvm-rm-dev-5"),
    ActionId("kvm-rm-dev-6"),
    ActionId("kvm-rm-dev-7"),
    ActionId("kvm-rm-dev-8"),
    ActionId("kvm-rm-dev-9"),
    ActionId("kvm-rm-dev-10"),
    ActionId("kvm-rm-dev-11"),
    ActionId("kvm-rm-dev-12"),
    ActionId("kvm-rm-dev-13"),
    ActionId("kvm-rm-dev-14"),
    ActionId("kvm-rm-dev-15"),
    ActionId("kvm-rm-dev-16"),
    ActionId("kvm-rm-dev-17"),
    ActionId("kvm-rm-dev-18"),
    ActionId("kvm-rm-dev-19"),
    ActionId("kvm-rm-dev-20"),
    ActionId("kvm-rm-dev-21"),
    ActionId("kvm-rm-dev-22"),
    ActionId("kvm-rm-dev-23"),
    ActionId("kvm-rm-dev-24"),
    ActionId("kvm-rm-dev-25"),
    ActionId("kvm-rm-dev-26"),
    ActionId("kvm-rm-dev-27"),
    ActionId("kvm-rm-dev-28"),
    ActionId("kvm-rm-dev-29"),
    ActionId("kvm-rm-dev-30"),
    ActionId("kvm-rm-dev-31"),
];
/// 设置：设备身份、配对二维码与密钥轮换。
pub(crate) const TOGGLE_PAIR_QR: ActionId = ActionId("kvm-toggle-pair-qr");
pub(crate) const COPY_PAIR_URI: ActionId = ActionId("kvm-copy-pair-uri");
pub(crate) const ROTATE_IDENTITY: ActionId = ActionId("kvm-rotate-identity");
/// 设置：中继服务器地址与访问口令。
pub(crate) const RELAY_ADDR: FieldId = FieldId("kvm-relay-addr");
pub(crate) const RELAY_TOKEN: FieldId = FieldId("kvm-relay-token");
pub(crate) const SAVE_RELAY: ActionId = ActionId("kvm-relay-save");
/// 设置：添加 GitHub / Gitee / GitLab / Codeberg / 自建实例备份通道。
pub(crate) const USE_GITHUB: ActionId = ActionId("kvm-token-github");
pub(crate) const USE_GITEE: ActionId = ActionId("kvm-token-gitee");
pub(crate) const USE_GITLAB: ActionId = ActionId("kvm-token-gitlab");
pub(crate) const USE_CODEBERG: ActionId = ActionId("kvm-token-codeberg");
pub(crate) const USE_CUSTOM_GITEA: ActionId = ActionId("kvm-token-custom-gitea");
pub(crate) const USE_CUSTOM_GITLAB: ActionId = ActionId("kvm-token-custom-gitlab");
/// 一键浏览器登录各 Git 平台（自动打开预填权限页面或 GitHub 设备授权）。
pub(crate) const LOGIN_GITHUB: ActionId = ActionId("kvm-login-github");
pub(crate) const LOGIN_GITEE: ActionId = ActionId("kvm-login-gitee");
pub(crate) const LOGIN_GITLAB: ActionId = ActionId("kvm-login-gitlab");
pub(crate) const LOGIN_CODEBERG: ActionId = ActionId("kvm-login-codeberg");
pub(crate) const LOGIN_CUSTOM_GITEA: ActionId = ActionId("kvm-login-custom-gitea");
pub(crate) const LOGIN_CUSTOM_GITLAB: ActionId = ActionId("kvm-login-custom-gitlab");
pub(crate) const LOGIN_DETECT_LOCAL: ActionId = ActionId("kvm-login-detect-local");
pub(crate) const LOGIN_PASTE_CLIPBOARD: ActionId = ActionId("kvm-login-paste-clip");
pub(crate) const LOGIN_OPEN_BROWSER: ActionId = ActionId("kvm-login-open-browser");
pub(crate) const LOGIN_COPY_URL: ActionId = ActionId("kvm-login-copy-url");
pub(crate) const LOGIN_SWITCH_PAT: ActionId = ActionId("kvm-login-switch-pat");
pub(crate) const LOGIN_SUBMIT_TOKEN: ActionId = ActionId("kvm-login-submit-token");
pub(crate) const LOGIN_CANCEL: ActionId = ActionId("kvm-login-cancel");
pub(crate) const QUICK_LOGIN_TOKEN: FieldId = FieldId("kvm-quick-login-token");
/// 设置：兼容旧版退出动作。
pub(crate) const FORGET_GITHUB: ActionId = ActionId("kvm-forget-github");
pub(crate) const FORGET_GITEE: ActionId = ActionId("kvm-forget-gitee");
pub(crate) const FORGET_GITLAB: ActionId = ActionId("kvm-forget-gitlab");
pub(crate) const FORGET_CUSTOM: ActionId = ActionId("kvm-forget-custom");

/// 本机是否支持系统级全局键鼠捕获（桌面越边切换）。
pub(crate) fn can_global_capture() -> bool {
    platform().info().capabilities.global_input_capture
}

/// 本机能否作为控制端发起键鼠共享（桌面支持越边切换，手机 / 平板 / Meta Quest 支持无线触控板与手柄控制）。
pub(crate) fn can_control() -> bool {
    can_global_capture() || cfg!(any(target_os = "android", target_os = "ios"))
}

/// 本机能否被其他设备控制（需要注入键鼠）。
pub(crate) fn can_share() -> bool {
    let c = platform().info().capabilities;
    c.inject_pointer && c.inject_keyboard
}

/// 本机是否支持终端控制（桌面 OpenSSH 或移动端内置 SSH）。
fn can_ssh() -> bool {
    platform().info().capabilities.terminal
}

fn short_fp_display(hex: &str) -> String {
    let up = hex.to_ascii_uppercase();
    if up.len() >= 8 {
        format!("{}-{}", &up[..4], &up[4..8])
    } else {
        up
    }
}

fn format_scale_label(pct: u16) -> String {
    let mult = f64::from(pct.clamp(50, 200)) / 100.0;
    if pct.is_multiple_of(10) {
        format!("{mult:.1}×")
    } else {
        format!("{mult:.2}×")
    }
}

impl KvmPlugin {
    /// 设备主页（统一入口：精简本机状态条 + 快速直连 + 我的设备卡片）。
    pub(crate) fn home(&self) -> View {
        let mut view = View::new();
        if let (None, Some(e)) = (&self.identity, &self.identity_error) {
            return view.notice(Tone::Negative, "无法读取本机身份", e.clone(), None, vec![]);
        }
        view = self.incoming_notice(view);
        view = self.active_kvm_banner(view);
        if let Some((tag, detail)) = self.bus.update_available() {
            view = view.notice(
                Tone::Accent,
                format!("发现新版本 {tag}"),
                detail,
                None,
                vec![("立即查看".to_owned(), OPEN_UPDATE_PAGE, true)],
            );
        }
        view = self.git_login_wizard(view);
        view = self.permission_notice(view);
        view = self.local_identity_bar(view);
        view = self.quick_connect(view);
        view = self.devices(view);
        view
    }

    /// 正在进行的 Git 平台登录向导卡片（同时在首页与设置页展示，支持浏览器引导、剪贴板一键登录与 GitHub 设备授权）。
    pub(crate) fn git_login_wizard(&self, mut view: View) -> View {
        match &self.git_login {
            Some(crate::GitLoginFlow::BrowserGuided {
                platform_name,
                url,
                guide,
                ..
            }) => {
                view = view
                    .notice(
                        Tone::Accent,
                        format!("正在登录 {platform_name}"),
                        format!("{guide}\n授权页：{url}"),
                        None,
                        vec![
                            ("从剪贴板一键登录".to_owned(), LOGIN_PASTE_CLIPBOARD, true),
                            ("重新打开浏览器".to_owned(), LOGIN_OPEN_BROWSER, false),
                            ("复制网址".to_owned(), LOGIN_COPY_URL, false),
                            ("取消".to_owned(), LOGIN_CANCEL, false),
                        ],
                    )
                    .secret_field(
                        QUICK_LOGIN_TOKEN,
                        format!("或直接粘贴 {platform_name} 令牌后按回车登录"),
                        self.quick_login_token.clone(),
                        "粘贴刚生成的个人访问令牌（仅保存在本机 0600 权限目录）",
                        Some(LOGIN_SUBMIT_TOKEN),
                    )
                    .button("验证并完成登录", LOGIN_SUBMIT_TOKEN, true);
            }
            Some(crate::GitLoginFlow::GithubDevice {
                user_code,
                verification_uri,
                ..
            }) => {
                view = view.notice(
                    Tone::Accent,
                    "正在进行 GitHub 浏览器设备授权",
                    format!(
                        "授权码已复制到剪贴板，请在浏览器打开 {verification_uri} 输入下方授权码并点击授权，完成后自动登录。"
                    ),
                    Some(user_code.clone()),
                    vec![
                        ("打开授权网页".to_owned(), LOGIN_OPEN_BROWSER, true),
                        ("复制授权码".to_owned(), LOGIN_COPY_URL, false),
                        ("改用令牌页登录".to_owned(), LOGIN_SWITCH_PAT, false),
                        ("取消".to_owned(), LOGIN_CANCEL, false),
                    ],
                );
            }
            None => {}
        }
        view
    }

    /// 独立的一级「键鼠共享」多屏协同工作台。
    pub(crate) fn kvm_studio(&self) -> View {
        let mut view = View::new();
        if let (None, Some(e)) = (&self.identity, &self.identity_error) {
            return view.notice(Tone::Negative, "无法读取本机身份", e.clone(), None, vec![]);
        }
        view = self.incoming_notice(view);
        view = self.permission_notice(view);
        let (mut view, connected) = self.outgoing(view);
        if !connected && self.active_and_dialing_count() == 0 {
            if can_global_capture() {
                let dwell_short = match self.cached_dwell_ms {
                    0 => "0ms",
                    1..=160 => "120ms",
                    _ => "250ms",
                };
                let scale_label = format_scale_label(self.cached_pointer_scale);
                let mode_badge = if self.cached_remote_screen {
                    Badge::new("无缝切屏", Tone::Accent)
                } else {
                    Badge::new("本地直控", Tone::Neutral)
                };
                if let Some(preview) = self.local_preview_arrange() {
                    view = view
                        .section(if self.cached_remote_screen {
                            "屏幕排布 · 越边自动全屏显示对方画面"
                        } else {
                            "屏幕排布 · 连接设备后可拖动调整相对位置"
                        })
                        .arrange(preview);
                }
                view = view.toolbar(
                    vec![mode_badge],
                    vec![
                        ToolbarAction::new("无缝切屏", TOGGLE_REMOTE_SCREEN)
                            .with_active(self.cached_remote_screen),
                        ToolbarAction::new(format!("越边 {dwell_short}"), CYCLE_DWELL),
                        ToolbarAction::new(format!("灵敏度 {scale_label}"), CYCLE_SCALE),
                        ToolbarAction::new("键位设置", OPEN_KEYMAP_PAGE),
                    ],
                );
            } else {
                let sharing = self.agent.listening().is_some();
                view = view.toolbar(
                    vec![
                        Badge::new(
                            if sharing {
                                "本机可被控 · 无线触控板就绪"
                            } else {
                                "无线触控板就绪"
                            },
                            if sharing { Tone::Positive } else { Tone::Accent },
                        ),
                    ],
                    vec![
                        ToolbarAction::new("显示画面", TOGGLE_REMOTE_SCREEN)
                            .with_active(self.cached_remote_screen),
                        ToolbarAction::new(
                            if self.touchpad_mode { "触控板" } else { "直触" },
                            TOGGLE_TOUCHPAD_MODE,
                        )
                        .with_active(self.touchpad_mode),
                        ToolbarAction::new("键位设置", OPEN_KEYMAP_PAGE),
                    ],
                );
            }
        }
        view = self.kvm_devices(view);
        if can_control() && self.can_add_peer() {
            view = view.section(if self.active_and_dialing_count() > 0 {
                "继续添加远程设备（手动连接）"
            } else {
                "手动连接"
            }).field_button(
                ADDR,
                "",
                self.addr.clone(),
                "IP、设备短码或指纹",
                if self.active_and_dialing_count() > 0 {
                    "添加设备"
                } else {
                    "连接键鼠"
                },
                CONNECT,
            );
        }
        view
    }

    /// 设备页顶部单行 KVM 活动提示条（含多台在线状态与断线自动重连状态）。
    fn active_kvm_banner(&self, mut view: View) -> View {
        if let Some(r) = self.all_reconnects().next() {
            let count = self.all_reconnects().count();
            let step = r.attempt.max(1);
            let title = if count > 1 {
                format!(
                    "正在自动重连 {} 台键鼠共享设备（含「{}」第 {step}/{RECONNECT_MAX_ATTEMPTS} 次）",
                    count,
                    r.label
                )
            } else {
                format!(
                    "正在自动重连键鼠共享「{}」（第 {step}/{RECONNECT_MAX_ATTEMPTS} 次）",
                    r.label
                )
            };
            view = view.notice(
                Tone::Accent,
                title,
                "对方可能正在自动更新重启或网络短暂波动，恢复后将自动接续跨屏控制。",
                None,
                vec![
                    ("立即重连".to_owned(), RETRY_RECONNECT_NOW, true),
                    ("取消".to_owned(), CANCEL_RECONNECT, false),
                ],
            );
        }
        let Some((summaries, locked, remote)) = self.core.as_ref().and_then(|core| {
            let c = core.lock().ok()?;
            let active: Vec<_> = c.peer_summaries().into_iter().filter(|s| s.active).collect();
            (!active.is_empty()).then_some((active, c.is_locked(), c.remote_active()))
        }) else {
            return view;
        };
        let names = summaries
            .iter()
            .map(|s| {
                if s.is_target {
                    format!("▸{}", s.label)
                } else {
                    s.label.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" · ");
        let target_label = summaries
            .iter()
            .find(|s| s.is_target)
            .map(|s| s.label.as_str());
        let state = if locked {
            "已锁定本机".to_owned()
        } else if remote {
            match target_label {
                Some(t) => format!("正在控制：{t}"),
                None => "正在控制远端".to_owned(),
            }
        } else {
            "鼠标在本机".to_owned()
        };
        view.toolbar(
            vec![
                Badge::new(
                    format!("键鼠共享中 · {} 台（{names}）", summaries.len()),
                    Tone::Positive,
                ),
                Badge::new(state, Tone::Accent),
            ],
            vec![
                ToolbarAction::primary("打开屏幕排布", OPEN_KVM_PAGE),
                ToolbarAction::new(
                    if locked { "恢复越边" } else { "锁定本机" },
                    TOGGLE_KVM_LOCK,
                )
                .with_active(locked),
                ToolbarAction::danger(
                    if self.is_armed(DISCONNECT) {
                        "确认断开全部?"
                    } else {
                        "断开全部"
                    },
                    DISCONNECT,
                ),
            ],
        )
    }

    /// 空闲状态下在「键鼠共享」页展示本机屏幕预览，避免空白大黑框。
    fn local_preview_arrange(&self) -> Option<ArrangeView> {
        let local = &self.cached_local_screens;
        if local.is_empty() {
            return None;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for s in local {
            x0 = x0.min(s.x);
            y0 = y0.min(s.y);
            x1 = x1.max(s.right());
            y1 = y1.max(s.bottom());
        }
        let bw = (x1 - x0).max(1.0);
        let bh = (y1 - y0).max(1.0);
        let me_name = self
            .personal
            .as_ref()
            .map(|p| p.me().name)
            .unwrap_or_else(|| "本机屏幕".to_owned());
        let screens = local
            .iter()
            .enumerate()
            .map(|(i, s)| ArrangeScreen {
                label: if local.len() == 1 {
                    format!("{me_name}（本机）")
                } else {
                    format!("{me_name} {}", i + 1)
                },
                x: s.x,
                y: s.y,
                width: s.w,
                height: s.h,
                group: 0,
                movable: false,
            })
            .collect();
        Some(ArrangeView {
            screens,
            bounds: (x0 - bw * 0.65, y0 - bh * 0.25, bw * 2.3, bh * 1.5),
            active_group: Some(0),
            cursor: None,
        })
    }

    /// 键鼠共享页的设备列表（支持 256 台设备搜索、自动紧凑列表与分页，每台一键启动 KVM）。
    fn kvm_devices(&self, mut view: View) -> View {
        let total_kvm = self
            .all_devices()
            .into_iter()
            .filter(Self::device_has_kvm)
            .count();
        let (peers, page, total_pages, filtered_total) = self.kvm_paged_devices();
        if total_kvm == 0 {
            return view.section("可共享键鼠的设备").empty(
                "暂未发现支持键鼠共享的在线设备",
                "在另一台电脑、手机或 Meta Quest 运行 RustFlows 并登录同一 Git 账号后自动出现在这里；也可在下方直接输入 IP 连接。",
                None,
            );
        }
        view = view.section(format!("选择设备（{total_kvm} 台）"));
        if total_kvm >= 5 || !self.device_search.is_empty() {
            view = view.field(
                DEVICE_SEARCH,
                "",
                self.device_search.clone(),
                "按名称、IP、系统或设备短码快速筛选…",
                None,
            );
        }
        if peers.is_empty() {
            return view.empty(
                "没有匹配的键鼠设备",
                "尝试更换搜索关键词，或清空筛选查看全部设备。",
                Some(("清除筛选".to_owned(), Some(CLEAR_SEARCH))),
            );
        }

        // 键鼠共享页默认使用紧凑单行列表，避免与「设备」首页的卡片网格重复。
        let compact = self.compact_list.unwrap_or(true);
        if total_kvm >= 4 || total_pages > 1 {
            let start = page * PAGE_SIZE + 1;
            let end = page * PAGE_SIZE + peers.len();
            let mut actions = vec![ToolbarAction::new(
                if compact { "卡片视图" } else { "紧凑列表" },
                TOGGLE_VIEW_MODE,
            )];
            if total_pages > 1 {
                if page > 0 {
                    actions.push(ToolbarAction::new("上一页", KVM_PAGE_PREV));
                }
                if page + 1 < total_pages {
                    actions.push(ToolbarAction::new("下一页", KVM_PAGE_NEXT));
                }
            }
            view = view.toolbar(
                vec![Badge::new(
                    format!("第 {start}-{end} / 共 {filtered_total} 台"),
                    Tone::Neutral,
                )],
                actions,
            );
        }

        if compact {
            let rows: Vec<ListRow> = peers
                .into_iter()
                .enumerate()
                .map(|(i, d)| {
                    let is_shared = self.is_shared_device(&d.fingerprint);
                    let online = self.prober.online(&d.fingerprint);
                    let addr = rf_personal::preferred_peer_addr(&d.addrs).unwrap_or_default();
                    let parsed_fp = rf_link::Fingerprint::parse(&d.fingerprint).ok();
                    let is_usb = parsed_fp
                        .and_then(rf_session::usb_adb::local_addr_for)
                        .is_some();
                    let dock_ip = parsed_fp
                        .and_then(rf_link::dock::peer_addr)
                        .map(|a| a.ip().to_string());
                    let mut detail = if is_usb {
                        format!("{} · USB 直连", d.os)
                    } else if let Some(ip) = dock_ip.as_deref() {
                        format!("{} · Wi-Fi 直连 · {ip}", d.os)
                    } else if addr.is_empty() {
                        format!("{} · {}", d.os, short_fp_display(&d.fingerprint))
                    } else {
                        format!("{} · {addr}", d.os)
                    };
                    if is_shared {
                        detail.push_str(" · 共享");
                    }
                    let fp_opt = rf_link::Fingerprint::parse(&d.fingerprint).ok();
                    let active_peer = self.core.as_ref().and_then(|core| {
                        core.lock().ok().and_then(|c| c.peer_summary_by_fp(&d.fingerprint))
                    });
                    let dialing = self.is_dialing(fp_opt, None);
                    let badge = if let Some((_, s)) = &active_peer {
                        if s.is_target {
                            Some(Badge::new("控制中", Tone::Positive))
                        } else if s.active {
                            Some(Badge::new("已连接", Tone::Positive))
                        } else {
                            Some(Badge::new("握手中", Tone::Accent))
                        }
                    } else if dialing {
                        Some(Badge::new("连接中", Tone::Accent))
                    } else {
                        match online {
                            Some(true) => Some(Badge::new("在线", Tone::Positive)),
                            Some(false) => Some(Badge::new("离线", Tone::Neutral)),
                            None => Some(Badge::new("待连", Tone::Accent)),
                        }
                    };
                    let actions = if let Some((idx, s)) = active_peer {
                        let mut a = Vec::new();
                        if !s.is_selected && idx < SELECT_PEER.len() {
                            a.push(("设为焦点".to_owned(), SELECT_PEER[idx], false));
                        }
                        if idx < DISCONNECT_PEER.len() {
                            a.push(("断开".to_owned(), DISCONNECT_PEER[idx], false));
                        }
                        a
                    } else if can_control() && self.can_add_peer() && !dialing {
                        vec![("加入共享".to_owned(), CONNECT_DEVICE[i], online != Some(false))]
                    } else {
                        Vec::new()
                    };
                    ListRow {
                        title: d.name,
                        detail,
                        badge,
                        actions,
                    }
                })
                .collect();
            view = view.list_rows(rows);
        } else {
            let tiles: Vec<Tile> = peers
                .into_iter()
                .enumerate()
                .map(|(i, d)| {
                    let is_shared = self.is_shared_device(&d.fingerprint);
                    let online = self.prober.online(&d.fingerprint);
                    let addr = rf_personal::preferred_peer_addr(&d.addrs).unwrap_or_default();
                    let fp_opt = rf_link::Fingerprint::parse(&d.fingerprint).ok();
                    let active_peer = self.core.as_ref().and_then(|core| {
                        core.lock().ok().and_then(|c| c.peer_summary_by_fp(&d.fingerprint))
                    });
                    let dialing = self.is_dialing(fp_opt, None);
                    let action = if let Some((idx, _)) = &active_peer {
                        (*idx < DISCONNECT_PEER.len())
                            .then(|| ("断开".to_owned(), DISCONNECT_PEER[*idx]))
                    } else if can_control() && self.can_add_peer() && !dialing {
                        Some(("加入共享".to_owned(), CONNECT_DEVICE[i]))
                    } else {
                        None
                    };
                    let badge = if let Some((_, s)) = &active_peer {
                        Some(Badge::new(
                            if s.is_target { "控制中" } else { "已连接" },
                            Tone::Positive,
                        ))
                    } else if dialing {
                        Some(Badge::new("连接中", Tone::Accent))
                    } else {
                        is_shared.then(|| Badge::new("共享设备", Tone::Warning))
                    };
                    Tile {
                        kind: DeviceKind::guess(&d.os),
                        title: d.name,
                        detail: if addr.is_empty() {
                            format!("{} · {}", d.os, short_fp_display(&d.fingerprint))
                        } else {
                            format!("{} · {addr}", d.os)
                        },
                        online,
                        badge,
                        chips: Vec::new(),
                        action,
                        secondary_actions: Vec::new(),
                        highlight: active_peer.is_some(),
                    }
                })
                .collect();
            view = view.tiles(tiles);
        }

        if total_pages > 1 {
            let mut pager = Vec::new();
            if page > 0 {
                pager.push(ToolbarAction::new("← 上一页", KVM_PAGE_PREV));
            }
            if page + 1 < total_pages {
                pager.push(ToolbarAction::primary("下一页 →", KVM_PAGE_NEXT));
            }
            view = view.toolbar(
                vec![Badge::new(
                    format!("第 {} / {} 页", page + 1, total_pages),
                    Tone::Neutral,
                )],
                pager,
            );
        }
        view
    }

    /// 单行紧凑本机身份与服务状态栏（展示多账号/多平台热备健康状态）。
    fn local_identity_bar(&self, view: View) -> View {
        let ip = self
            .cached_lan_addrs
            .first()
            .cloned()
            .unwrap_or_else(|| "仅本地".to_owned());
        let fp_short = self
            .identity
            .as_ref()
            .map(|id| short_fp_display(&rf_personal::fingerprint_hex(id.fingerprint())))
            .unwrap_or_else(|| "—".to_owned());
        let sharing = self.agent.listening().is_some();
        let mut badges = vec![
            Badge::new(
                if !can_share() {
                    "仅控制端"
                } else if sharing {
                    "本机在线 · 可被控"
                } else {
                    "被控已暂停"
                },
                if !can_share() {
                    Tone::Neutral
                } else if sharing {
                    Tone::Positive
                } else {
                    Tone::Warning
                },
            ),
            Badge::new(format!("{ip} · {fp_short}"), Tone::Neutral),
        ];
        if let Some(port) = self
            .agent
            .listening()
            .map(|a| a.port())
            .filter(|&p| p != DEFAULT_PORT)
        {
            badges.push(Badge::new(format!("KVM :{port}"), Tone::Neutral));
        }
        if let Some(p) = &self.personal {
            let a = p.view();
            let total = a.accounts.len();
            if total >= 2 {
                let (text, tone) = if a.healthy_accounts == total {
                    (format!("多平台热备 · {total}/{total} 在线"), Tone::Positive)
                } else if a.healthy_accounts > 0 {
                    (
                        format!("热备接管 · {}/{total} 在线", a.healthy_accounts),
                        Tone::Warning,
                    )
                } else {
                    (format!("Git 通道异常 · 0/{total}"), Tone::Negative)
                };
                badges.push(Badge::new(text, tone));
            } else if let Some(first) = a.accounts.first() {
                let tone = if first.healthy {
                    Tone::Accent
                } else {
                    Tone::Warning
                };
                badges.push(Badge::new(
                    format!("{} · {}", first.provider.label(), first.login),
                    tone,
                ));
            }
        }
        let mut actions = vec![
            ToolbarAction::new("复制 IP", COPY_LOCAL_IP),
            ToolbarAction::new("复制码", COPY_LOCAL_FP),
        ];
        if self
            .personal
            .as_ref()
            .is_some_and(|p| !p.view().accounts.is_empty())
        {
            actions.push(ToolbarAction::new("同步", SYNC_DEVICES));
        }
        view.toolbar(badges, actions)
    }

    /// 统一快速直连栏：支持 IP、设备短码/64 位指纹或 `user@host`，按宿主已装配插件动态呈现远程桌面 / KVM / SSH 入口。
    fn quick_connect(&self, view: View) -> View {
        let desktop_avail = self.bus.has_plugin(rf_plugin::PLUGIN_DESKTOP);
        let terminal_avail = can_ssh() && self.bus.has_plugin(rf_plugin::PLUGIN_TERMINAL);
        let placeholder = if terminal_avail {
            "IP、短码、指纹或 user@host"
        } else {
            "IP、设备短码或指纹"
        };
        // 明确的终端目标应让回车直接进入终端，避免把用户名当作桌面地址。
        if terminal_avail && super::is_terminal_address(&self.addr) {
            return view.section("快速直连").field_button(
                ADDR, "", self.addr.clone(), placeholder, "连接终端", LAUNCH_SSH_ADDR,
            );
        }
        let (primary_label, primary_action, secondary_kvm) = if desktop_avail {
            ("远程桌面", LAUNCH_DESKTOP_ADDR, can_control())
        } else if can_control() {
            ("键鼠共享", CONNECT, false)
        } else if terminal_avail {
            ("终端", LAUNCH_SSH_ADDR, false)
        } else {
            ("键鼠共享", CONNECT, false)
        };
        let mut view = view.section("快速直连").field_button(
            ADDR,
            "",
            self.addr.clone(),
            placeholder,
            primary_label,
            primary_action,
        );
        if secondary_kvm {
            view = view.button("键鼠共享", CONNECT, false);
        }
        if terminal_avail && primary_action != LAUNCH_SSH_ADDR {
            view = view.button("终端", LAUNCH_SSH_ADDR, false);
        }
        view
    }

    fn permission_notice(&self, view: View) -> View {
        if !can_control() && !can_share() {
            // 手机、平板与 XR 头显作为控制端使用远程桌面，无需每次启动都在首页弹出灰色受限提示；
            // 仅在桌面计算机（如 Linux Wayland 缺少 X11/libXtst）时给出明确提示。
            if rf_platform::device_profile().form == FormFactor::Computer {
                return view.notice(
                    Tone::Neutral,
                    "这台设备仅限查看模式",
                    "当前图形会话不支持全局键鼠捕获或注入（Linux 需在 X11 会话并安装 libXtst）。",
                    None,
                    vec![],
                );
            }
            return view;
        }
        if !self.cached_ax_granted {
            let is_headset = rf_platform::device_profile().form == FormFactor::Headset;
            let (tone, title, detail, actions) = match rf_platform::Os::current() {
                rf_platform::Os::MacOs => (
                    Tone::Warning,
                    "需要“辅助功能 / 无障碍”权限以启用被控键鼠",
                    "在 系统设置 → 隐私与安全性 → 辅助功能 中允许 RustFlows（或启动它的终端），然后重新打开。",
                    vec![],
                ),
                rf_platform::Os::Android => {
                    let st = self.cached_ax_status;
                    let tone = if is_headset {
                        Tone::Neutral
                    } else {
                        Tone::Warning
                    };
                    let title = if is_headset {
                        match st {
                            rf_platform::AccessibilityStatus::Restricted => {
                                "本机被控无障碍受限（Quest 控制电脑无需此权限）"
                            }
                            rf_platform::AccessibilityStatus::EnabledUnbound => {
                                "本机被控无障碍已启用但未绑定（控制电脑不受影响）"
                            }
                            rf_platform::AccessibilityStatus::Unavailable => {
                                "本机无障碍系统页不可用（Quest 控制电脑无需此权限）"
                            }
                            _ => "本机被控无障碍未开启（Quest 控制电脑无需此权限）",
                        }
                    } else {
                        st.badge_label(false)
                    };
                    (
                        tone,
                        title,
                        st.guidance_text(is_headset),
                        vec![(st.action_label().to_owned(), OPEN_AX_SETTINGS, !is_headset)],
                    )
                }
                _ => (
                    Tone::Warning,
                    "需要“辅助功能 / 无障碍”权限以启用被控键鼠",
                    "当前系统尚未授予全局键鼠控制权限，请检查系统权限设置后重试。",
                    vec![],
                ),
            };
            return view.notice(tone, title, detail, None, actions);
        }
        view
    }

    /// 其他设备连接本机：请求、正在被控制。
    fn incoming_notice(&self, mut view: View) -> View {
        view = self.agent.read(|agent| {
            if let Some(conn) = &agent.conn {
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
                let active_warn = if agent.conn.is_some() {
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
            if let Some(m) = &agent.message {
                view = view.notice(Tone::Neutral, m.clone(), "", None, vec![]);
            }
            if let Some(rx) = agent.conn.as_ref().and_then(|c| c.files.as_ref()) {
                for (name, got, total) in rx.progress() {
                    let pct = (got * 100).checked_div(total).unwrap_or(100);
                    view = view.summary(
                        Badge::new("接收中", Tone::Accent),
                        format!("{name} · {pct}%"),
                    );
                }
            }
            view
        });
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

    /// 连接中发给当前焦点设备的传输记录（最近 3 个）。
    fn transfers(&self, mut view: View) -> View {
        let Some(rows) = self.core.as_ref().and_then(|core| {
            let c = core.lock().ok()?;
            let p = c.selected_peer_ref()?;
            let mut rows = Vec::with_capacity(3);
            let items: Vec<_> = p.outbox.items.iter().rev().take(3).collect();
            for o in items.into_iter().rev() {
                let row = match (&o.result, o.error().as_ref()) {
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
                rows.push(row);
            }
            Some(rows)
        }) else {
            return view;
        };
        for (badge, text) in rows {
            view = view.summary(badge, text);
        }
        view
    }

    /// 本机控制其他设备（支持最多 `MAX_KVM_PEERS` 台同时在线、多屏越边直切与焦点设备独立配置）。
    fn outgoing(&self, mut view: View) -> (View, bool) {
        struct SelectedSnap {
            label: String,
            active: bool,
            awaiting_consent: bool,
            remote: bool,
            locked: bool,
            remote_screen_mode: bool,
            peer_supports_view: bool,
            arrangement: Option<rf_plugin::ArrangeView>,
            layout_error: Option<String>,
            code: String,
            ip: String,
            path: &'static str,
            remote_settings: Option<rf_session::RemoteSettingsSnapshot>,
            remote_relay: String,
            peer_privacy_active: bool,
            peer_privacy_pending: Option<bool>,
            peer_sleep_on_disconnect: bool,
            peer_capture_error: Option<String>,
            peer_os: Option<Os>,
        }
        let snap = self.core.as_ref().and_then(|c| {
            c.lock().ok().map(|c| {
                let summaries = c.peer_summaries();
                let selected = c.selected_peer_ref().map(|p| SelectedSnap {
                    label: p.label.clone(),
                    active: p.active,
                    awaiting_consent: p.awaiting_consent,
                    remote: c.remote_active(),
                    locked: c.is_locked(),
                    remote_screen_mode: c.remote_screen_mode,
                    peer_supports_view: c.supports_remote_screen(),
                    arrangement: c.arrange_view(),
                    layout_error: c.layout_error.clone(),
                    code: p.link.verification_code(),
                    ip: p.link.remote_addr().ip().to_string(),
                    path: p.link.path_kind().label(),
                    remote_settings: p.remote_settings.clone(),
                    remote_relay: p.remote_settings_relay.clone(),
                    peer_privacy_active: p.peer_privacy_active,
                    peer_privacy_pending: p.peer_privacy_pending.map(|(want, _)| want),
                    peer_sleep_on_disconnect: p.peer_sleep_on_disconnect,
                    peer_capture_error: p.peer_capture_error.clone(),
                    peer_os: c.peer_os(),
                });
                (summaries, selected)
            })
        });
        let mut connected = false;
        if let Some((summaries, selected)) = snap {
            if !summaries.is_empty() {
                let mut rows = Vec::with_capacity(summaries.len());
                for (i, s) in summaries.iter().enumerate() {
                    let badge = if s.is_target {
                        Some(Badge::new("控制中", Tone::Positive))
                    } else if s.active {
                        Some(Badge::new("已连接", Tone::Positive))
                    } else if s.awaiting_consent {
                        Some(Badge::new(format!("等待同意 · {}", s.code), Tone::Accent))
                    } else {
                        Some(Badge::new("握手中", Tone::Accent))
                    };
                    let mut detail = format!("{} · {}", s.path, s.ip);
                    if s.is_selected {
                        detail.push_str(" · 当前焦点");
                    }
                    let mut actions = Vec::new();
                    if !s.is_selected && i < SELECT_PEER.len() {
                        actions.push(("设为焦点".to_owned(), SELECT_PEER[i], false));
                    }
                    if i < DISCONNECT_PEER.len() {
                        actions.push(("断开".to_owned(), DISCONNECT_PEER[i], false));
                    }
                    rows.push(ListRow {
                        title: s.label.clone(),
                        detail,
                        badge,
                        actions,
                    });
                }
                view = view
                    .section(format!(
                        "已连接会话（{} / {MAX_KVM_PEERS} 台）",
                        summaries.len()
                    ))
                    .list_rows(rows);
            }
            if let Some(sel) = selected {
                let name = sel.label;
                if sel.active {
                    connected = true;
                    let now = if sel.locked {
                        "已锁定本机"
                    } else if !can_global_capture() {
                        if sel.remote_screen_mode && sel.peer_supports_view {
                            "无线键鼠 · 含画面"
                        } else {
                            "无线触控板"
                        }
                    } else if sel.remote {
                        if sel.remote_screen_mode && sel.peer_supports_view {
                            "无缝切屏中"
                        } else {
                            "当前：远端"
                        }
                    } else {
                        "当前：本机"
                    };
                    let escape_hint = if rf_platform::Os::current().is_apple() {
                        "Control+Option+Esc"
                    } else {
                        "Ctrl+Alt+Esc"
                    };
                    let scale_label = format_scale_label(self.cached_pointer_scale);
                    let mut badges = vec![
                        Badge::new(
                            format!("焦点：{name} · {}", sel.path),
                            if sel.locked { Tone::Warning } else { Tone::Positive },
                        ),
                        Badge::new(now, if sel.remote { Tone::Accent } else { Tone::Neutral }),
                    ];
                    if sel.peer_privacy_active {
                        badges.push(Badge::new("防窥中", Tone::Accent));
                    }
                    let privacy_label = match sel.peer_privacy_pending {
                        Some(true) => "开启防窥…",
                        Some(false) => "解除防窥…",
                        None if sel.peer_privacy_active => "解除黑屏",
                        None => "黑屏防窥",
                    };
                    if can_global_capture() {
                        view = view.toolbar(
                            badges,
                            vec![
                                ToolbarAction::new("无缝切屏", TOGGLE_REMOTE_SCREEN)
                                    .with_active(sel.remote_screen_mode),
                                ToolbarAction::new(privacy_label, TOGGLE_PRIVACY_SCREEN)
                                    .with_active(
                                        sel.peer_privacy_active || sel.peer_privacy_pending.is_some(),
                                    ),
                                ToolbarAction::new(
                                    if sel.locked { "解锁" } else { "锁定" },
                                    TOGGLE_KVM_LOCK,
                                )
                                .with_active(sel.locked),
                                ToolbarAction::danger(
                                    if self.is_armed(DISCONNECT) {
                                        "确认断开全部?"
                                    } else {
                                        "断开全部"
                                    },
                                    DISCONNECT,
                                ),
                            ],
                        );
                    } else {
                        view = view.toolbar(
                            badges,
                            vec![
                                ToolbarAction::new(
                                    if sel.remote_screen_mode {
                                        "关闭画面"
                                    } else {
                                        "显示画面"
                                    },
                                    TOGGLE_REMOTE_SCREEN,
                                )
                                .with_active(sel.remote_screen_mode),
                                ToolbarAction::new(
                                    if self.touchpad_mode { "触控板" } else { "直触" },
                                    TOGGLE_TOUCHPAD_MODE,
                                )
                                .with_active(self.touchpad_mode),
                                ToolbarAction::new("右键", SEND_RIGHT_CLICK),
                                ToolbarAction::new("键盘", SHOW_SOFT_KEYBOARD),
                                ToolbarAction::new(privacy_label, TOGGLE_PRIVACY_SCREEN)
                                    .with_active(
                                        sel.peer_privacy_active || sel.peer_privacy_pending.is_some(),
                                    ),
                                ToolbarAction::new("断开熄屏", TOGGLE_SLEEP_ON_DISCONNECT)
                                    .with_active(sel.peer_sleep_on_disconnect),
                                ToolbarAction::new("设置", TOGGLE_REMOTE_SETTINGS)
                                    .with_active(self.remote_settings_open),
                                ToolbarAction::danger(
                                    if self.is_armed(DISCONNECT) {
                                        "确认断开全部?"
                                    } else {
                                        "断开全部"
                                    },
                                    DISCONNECT,
                                ),
                            ],
                        );
                    }
                    if sel.remote_screen_mode && !sel.peer_supports_view {
                        view = view.notice(
                            Tone::Warning,
                            "焦点设备暂不支持实时画面流",
                            "请将对方升级到最新版本并开启录屏权限；键鼠控制仍可正常使用。",
                            None,
                            vec![],
                        );
                    } else if let Some(err) = sel.peer_capture_error
                        && sel.remote_screen_mode
                    {
                        view = view.notice(Tone::Warning, "暂未收到远端画面", err, None, vec![]);
                    }
                    view = self.transfers(view);
                    if can_global_capture() {
                        match sel.arrangement {
                            Some(mut a) => {
                                for s in &mut a.screens {
                                    if let Some(summary) =
                                        summaries.iter().find(|p| p.slot == s.group)
                                    {
                                        s.label = summary.label.clone();
                                    }
                                }
                                view = view
                                    .section(format!(
                                        "屏幕排布（支持直接拖动 B↔C 相邻） · 按 {escape_hint} 返回本机 · 支持拖入发文件"
                                    ))
                                    .arrange(a);
                            }
                            None => view = view.text("正在获取对方的屏幕…"),
                        }
                        view = view.toolbar(
                            vec![Badge::new(format!("对齐：{name}"), Tone::Neutral)],
                            vec![
                                ToolbarAction::new("左", SNAP_LEFT),
                                ToolbarAction::new("右", SNAP_RIGHT),
                                ToolbarAction::new("上", SNAP_TOP),
                                ToolbarAction::new("下", SNAP_BOTTOM),
                                ToolbarAction::new(format!("灵敏度 {scale_label}"), CYCLE_SCALE),
                                ToolbarAction::new("断开熄屏", TOGGLE_SLEEP_ON_DISCONNECT)
                                    .with_active(sel.peer_sleep_on_disconnect),
                                ToolbarAction::new("远程设置", TOGGLE_REMOTE_SETTINGS)
                                    .with_active(self.remote_settings_open),
                            ],
                        );
                    } else {
                        let hide_cursor = !matches!(sel.peer_os, Some(Os::Android | Os::Ios));
                        view = view
                            .video_configured(
                                self.video_decoder.surface(),
                                true,
                                !sel.locked,
                                self.touchpad_mode,
                                VideoAdjust::default(),
                                0.0,
                            )
                            .with_video_hide_cursor(hide_cursor);
                    }
                    if self.remote_settings_open {
                        view = self.remote_settings_panel(
                            view,
                            &name,
                            sel.remote_settings.as_ref(),
                            &sel.remote_relay,
                        );
                    }
                    if let Some(e) = sel.layout_error {
                        view = view.notice(Tone::Negative, e, "", None, vec![]);
                    }
                } else if sel.awaiting_consent {
                    view = view.notice(
                        Tone::Accent,
                        format!("等待 {}（{}）同意", name, sel.ip),
                        "对方屏幕上会显示同一个验证码，两边一致才说明连上的是对方的设备。"
                            .to_owned(),
                        Some(sel.code),
                        vec![("断开全部".to_owned(), DISCONNECT, false)],
                    );
                } else {
                    view = view.notice(
                        Tone::Accent,
                        format!("正在与「{name}」建立会话…"),
                        "",
                        None,
                        vec![("断开全部".to_owned(), DISCONNECT, false)],
                    );
                }
            }
        }
        for r in self.all_reconnects() {
            let step = r.attempt.max(1);
            view = view.notice(
                Tone::Accent,
                format!(
                    "正在自动重连键鼠共享「{}」（第 {step}/{RECONNECT_MAX_ATTEMPTS} 次）",
                    r.label
                ),
                "对方可能正在自动更新重启或网络短暂波动，恢复在线后将自动还原屏幕排布与控制。",
                None,
                vec![
                    ("立即重连".to_owned(), RETRY_RECONNECT_NOW, true),
                    ("取消重连".to_owned(), CANCEL_RECONNECT, false),
                ],
            );
        }
        if !self.dials.is_empty() {
            let names = self
                .dials
                .iter()
                .map(|d| d.label.as_str())
                .collect::<Vec<_>>()
                .join("、");
            view = view.notice(
                Tone::Accent,
                format!("正在连接：{names}…"),
                "",
                None,
                vec![],
            );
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
            && self
                .agent
                .read(|a| a.message.as_deref() != Some(m.as_str()))
        {
            view = view.notice(Tone::Neutral, m.clone(), "", None, vec![]);
        }
        (view, connected)
    }

    fn remote_settings_panel(
        &self,
        mut view: View,
        peer_name: &str,
        snap: Option<&rf_session::RemoteSettingsSnapshot>,
        relay_draft: &str,
    ) -> View {
        view = view.section(format!(
            "远程设备设置 · {peer_name}（仅限同一 Git 账号且对方已授权）"
        ));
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
            )
            .toggle(
                "远端：被远程控制时默认开启黑屏防窥",
                "远程连入时自动将远端物理屏幕变黑并屏蔽旁人本机键鼠误触，远端画面仍清晰可控",
                snap.privacy_screen_on_remote,
                RS_TOGGLE_PRIVACY_DEFAULT,
            )
            .toggle(
                "远端：解除远程控制后自动熄灭屏幕",
                "断开远程连接后自动关闭远端物理显示器，防止离开后桌面暴露",
                snap.sleep_display_on_disconnect,
                RS_TOGGLE_SLEEP_ON_END,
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

    pub(crate) fn is_shared_device(&self, fingerprint: &str) -> bool {
        self.personal.as_ref().is_some_and(|p| {
            rf_link::Fingerprint::parse(fingerprint)
                .ok()
                .and_then(|fp| p.shared_peer(fp))
                .is_some()
        })
    }

    /// 我的设备：支持几十到 256 台设备的在线优先排序、即时搜索、分组筛选、紧凑列表/卡片视图与分页。
    fn devices(&self, mut view: View) -> View {
        let all_peers = self.all_devices();
        let online_count = all_peers
            .iter()
            .filter(|d| self.is_device_online_now(&d.fingerprint))
            .count();
        let own_count = all_peers
            .iter()
            .filter(|d| !self.is_shared_device(&d.fingerprint))
            .count();
        let shared_count = all_peers.len().saturating_sub(own_count);
        let account = self.personal.as_ref().map(|p| p.view());

        let title = if all_peers.is_empty() {
            "我的设备".to_owned()
        } else if online_count > 0 {
            format!("我的设备（共 {} 台 · {} 台在线）", all_peers.len(), online_count)
        } else {
            format!("我的设备（共 {} 台）", all_peers.len())
        };
        view = view.section(title);

        if all_peers.len() >= 2 || shared_count > 0 {
            let mut tabs = vec![
                TabItem {
                    label: format!("全部 ({})", all_peers.len()),
                    active: self.device_filter == DeviceFilter::All,
                    action: FILTER_ALL,
                    badge: None,
                    close: None,
                },
                TabItem {
                    label: format!("在线 ({online_count})"),
                    active: self.device_filter == DeviceFilter::Online,
                    action: FILTER_ONLINE,
                    badge: None,
                    close: None,
                },
            ];
            if shared_count > 0 {
                tabs.push(TabItem {
                    label: format!("本人 ({own_count})"),
                    active: self.device_filter == DeviceFilter::Own,
                    action: FILTER_OWN,
                    badge: None,
                    close: None,
                });
                tabs.push(TabItem {
                    label: format!("共享 ({shared_count})"),
                    active: self.device_filter == DeviceFilter::Shared,
                    action: FILTER_SHARED,
                    badge: None,
                    close: None,
                });
            }
            view = view.tabs(tabs);
        }

        if all_peers.len() >= 5 || !self.device_search.is_empty() {
            view = view.field(
                DEVICE_SEARCH,
                "",
                self.device_search.clone(),
                "按设备名称、IP、系统、拥有者或短码即时搜索…",
                None,
            );
        }

        let ip = self.cached_lan_addrs.first().cloned().unwrap_or_default();
        let sharing = self.agent.listening().is_some();
        let me = self.personal.as_ref().map(|p| p.me());
        let profile = rf_platform::device_profile();

        // 仅在尚未发现任何远端设备时显示本机状态卡。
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
            let local_action = if can_share() && !sharing {
                Some(("开启被控".to_owned(), TOGGLE_SHARE_QUICK))
            } else {
                None
            };
            let local_secondary = if account
                .as_ref()
                .is_some_and(|a| !a.accounts.is_empty())
            {
                vec![("同步设备目录".to_owned(), SYNC_DEVICES)]
            } else {
                Vec::new()
            };
            view = view.tiles(vec![Tile {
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
            }]);
        } else {
            let (page_items, page, total_pages, filtered_total) = self.paged_devices();
            let compact = self.use_compact_list(filtered_total);

            if filtered_total >= 4 || total_pages > 1 || !self.device_search.is_empty() {
                let mut bar_badges = Vec::new();
                if filtered_total > 0 {
                    let start = page * PAGE_SIZE + 1;
                    let end = page * PAGE_SIZE + page_items.len();
                    bar_badges.push(Badge::new(
                        format!("显示 {start}-{end} / {filtered_total} 台"),
                        Tone::Neutral,
                    ));
                }
                let mut bar_actions = Vec::new();
                if !self.device_search.is_empty() {
                    bar_actions.push(ToolbarAction::new("清除搜索", CLEAR_SEARCH));
                }
                bar_actions.push(ToolbarAction::new(
                    if compact { "卡片视图" } else { "紧凑列表" },
                    TOGGLE_VIEW_MODE,
                ));
                if total_pages > 1 {
                    if page > 0 {
                        bar_actions.push(ToolbarAction::new("上一页", PAGE_PREV));
                    }
                    if page + 1 < total_pages {
                        bar_actions.push(ToolbarAction::new("下一页", PAGE_NEXT));
                    }
                }
                view = view.toolbar(bar_badges, bar_actions);
            }

            if page_items.is_empty() {
                if !self.device_search.is_empty() {
                    view = view.empty(
                        "没有找到匹配的设备",
                        format!("没有设备名称、IP 或短码匹配「{}」。", self.device_search.trim()),
                        Some(("清除搜索".to_owned(), Some(CLEAR_SEARCH))),
                    );
                } else if self.device_filter == DeviceFilter::Online {
                    view = view.empty(
                        "当前没有局域网直连在线的设备",
                        "跨公网或离线设备可在「全部」列表中通过 P2P 打洞或 Git 密文通道发起连接。",
                        Some(("查看全部设备".to_owned(), Some(FILTER_ALL))),
                    );
                } else {
                    view = view.empty(
                        "暂无跨账号共享设备",
                        "在「设置 → 账号」添加私有 Git 共享仓库（如 alice/rustflows-team），协作者设备会自动出现在这里。",
                        None,
                    );
                }
            } else if compact {
                let mut rows = Vec::with_capacity(page_items.len());
                for (i, d) in page_items.iter().enumerate() {
                    let is_shared = self.is_shared_device(&d.fingerprint);
                    let has_desktop = self.bus.has_plugin(rf_plugin::PLUGIN_DESKTOP)
                        && Self::device_has_desktop(d);
                    let has_ssh = can_ssh() && self.bus.has_plugin(rf_plugin::PLUGIN_TERMINAL);
                    let has_kvm = Self::device_has_kvm(d);
                    let online = self.prober.online(&d.fingerprint);
                    let addr = rf_personal::preferred_peer_addr(&d.addrs).unwrap_or_default();
                    let active_peer = self.core.as_ref().and_then(|core| {
                        core.lock().ok().and_then(|c| c.peer_summary_by_fp(&d.fingerprint))
                    });
                    let this = active_peer.is_some();
                    let dialing = self.is_dialing(
                        rf_link::Fingerprint::parse(&d.fingerprint).ok(),
                        None,
                    );
                    let replicas = account
                        .as_ref()
                        .and_then(|a| a.device_replicas.get(&d.fingerprint).copied())
                        .unwrap_or(0);
                    let parsed_fp = rf_link::Fingerprint::parse(&d.fingerprint).ok();
                    let is_usb = parsed_fp
                        .and_then(rf_session::usb_adb::local_addr_for)
                        .is_some();
                    let dock_ip = parsed_fp
                        .and_then(rf_link::dock::peer_addr)
                        .map(|a| a.ip().to_string());
                    let mut detail = if is_usb {
                        format!("{} · USB 直连", d.os)
                    } else if let Some(ip) = dock_ip.as_deref() {
                        format!("{} · Wi-Fi 直连 · {ip}", d.os)
                    } else if addr.is_empty() {
                        format!("{} · {}", d.os, short_fp_display(&d.fingerprint))
                    } else {
                        format!("{} · {addr}", d.os)
                    };
                    if replicas >= 2 {
                        detail.push_str(&format!(" · {replicas} 备份"));
                    }
                    if is_shared {
                        detail.push_str(" · 共享");
                    }
                    let badge = if this {
                        Some(Badge::new("KVM 中", Tone::Positive))
                    } else if dialing {
                        Some(Badge::new("连接中", Tone::Accent))
                    } else if is_usb {
                        Some(Badge::new("USB 在线", Tone::Positive))
                    } else if online == Some(true) {
                        Some(Badge::new("在线", Tone::Positive))
                    } else if online == Some(false) {
                        Some(Badge::new("离线", Tone::Neutral))
                    } else if is_shared {
                        Some(Badge::new("共享", Tone::Warning))
                    } else {
                        Some(Badge::new("跨网", Tone::Accent))
                    };
                    let can_kvm_now = has_kvm && can_control() && self.can_add_peer() && !dialing;
                    let mut actions = Vec::new();
                    if let Some((idx, _)) = active_peer {
                        if idx < DISCONNECT_PEER.len() {
                            actions.push(("断开 KVM".to_owned(), DISCONNECT_PEER[idx], true));
                        }
                        if has_desktop {
                            actions.push(("桌面".to_owned(), LAUNCH_DESKTOP_DEVICE[i], false));
                        }
                        actions.push(("排布".to_owned(), OPEN_KVM_PAGE, false));
                    } else {
                        if has_desktop {
                            actions.push(("桌面".to_owned(), LAUNCH_DESKTOP_DEVICE[i], true));
                        }
                        if can_kvm_now {
                            actions.push(("键鼠".to_owned(), CONNECT_DEVICE[i], !has_desktop));
                        }
                        if has_ssh {
                            let label = if has_desktop && !d.services.contains_key("terminal") {
                                "终端"
                            } else {
                                "SSH"
                            };
                            actions.push((
                                label.to_owned(),
                                LAUNCH_SSH_DEVICE[i],
                                !has_desktop && !can_kvm_now,
                            ));
                        }
                    }
                    rows.push(ListRow {
                        title: d.name.clone(),
                        detail,
                        badge,
                        actions,
                    });
                }
                view = view.list_rows(rows);
            } else {
                let mut tiles = Vec::with_capacity(page_items.len());
                for (i, d) in page_items.iter().enumerate() {
                    let is_shared = self.is_shared_device(&d.fingerprint);
                    let has_desktop = self.bus.has_plugin(rf_plugin::PLUGIN_DESKTOP)
                        && Self::device_has_desktop(d);
                    let has_ssh = can_ssh() && self.bus.has_plugin(rf_plugin::PLUGIN_TERMINAL);
                    let has_kvm = Self::device_has_kvm(d);
                    let online = self.prober.online(&d.fingerprint);
                    let addr = rf_personal::preferred_peer_addr(&d.addrs).unwrap_or_default();
                    let active_peer = self.core.as_ref().and_then(|core| {
                        core.lock().ok().and_then(|c| c.peer_summary_by_fp(&d.fingerprint))
                    });
                    let this = active_peer.is_some();
                    let dialing = self.is_dialing(
                        rf_link::Fingerprint::parse(&d.fingerprint).ok(),
                        None,
                    );
                    let replicas = account
                        .as_ref()
                        .and_then(|a| a.device_replicas.get(&d.fingerprint).copied())
                        .unwrap_or(0);
                    let can_kvm_now = has_kvm && can_control() && self.can_add_peer() && !dialing;
                    let (action, secondary_actions) = if let Some((idx, _)) = active_peer {
                        let mut sec = Vec::new();
                        if has_desktop {
                            sec.push(("远程桌面".to_owned(), LAUNCH_DESKTOP_DEVICE[i]));
                        }
                        sec.push(("屏幕排布".to_owned(), OPEN_KVM_PAGE));
                        let disc = (idx < DISCONNECT_PEER.len())
                            .then(|| ("断开 KVM".to_owned(), DISCONNECT_PEER[idx]));
                        (disc, sec)
                    } else if has_desktop {
                        let mut sec = Vec::new();
                        if can_kvm_now {
                            sec.push(("键鼠".to_owned(), CONNECT_DEVICE[i]));
                        }
                        if has_ssh {
                            let label = if !d.services.contains_key("terminal") {
                                "终端"
                            } else {
                                "SSH"
                            };
                            sec.push((label.to_owned(), LAUNCH_SSH_DEVICE[i]));
                        }
                        (
                            Some(("远程桌面".to_owned(), LAUNCH_DESKTOP_DEVICE[i])),
                            sec,
                        )
                    } else if can_kvm_now {
                        let mut sec = Vec::new();
                        if has_ssh {
                            sec.push(("SSH".to_owned(), LAUNCH_SSH_DEVICE[i]));
                        }
                        (Some(("键鼠共享".to_owned(), CONNECT_DEVICE[i])), sec)
                    } else if has_ssh {
                        (Some(("SSH 终端".to_owned(), LAUNCH_SSH_DEVICE[i])), Vec::new())
                    } else {
                        (None, Vec::new())
                    };
                    let parsed_fp = rf_link::Fingerprint::parse(&d.fingerprint).ok();
                    let is_usb = parsed_fp
                        .and_then(rf_session::usb_adb::local_addr_for)
                        .is_some();
                    let dock_ip = parsed_fp
                        .and_then(rf_link::dock::peer_addr)
                        .map(|a| a.ip().to_string());
                    let badge = if this {
                        Some(Badge::new("KVM 中", Tone::Positive))
                    } else if is_usb {
                        Some(Badge::new("USB 直连", Tone::Positive))
                    } else if dock_ip.is_some() && online == Some(true) {
                        Some(Badge::new("Wi-Fi 直连", Tone::Positive))
                    } else if is_shared {
                        Some(Badge::new("共享", Tone::Warning))
                    } else {
                        None
                    };
                    let mut detail = if is_usb {
                        format!("{} · USB 直连", d.os)
                    } else if let Some(ip) = dock_ip.as_deref() {
                        format!("{} · {ip}", d.os)
                    } else if addr.is_empty() {
                        format!("{} · {}", d.os, short_fp_display(&d.fingerprint))
                    } else {
                        format!("{} · {addr}", d.os)
                    };
                    if replicas >= 2 {
                        detail.push_str(&format!(" · {replicas} 备份"));
                    }
                    tiles.push(Tile {
                        kind: DeviceKind::guess(&d.os),
                        title: d.name.clone(),
                        detail,
                        online: if this || is_usb { Some(true) } else { online },
                        badge,
                        chips: Vec::new(),
                        action,
                        secondary_actions,
                        highlight: this,
                    });
                }
                view = view.tiles(tiles);
            }

            if total_pages > 1 {
                let mut pager = Vec::new();
                if page > 0 {
                    pager.push(ToolbarAction::new("← 上一页", PAGE_PREV));
                }
                if page + 1 < total_pages {
                    pager.push(ToolbarAction::primary("下一页 →", PAGE_NEXT));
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

        match account {
            Some(a) if a.enabled && a.accounts.is_empty() && a.synced && self.git_login.is_none() => {
                view = view.notice(
                    Tone::Accent,
                    "登录 Git 平台，即可免服务器跨公网自动互联",
                    "选择常用 Git 平台一键打开浏览器完成授权，同账号设备自动发现；更多平台（Codeberg / 自建 Gitea / 备用账号）可在「设置 → 账号」添加。",
                    None,
                    vec![
                        ("登录 GitHub".to_owned(), LOGIN_GITHUB, true),
                        ("登录 Gitee".to_owned(), LOGIN_GITEE, false),
                        ("登录 GitLab".to_owned(), LOGIN_GITLAB, false),
                        ("检测本机登录".to_owned(), LOGIN_DETECT_LOCAL, false),
                    ],
                );
            }
            Some(a) if a.enabled && !a.accounts.is_empty() && all_peers.is_empty() => {
                view = view.notice(
                    Tone::Neutral,
                    "还没有发现其他在线设备",
                    "在另一台电脑登录同一个 Git 账号（或在「设置 → 账号」加入共享仓库）后自动显示。",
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

    /// 分类设置页：拆分为「常规」「键位」「协同」「账号」「网络」，与宿主设置标签栏自动合并排序。
    pub(crate) fn settings_sections_view(&self) -> Vec<(String, View)> {
        let mut sections = Vec::new();

        // 1. 常规：被控开关（不加重复 section，与远程桌面的「被控与隐私」开关自动合并为同一张卡片）
        if can_share() {
            let sharing = self.agent.listening().is_some();
            let general = View::new().toggle(
                "允许用键鼠控制这台电脑",
                "本人设备直连；其他设备需本机同意",
                sharing,
                TOGGLE_SHARE,
            );
            sections.push(("常规".to_owned(), general));
        }

        // 2. 键位：跨设备控制方案 + 实时对照表 + 修饰键/滚轮微调 + 本机输入风格
        let km = self.cached_keymap;
        let local_os = Os::current();
        let wheel_desc = if km.invert_wheel { "滚轮反转" } else { "滚轮原生" };
        let preview_items = vec![
            Item::Field {
                label: "控制 Win / Linux".to_owned(),
                value: km.preview_for_peer(local_os, Os::Windows),
            },
            Item::Field {
                label: "控制 macOS".to_owned(),
                value: km.preview_for_peer(local_os, Os::MacOs),
            },
            Item::Field {
                label: "滚轮与 Caps Lock".to_owned(),
                value: format!("{wheel_desc}  ·  Caps Lock → {}", km.caps_lock.label()),
            },
        ];
        let mut keymap = View::new()
            .section("跨设备控制键位（远程桌面与键鼠共享实时生效）")
            .toolbar(
                vec![Badge::new(format!("当前：{}", km.profile.label()), Tone::Accent)],
                vec![
                    ToolbarAction::new("智能适配", KM_PROFILE_AUTO)
                        .with_active(km.profile == KeymapProfile::Auto),
                    ToolbarAction::new("统一 Mac", KM_PROFILE_MAC)
                        .with_active(km.profile == KeymapProfile::Mac),
                    ToolbarAction::new("统一 Win", KM_PROFILE_WIN)
                        .with_active(km.profile == KeymapProfile::Windows),
                    ToolbarAction::new("原生直通", KM_PROFILE_NATIVE)
                        .with_active(km.profile == KeymapProfile::Native),
                ],
            )
            .card(Some("实时按键映射对照"), preview_items)
            .section("修饰键与滚轮微调")
            .toggle(
                "互换 Alt/Option 与 Win/⌘",
                "外接跨平台键盘（如 Win 键盘插 Mac 或 Apple 键盘插 Win）时物理位置对齐",
                km.swap_alt_gui,
                KM_SWAP_ALT_GUI,
            )
            .toggle(
                "反转远端垂直滚轮方向",
                "在 Mac 自然滚动与 Windows / Linux 传统滚动之间保持一致手感",
                km.invert_wheel,
                KM_INVERT_WHEEL,
            )
            .toolbar(
                vec![Badge::new(
                    format!("Caps Lock：{}", km.caps_lock.label()),
                    Tone::Neutral,
                )],
                vec![
                    ToolbarAction::new("原生", KM_CAPS_NATIVE)
                        .with_active(km.caps_lock == CapsLockMode::Native),
                    ToolbarAction::new("Ctrl", KM_CAPS_CTRL)
                        .with_active(km.caps_lock == CapsLockMode::Ctrl),
                    ToolbarAction::new("Escape", KM_CAPS_ESC)
                        .with_active(km.caps_lock == CapsLockMode::Escape),
                ],
            )
            .section("本机输入风格（实时改写当前电脑键盘，退出自动还原）");

        let is_desktop = matches!(local_os, Os::MacOs | Os::Windows | Os::Linux);
        if is_desktop {
            let mut local_actions = vec![
                ToolbarAction::new("系统原生", KM_LOCAL_NATIVE)
                    .with_active(km.local_style == LocalKeyStyle::Native),
            ];
            if local_os.is_apple() {
                local_actions.push(
                    ToolbarAction::new("Win 风格 (Ctrl↔⌘)", KM_LOCAL_WIN)
                        .with_active(km.local_style == LocalKeyStyle::Windows),
                );
            } else {
                local_actions.push(
                    ToolbarAction::new("Mac (Ctrl↔Alt)", KM_LOCAL_MAC_ALT)
                        .with_active(km.local_style == LocalKeyStyle::MacAlt),
                );
                local_actions.push(
                    ToolbarAction::new("Mac (Ctrl↔Win)", KM_LOCAL_MAC_GUI)
                        .with_active(km.local_style == LocalKeyStyle::MacGui),
                );
            }
            let backend_hint = match local_os {
                Os::MacOs => "macOS 使用系统 hidutil 内核映射，零延迟；切换回「系统原生」或退出程序即自动还原。",
                Os::Windows => "Windows 使用低级键盘钩子（远控转发期间自动让路，不干扰跨屏）；推荐 Mac (Ctrl↔Alt) 避免误触开始菜单。",
                _ => "Linux 使用 X11 setxkbmap；Wayland 暂不支持全局改写本机键位。",
            };
            keymap = keymap
                .toolbar(
                    vec![Badge::new(
                        format!("本机：{}", km.local_style.label()),
                        if km.local_style == LocalKeyStyle::Native {
                            Tone::Neutral
                        } else {
                            Tone::Positive
                        },
                    )],
                    local_actions,
                )
                .toggle(
                    "将 Alt/⌘ 互换与 Caps Lock 同步应用到本机",
                    "关闭时上述两项仅在控制远端电脑时生效",
                    km.local_apply_extras,
                    KM_LOCAL_EXTRAS,
                )
                .text(backend_hint);
            if let Some(err) = &self.local_keymap_error {
                keymap = keymap.notice(Tone::Warning, "本机键位映射未生效", err.clone(), None, vec![]);
            }
        } else {
            keymap = keymap.text("当前移动/头显系统不允许应用改写本机全局键位；上方「跨设备控制键位」在控制电脑时全部正常生效。");
        }
        sections.push(("键位".to_owned(), keymap));

        // 3. 协同（跨屏体验，与剪贴板/文件插件的「协同」自动合并）
        let dwell_label = match self.cached_dwell_ms {
            0 => "即时（0ms）",
            1..=160 => "推荐（120ms）",
            _ => "强防误触（250ms）",
        };
        let scale_label = format_scale_label(self.cached_pointer_scale);
        let collab = View::new()
            .section("键鼠共享体验")
            .toggle(
                "默认开启远程无缝切屏",
                "电脑不在身边时，鼠标越边自动全屏显示对方画面并继续操作",
                self.cached_remote_screen,
                TOGGLE_REMOTE_SCREEN,
            )
            .toolbar(
                vec![
                    Badge::new(format!("越边防误触：{dwell_label}"), Tone::Accent),
                    Badge::new(format!("鼠标灵敏度：{scale_label}"), Tone::Neutral),
                ],
                vec![
                    ToolbarAction::new("切换越边延时", CYCLE_DWELL),
                    ToolbarAction::new("切换灵敏度", CYCLE_SCALE),
                ],
            );
        sections.push(("协同".to_owned(), collab));

        // 2. 账号（多账号 / 多平台热备故障切换 + 跨账号共享仓库）
        if let Some(personal) = &self.personal {
            let v = personal.view();
            let mut account = View::new().toggle(
                "用 Git 账号同步我的设备",
                "设备目录并行备份到已绑定的 GitHub / Gitee / GitLab / Codeberg / Gitea 仓库",
                v.enabled,
                TOGGLE_ACCOUNT,
            );
            if v.enabled {
                let total_acc = v.accounts.len();
                if total_acc >= 2 && v.healthy_accounts == total_acc {
                    account = account.summary(
                        Badge::new(
                            format!("多活热备正常 · {total_acc}/{total_acc} 通道在线"),
                            Tone::Positive,
                        ),
                        "所有账号与平台并行同步；任一账号限流、被封或平台宕机时，设备发现与跨网连接将自动切换至健康通道",
                    );
                } else if total_acc >= 2 && v.healthy_accounts > 0 {
                    account = account.notice(
                        Tone::Warning,
                        format!("部分通道降级 · {}/{total_acc} 备用通道正常接管", v.healthy_accounts),
                        "异常通道已自动隔离并保留最后设备缓存，其余健康备份通道继续提供跨网打洞与兜底服务。",
                        None,
                        vec![("重试全部通道".to_owned(), SYNC_DEVICES, false)],
                    );
                } else if total_acc == 1 && v.healthy_accounts == 1 {
                    account = account.summary(
                        Badge::new("单通道运行 · 1/1 在线", Tone::Accent),
                        "建议在下方添加同平台备用账号，或加绑 Gitee / GitLab / Codeberg / 自建 Gitea，防止单平台挂掉导致失联",
                    );
                } else if total_acc > 0 && v.healthy_accounts == 0 {
                    account = account.notice(
                        Tone::Negative,
                        format!("全部 {total_acc} 个 Git 通道当前异常"),
                        v.error.clone().unwrap_or_else(|| "请检查网络或访问令牌，或添加新的备用平台通道。".to_owned()),
                        None,
                        vec![("重试同步".to_owned(), SYNC_DEVICES, true)],
                    );
                }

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
                        .take(REMOVE_ACCOUNT.len())
                        .enumerate()
                        .map(|(i, a)| {
                            let platform = if let Some(h) = &a.host {
                                format!("{} · {h}", a.provider.label())
                            } else if a.provider == rf_personal::AccountProvider::Gitea {
                                "Codeberg".to_owned()
                            } else {
                                a.provider.label().to_owned()
                            };
                            let who = if a.login.is_empty() {
                                "待验证".to_owned()
                            } else {
                                a.login.clone()
                            };
                            let title = match &a.label {
                                Some(lbl) => format!("{lbl} · {who} ({platform})"),
                                None => format!("{who} · {platform}"),
                            };
                            let source = if a.from_git {
                                "本机 git / CLI"
                            } else {
                                "令牌备份通道"
                            };
                            let detail = if a.healthy {
                                format!(
                                    "{source} · 已同步 {} 台设备 · 仓库 {}",
                                    a.device_count, a.repo
                                )
                            } else {
                                let err = a
                                    .last_error
                                    .as_deref()
                                    .unwrap_or("暂时不可达");
                                format!(
                                    "异常：{err}（保留缓存 {} 台设备，已自动隔离）",
                                    a.device_count
                                )
                            };
                            let badge = if a.healthy {
                                Badge::new("在线热备", Tone::Positive)
                            } else {
                                Badge::new("通道异常", Tone::Negative)
                            };
                            let rm_act = REMOVE_ACCOUNT[i];
                            ListRow {
                                title,
                                detail,
                                badge: Some(badge),
                                actions: vec![(
                                    if self.is_armed(rm_act) {
                                        "确认移除?"
                                    } else {
                                        "移除"
                                    }
                                    .to_owned(),
                                    rm_act,
                                    false,
                                )],
                            }
                        })
                        .collect();
                    account = account
                        .section(format!("已绑定的 Git 备份通道（{total_acc}）"))
                        .list_rows(account_rows)
                        .toolbar(
                            vec![Badge::new(
                                if v.busy {
                                    "正在并行同步…"
                                } else {
                                    "支持同平台多账号 + 多平台并行热备"
                                },
                                Tone::Neutral,
                            )],
                            vec![
                                ToolbarAction::primary(
                                    if self.add_account_open {
                                        "收起添加表单"
                                    } else {
                                        "+ 添加备用账号 / 平台"
                                    },
                                    TOGGLE_ADD_ACCOUNT,
                                ),
                                ToolbarAction::new("立即全部同步", SYNC_DEVICES),
                            ],
                        );
                }

                account = self.git_login_wizard(account);

                // 始终可展开添加更多同平台备用账号或其他平台，绝不因已有 1 个账号而隐藏入口！
                let show_add_form = (v.accounts.is_empty() && v.synced) || self.add_account_open;
                if show_add_form {
                    account = account
                        .section(if v.accounts.is_empty() {
                            "登录 Git 平台（一键浏览器授权，推荐）"
                        } else {
                            "登录更多账号 / 备用平台（不覆盖已有通道）"
                        })
                        .text(
                            "点击下方平台直接打开浏览器授权页（GitHub / GitLab 自动预填所需权限），生成复制令牌后点「从剪贴板一键登录」即可完成；也可多平台同时登录防挂。",
                        )
                        .toolbar(
                            vec![Badge::new("一键浏览器登录", Tone::Accent)],
                            vec![
                                ToolbarAction::primary("登录 GitHub", LOGIN_GITHUB),
                                ToolbarAction::new("登录 Gitee", LOGIN_GITEE),
                                ToolbarAction::new("登录 GitLab", LOGIN_GITLAB),
                                ToolbarAction::new("登录 Codeberg", LOGIN_CODEBERG),
                                ToolbarAction::new("检测本机 git / gh", LOGIN_DETECT_LOCAL),
                            ],
                        )
                        .section("或手动粘贴个人访问令牌 (PAT) / 接入自建 Git 实例")
                        .secret_field(
                            TOKEN,
                            "个人访问令牌 (PAT)",
                            self.token.clone(),
                            "粘贴令牌按回车智能识别（ghp_/github_pat_/glpat-），或点下方平台按钮",
                            Some(LOGIN_SUBMIT_TOKEN),
                        )
                        .field(
                            BACKUP_LABEL,
                            "通道备注（可选，方便区分主/备账号）",
                            self.backup_label.clone(),
                            "例如 备用GitHub / 码云热备 / 公司内网Gitea",
                            None,
                        )
                        .toolbar(
                            vec![Badge::new("手动绑定", Tone::Neutral)],
                            vec![
                                ToolbarAction::primary("智能识别并登录", LOGIN_SUBMIT_TOKEN),
                                ToolbarAction::new("+ GitHub", USE_GITHUB),
                                ToolbarAction::new("+ Gitee", USE_GITEE),
                                ToolbarAction::new("+ GitLab", USE_GITLAB),
                                ToolbarAction::new("+ Codeberg", USE_CODEBERG),
                            ],
                        )
                        .field(
                            CUSTOM_GIT_URL,
                            "自建 Git 实例地址（支持多个不同域名）",
                            self.custom_git_url.clone(),
                            "例如 https://git.example.com",
                            None,
                        )
                        .toolbar(
                            vec![Badge::new("自建实例", Tone::Neutral)],
                            vec![
                                ToolbarAction::primary("浏览器登录自建 Gitea", LOGIN_CUSTOM_GITEA),
                                ToolbarAction::new("浏览器登录自建 GitLab", LOGIN_CUSTOM_GITLAB),
                                ToolbarAction::new("+ 令牌接入 Gitea", USE_CUSTOM_GITEA),
                                ToolbarAction::new("+ 令牌接入 GitLab", USE_CUSTOM_GITLAB),
                            ],
                        );
                } else if v.accounts.is_empty() {
                    account = account.text("正在检测本机 Git 凭据…");
                }

                if !v.accounts.is_empty() {
                    account = account
                        .section("跨账号共享仓库（通过 Git 协作者权限互联）")
                        .text(
                            "把协作方加入同一个私有仓库（如 alice/rustflows-team、gitee:alice/team 或 slot-1:alice/team）即可跨账号发现、P2P 打洞与 Git 兜底互联；移出协作者即撤销访问。",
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

                    // 账号设备目录管理：展示本人账号内的全部设备记录，自动标记旧/重复影子并支持一键或逐台永久清理。
                    let own_devs = self
                        .personal
                        .as_ref()
                        .map(|p| p.own_devices())
                        .unwrap_or_default();
                    let shadow_map: std::collections::HashMap<String, &'static str> = self
                        .personal
                        .as_ref()
                        .map(|p| {
                            p.stale_shadow_devices()
                                .into_iter()
                                .map(|(d, reason)| (d.fingerprint, reason))
                                .collect()
                        })
                        .unwrap_or_default();
                    if !own_devs.is_empty() {
                        account = account.section(format!(
                            "账号设备记录管理（{} 台，可清理退役或重复记录）",
                            own_devs.len()
                        ));
                        if !shadow_map.is_empty() {
                            account = account.toolbar(
                                vec![Badge::new(
                                    format!("检测到 {} 条旧/重复记录（首页已自动隐藏）", shadow_map.len()),
                                    Tone::Warning,
                                )],
                                vec![ToolbarAction::danger(
                                    if self.is_armed(PRUNE_SHADOW_DEVICES) {
                                        "确认一键清理?".to_owned()
                                    } else {
                                        format!("一键清理 {} 条旧记录", shadow_map.len())
                                    },
                                    PRUNE_SHADOW_DEVICES,
                                )],
                            );
                        }
                        let dev_rows: Vec<ListRow> = own_devs
                            .iter()
                            .take(REMOVE_ACCOUNT_DEVICE.len())
                            .enumerate()
                            .map(|(i, d)| {
                                let short_fp: String = d
                                    .fingerprint
                                    .chars()
                                    .take(12)
                                    .collect::<String>()
                                    .to_ascii_uppercase();
                                let ip_part = rf_personal::preferred_peer_addr(&d.addrs)
                                    .unwrap_or_else(|| "仅跨网".to_owned());
                                let (badge_text, badge_tone) = match shadow_map.get(&d.fingerprint)
                                {
                                    Some(reason) => (*reason, Tone::Warning),
                                    None => ("已同步", Tone::Neutral),
                                };
                                let rm_act = REMOVE_ACCOUNT_DEVICE[i];
                                ListRow {
                                    title: d.name.clone(),
                                    detail: format!("{} · {ip_part} · 指纹 {short_fp}", d.os),
                                    badge: Some(Badge::new(badge_text, badge_tone)),
                                    actions: vec![(
                                        if self.is_armed(rm_act) {
                                            "确认移除?"
                                        } else {
                                            "移除"
                                        }
                                        .to_owned(),
                                        rm_act,
                                        false,
                                    )],
                                }
                            })
                            .collect();
                        account = account.list_rows(dev_rows);
                    }
                }
                if let Some(e) = &v.error
                    && v.healthy_accounts == 0
                    && total_acc == 0
                {
                    account = account.notice(
                        Tone::Negative,
                        "同步设备列表失败",
                        e.clone(),
                        None,
                        vec![],
                    );
                }
            }
            // 设备身份、配对二维码（SAS）与签名策略状态
            let policy_text = self.personal.as_ref().map_or_else(
                || "未启用（本地模式）".to_owned(),
                |p| {
                    let s = p.policy_summary();
                    if s.active {
                        format!(
                            "已启用 v{} · 撤销 {} · 分组 {}",
                            s.revision.unwrap_or(0),
                            s.revoked_count,
                            s.group_count
                        )
                    } else if let Some(err) = s.last_error {
                        format!("告警：{err}")
                    } else {
                        "未启用（标准个人模式）".to_owned()
                    }
                },
            );
            let fp_opt = self
                .identity
                .as_ref()
                .map(|id| id.fingerprint())
                .or_else(|| {
                    self.personal
                        .as_ref()
                        .and_then(|p| rf_link::Fingerprint::parse(&p.me().fingerprint).ok())
                });
            let (fp_label, sas_label, uri_opt) = match fp_opt {
                Some(fp) => {
                    let addrs: Vec<String> = rf_personal::lan_ipv4_addresses()
                        .into_iter()
                        .take(2)
                        .map(|ip| format!("{ip}:47802"))
                        .collect();
                    let uri = rf_link::pairing_uri(fp, &addrs);
                    let sas = rf_link::sas_code(fp, fp).to_string();
                    (fp.to_string(), sas, Some(uri))
                }
                None => ("正在加载…".to_owned(), "—".to_owned(), None),
            };
            let qr_label = if self.pair_qr_open {
                "收起配对二维码"
            } else {
                "显示配对二维码"
            };
            let rotate_label = if self.is_armed(ROTATE_IDENTITY) {
                "确认轮换?"
            } else {
                "轮换设备密钥"
            };
            account = account
                .section("设备身份、配对与策略")
                .card(
                    None,
                    vec![
                        Item::Field {
                            label: "本机设备指纹".to_owned(),
                            value: fp_label,
                        },
                        Item::Field {
                            label: "自检安全码（SAS）".to_owned(),
                            value: format!("{sas_label}（跨设备比对可用 rustflows ctl identity sas <设备>）"),
                        },
                        Item::Field {
                            label: "账号签名策略".to_owned(),
                            value: policy_text,
                        },
                        Item::Field {
                            label: "加密协议套件".to_owned(),
                            value: "默认 INTL TLS 1.3（兼容 v0.4–v0.8）· 已内置 SM2/SM3/SM4 与混合抗降级".to_owned(),
                        },
                    ],
                )
                .toolbar(
                    vec![],
                    vec![
                        ToolbarAction::new(qr_label, TOGGLE_PAIR_QR),
                        ToolbarAction::new("复制配对链接", COPY_PAIR_URI),
                        ToolbarAction::new("复制指纹", COPY_LOCAL_FP),
                        ToolbarAction::danger(rotate_label, ROTATE_IDENTITY),
                    ],
                );
            if self.pair_qr_open {
                account = account.video_with_fit(self.pair_qr_surface.clone(), true);
                if let Some(uri) = uri_opt {
                    account = account.text(format!("配对链接：{uri}"));
                }
            }
            sections.push(("账号".to_owned(), account));
        }

        // 3. 网络（可选自建中继）
        let mut relay = View::new();
        if self.agent.relay_connected() {
            relay = relay.summary(
                Badge::new("中继已就绪", Tone::Positive),
                "直连与 P2P 不可用时自动走端到端加密中继",
            );
        } else {
            relay = relay.summary(
                Badge::new("零服务器模式", Tone::Accent),
                "自动按 局域网/IPv6 直连 → P2P 打洞 → Git 密文通道 连接",
            );
        }
        relay = relay
            .section("自建盲中继服务器（可选）")
            .field(
                RELAY_ADDR,
                "中继服务器地址",
                self.relay_addr.clone(),
                "例如 relay.example.com:47800（留空则仅使用 P2P / Git）",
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
        sections.push(("网络".to_owned(), relay));

        sections
    }
}
