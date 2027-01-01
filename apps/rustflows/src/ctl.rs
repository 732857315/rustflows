//! `rustflows ctl`：面向终端与自动化脚本的远程设备控制命令行。
//!
//! 复用本机 `data_dir()/identity` 设备身份与 `rf_personal::Personal`（只读模式，不改写
//! 主实例在账号目录中发布的服务端口），连接路径与桌面 GUI 一致（局域网直连 → P2P 打洞
//! → 密文中继 → Git 兜底通道），全部经 TLS 1.3 公钥指纹固定认证。

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufWriter, IsTerminal, Read, Write};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rf_codec::tiles::{TILE, TileDecoder};
use rf_core::{ControllerOutput, ControllerSession};
use rf_input::{DisplayId, HidUsage, InputEvent, MouseButton};
use rf_link::{ChannelKind, Fingerprint, Identity, KeyStorageKind, Link, LinkEvent, RelayService};
use rf_personal::{DeviceRecord, Personal};
use rf_platform::{AudioVolume, PlatformBackend, SystemAction};
use rf_proto::msg::CloseReason;
use rf_proto::{Capability, CapabilitySet};
use rf_session::video::{
    CAP_TILES, CAP_TILES_V2, QualityMode, decode_capture_error, decode_h264, decode_privacy_state,
    encode_caps, encode_keyframe_request, encode_pause, encode_privacy_set_persistent,
    encode_quality,
    encode_select,
};
use rf_session::{
    FileBrowserMsg, FileReceiver, GitConnector, KnownPeers, Outbox, Prefs, RelayTarget,
    RemoteDirListing, RemoteSettingsMsg, RemoteSettingsPatch, RemoteSettingsSnapshot,
    SHELL_CHUNK_BYTES, Screen, ShellMsg, SystemCtlMsg, close_text, connect_smart,
    controller_config_for, decode_file_browser, decode_remote_settings, decode_shell,
    decode_system_ctl, encode_delete_req, encode_download_req, encode_list_req, encode_mkdir_req,
    encode_remote_settings_get, encode_remote_settings_update, encode_rename_req,
    encode_set_upload_dir, encode_shell, encode_system_ctl, format_host_port, format_size,
    is_file_ack, is_file_browser_message, is_remote_settings_message, is_shell_message,
    is_system_ctl_message, normalize_addr, prefs_path, wire,
};

use crate::daemon::{DaemonClient, dispatch_tool};
use crate::data_dir;

const DEFAULT_DESKTOP_PORT: u16 = 47802;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
const DEFAULT_OP_TIMEOUT: Duration = Duration::from_secs(15);

const CTL_USAGE: &str = "\
用法：rustflows ctl <子命令> [参数]

设备发现与信息：
  devices [--sync] [--no-probe]     列出账号缓存设备与实时 TLS 1.3 在线状态
  info <设备>                       查询远端版本、系统、显示器数与权限状态
  settings <设备> [get | set 键=值...]
                                    读取或修改远端设备设置（需同账号且远端开启远程修改）

命令行（需同账号且远端开启「允许同账号远程命令行」）：
  exec <设备> [--timeout 毫秒] [--] <命令...>
                                    执行单条远端命令，实时输出并返回远端退出码
  shell <设备> [--cols 列] [--rows 行]
                                    打开交互式远端 PTY 终端（Windows ConPTY / Unix PTY）

画面与键鼠：
  screenshot <设备> <输出.png> [--display 编号] [--timeout 毫秒]
                                    抓取远端完整画面并保存为无损 PNG
  click <设备> <x> <y> [--button left|right|middle] [--double] [--display 编号]
                                    点击远端屏幕（x/y 为像素坐标，或 0..1 归一化坐标）
  move <设备> <x> <y> [--display 编号]
                                    移动远端鼠标指针
  key <设备> <组合键>               发送按键或组合键（如 enter、ctrl+c、cmd+shift+s）
  type <设备> <文本>                依次输入 ASCII 文本（复杂/中文建议先剪贴板粘贴）

文件管理：
  ls <设备> [路径]                  列举远端目录
  get <设备> <远端路径> [本地目录]  下载远端单个文件到本地目录（默认当前目录）
  put <设备> <本地路径> [远端目录]  上传本地文件到远端目录（默认远端下载目录）
  mkdir <设备> <远端路径>           创建远端目录
  rm <设备> <远端路径>              删除远端文件或目录（禁止根目录/盘符）
  mv <设备> <源路径> <目标路径>     重命名或移动远端文件或目录

系统与音量：
  privacy <设备> on|off             开启或关闭远端物理黑屏防窥
  volume <设备> [get|0..100|mute|unmute]
                                    读取或设置远端主输出音量
  lock|sleep|reboot|shutdown|cad <设备>
                                    执行远端系统操作（重启/关机仅限同账号；cad 需 SYSTEM 服务）

身份与策略：
  identity [show|qr|sas <设备>|seal|rotate --yes]
                                    查看本机指纹/配对二维码/SAS 短认证码、迁入密钥库或轮换密钥
  policy [status]                   查看当前账号签名策略状态（版本、撤销数、分组数与防回滚状态）

多设备编排、隧道、浏览器调试与无 OS 裸机（优先自动复用本地 rustflows daemon 连接池）：
  fleet-exec <设备1,设备2...> [--timeout 毫秒] [--] <命令...>
                                    跨多台设备 / 分组并发执行命令并输出结构化 JSON 结果
  tunnel forward <设备> <本地端口> <远端端口> [--host 127.0.0.1]
                                    建立端到端加密正向端口转发（如映射远端 CDP/GDB/数据库）
  tunnel reverse <设备> <远端端口> <本地端口>
                                    建立端到端加密反向隧道（把本机开发服暴露给远端/Quest 3）
  tunnel list | close <编号>        列举或关闭活跃加密隧道
  browser cdp <设备> [--remote-port 9222] [--local-port 0]
                                    通过加密隧道探测远端 Chrome/Edge/WebView CDP 调试地址
  bare attach|serial|gpio|mem|monitor <参数...>
                                    挂载并操控无操作系统裸机设备（UART / GPIO / MMIO / 监视器）
  lease status|pause|resume|pause-device <设备>|resume-device <设备>
                                    查看 AI/SI 租约与审计日志，或执行人类一键接管暂停/恢复

可加前置参数 --json 切换为机器可读 JSON 输出。
<设备> 可填设备名（如 MSI2024，不区分大小写）、角色别名、local、裸机别名、公钥指纹前缀（>=6 位）或 IP[:端口]。";

/// 执行 `rustflows ctl [--json] <args...>`。
pub fn run_ctl(args: &[String]) -> ExitCode {
    let (json_mode, rest_all) = match args.first().map(String::as_str) {
        Some("--json") => (true, args.get(1..).unwrap_or_default()),
        _ => (false, args),
    };
    let Some((sub, rest)) = rest_all.split_first() else {
        println!("{CTL_USAGE}");
        return ExitCode::SUCCESS;
    };
    if matches!(sub.as_str(), "-h" | "--help" | "help") {
        println!("{CTL_USAGE}");
        return ExitCode::SUCCESS;
    }
    match dispatch(sub, rest, json_mode) {
        Ok(code) => code,
        Err(msg) => {
            if json_mode {
                println!("{}", serde_json::json!({ "ok": false, "error": msg }));
            } else {
                eprintln!("rustflows ctl: {msg}");
            }
            ExitCode::FAILURE
        }
    }
}

fn dispatch(sub: &str, args: &[String], json_mode: bool) -> Result<ExitCode, String> {
    if json_mode {
        match sub {
            "devices" => {
                let sync = args.iter().any(|a| a == "--sync");
                let probe = !args.iter().any(|a| a == "--no-probe");
                let v = call_fabric_or_daemon(
                    "fleet_list",
                    serde_json::json!({ "sync": sync, "probe": probe }),
                )?;
                print_json(&v);
                return Ok(ExitCode::SUCCESS);
            }
            "info" => {
                let dev = require_arg(args, 0, "rustflows ctl --json info <设备>")?;
                let v = call_fabric_or_daemon("fleet_info", serde_json::json!({ "device": dev }))?;
                print_json(&v);
                return Ok(ExitCode::SUCCESS);
            }
            _ => {}
        }
    }
    match sub {
        "devices" => cmd_devices(args).map(|()| ExitCode::SUCCESS),
        "info" => cmd_info(args).map(|()| ExitCode::SUCCESS),
        "settings" => cmd_settings(args).map(|()| ExitCode::SUCCESS),
        "exec" => cmd_exec(args),
        "fleet-exec" => cmd_fleet_exec(args),
        "shell" => cmd_shell(args),
        "screenshot" => cmd_screenshot(args).map(|()| ExitCode::SUCCESS),
        "click" => cmd_click(args).map(|()| ExitCode::SUCCESS),
        "move" => cmd_move(args).map(|()| ExitCode::SUCCESS),
        "key" => cmd_key(args).map(|()| ExitCode::SUCCESS),
        "type" => cmd_type(args).map(|()| ExitCode::SUCCESS),
        "ls" => cmd_ls(args).map(|()| ExitCode::SUCCESS),
        "get" => cmd_get(args).map(|()| ExitCode::SUCCESS),
        "put" => cmd_put(args).map(|()| ExitCode::SUCCESS),
        "mkdir" => cmd_mkdir(args).map(|()| ExitCode::SUCCESS),
        "rm" => cmd_rm(args).map(|()| ExitCode::SUCCESS),
        "mv" => cmd_mv(args).map(|()| ExitCode::SUCCESS),
        "privacy" => cmd_privacy(args).map(|()| ExitCode::SUCCESS),
        "volume" => cmd_volume(args).map(|()| ExitCode::SUCCESS),
        "lock" => cmd_system_action(args, SystemAction::LockScreen).map(|()| ExitCode::SUCCESS),
        "sleep" => cmd_system_action(args, SystemAction::Sleep).map(|()| ExitCode::SUCCESS),
        "reboot" => cmd_system_action(args, SystemAction::Reboot).map(|()| ExitCode::SUCCESS),
        "shutdown" => cmd_system_action(args, SystemAction::Shutdown).map(|()| ExitCode::SUCCESS),
        "cad" => cmd_system_action(args, SystemAction::SendSas).map(|()| ExitCode::SUCCESS),
        "identity" => cmd_identity(args).map(|()| ExitCode::SUCCESS),
        "policy" => cmd_policy(args).map(|()| ExitCode::SUCCESS),
        "tunnel" => cmd_tunnel(args).map(|()| ExitCode::SUCCESS),
        "browser" => cmd_browser(args).map(|()| ExitCode::SUCCESS),
        "bare" => cmd_bare(args).map(|()| ExitCode::SUCCESS),
        "lease" => cmd_lease(args).map(|()| ExitCode::SUCCESS),
        other => Err(format!("未知子命令：{other}（运行 rustflows ctl --help 查看用法）")),
    }
}

fn open_personal_readonly(dir: &Path) -> Personal {
    let profile = rf_platform::device_profile();
    let personal = Personal::open(dir, &profile.os_label);
    personal.set_publish_self(false);
    personal
}

fn load_identity(dir: &Path) -> Result<Arc<Identity>, String> {
    rf_session::load_device_identity(&dir.join("identity"))
        .map(|(id, _)| Arc::new(id))
        .map_err(|e| format!("无法加载设备身份：{e}"))
}

fn short_fp(fp: &str) -> &str {
    fp.get(..12).unwrap_or(fp)
}

fn probe_device(dev: &DeviceRecord, local_v4: &[std::net::Ipv4Addr]) -> bool {
    let Ok(fp) = Fingerprint::parse(&dev.fingerprint) else {
        return false;
    };
    if let Some(usb) = rf_session::usb_adb::local_addr_for(fp)
        && rf_link::probe_peer(usb, fp, Duration::from_millis(650))
    {
        return true;
    }
    let port = dev
        .services
        .get("desktop")
        .or_else(|| dev.services.get("kvm"))
        .copied()
        .unwrap_or(DEFAULT_DESKTOP_PORT);
    for raw in rf_personal::sort_peer_addrs_with_local(&dev.addrs, local_v4) {
        let Ok(ip) = raw.parse::<IpAddr>() else {
            continue;
        };
        if ip.is_loopback() || ip.is_unspecified() {
            continue;
        }
        if let IpAddr::V4(v4) = ip
            && local_v4.contains(&v4)
        {
            continue;
        }
        let addr = SocketAddr::new(ip, port);
        if rf_link::probe_peer(addr, fp, Duration::from_millis(800)) {
            return true;
        }
    }
    false
}

fn cmd_devices(args: &[String]) -> Result<(), String> {
    if args.first().map(String::as_str) == Some("remove") {
        let Some(target) = args.get(1) else {
            return Err("用法：rustflows ctl devices remove <指纹前缀或完整64位指纹>".to_owned());
        };
        let dir = data_dir();
        let personal = open_personal_readonly(&dir);
        let removed_fp = personal.remove_device(target)?;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if !personal.view().busy {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if let Some(err) = personal.view().error {
            return Err(format!("移除设备 {} 出现错误：{err}", short_fp(&removed_fp)));
        }
        println!("已从本人账号目录与本地缓存移除设备：{}", short_fp(&removed_fp));
        return Ok(());
    }
    let mut sync = false;
    let mut probe = true;
    for a in args {
        match a.as_str() {
            "--sync" => sync = true,
            "--no-probe" => probe = false,
            other => return Err(format!("未知参数：{other}")),
        }
    }
    let dir = data_dir();
    let personal = open_personal_readonly(&dir);
    if sync {
        personal.sync();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let v = personal.view();
            if v.synced && !v.busy {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    let view = personal.view();
    let me = personal.me();
    println!(
        "本机：{} ({}) 指纹 {}",
        me.name,
        me.os,
        short_fp(&me.fingerprint)
    );
    if view.devices.is_empty() {
        println!("暂无已缓存的其他设备（可加 --sync 强制同步账号目录）。");
        return Ok(());
    }
    let statuses: Vec<Option<bool>> = if probe {
        rf_session::usb_adb::sync_once();
        let local_v4 = Arc::new(rf_personal::lan_ipv4_addresses());
        let handles: Vec<_> = view
            .devices
            .iter()
            .cloned()
            .map(|dev| {
                let lv4 = Arc::clone(&local_v4);
                thread::spawn(move || probe_device(&dev, &lv4))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| Some(h.join().unwrap_or(false)))
            .collect()
    } else {
        vec![None; view.devices.len()]
    };
    let shadow_reasons: std::collections::HashMap<String, &'static str> = personal
        .stale_shadow_devices()
        .into_iter()
        .map(|(d, r)| (d.fingerprint, r))
        .collect();
    println!(
        "{:<18} {:<10} {:<10} {:<14} 地址 / 端口",
        "名称", "状态", "系统", "指纹"
    );
    for (dev, online) in view.devices.iter().zip(statuses) {
        let state = if let Some(reason) = shadow_reasons.get(&dev.fingerprint) {
            *reason
        } else {
            match online {
                Some(true) => "在线",
                Some(false) => "离线",
                None => "-",
            }
        };
        let port = dev
            .services
            .get("desktop")
            .copied()
            .unwrap_or(DEFAULT_DESKTOP_PORT);
        let is_usb = Fingerprint::parse(&dev.fingerprint)
            .ok()
            .and_then(rf_session::usb_adb::local_addr_for)
            .is_some();
        let addr = rf_personal::preferred_peer_addr(&dev.addrs)
            .unwrap_or_else(|| "仅跨网".to_owned());
        let suffix = if is_usb { " (USB 直连)" } else { "" };
        println!(
            "{:<18} {:<10} {:<10} {:<14} {}:{}{}",
            dev.name,
            state,
            dev.os,
            short_fp(&dev.fingerprint),
            addr,
            port,
            suffix
        );
    }
    Ok(())
}

struct PeerTarget {
    label: String,
    targets: Vec<String>,
    expected: Option<Fingerprint>,
    relay: Option<RelayTarget>,
    use_git: bool,
}

fn resolve_peer(dir: &Path, personal: &Personal, spec: &str) -> Result<PeerTarget, String> {
    let q = spec.trim();
    if q.is_empty() {
        return Err("请指定目标设备".to_owned());
    }
    rf_session::usb_adb::sync_once();
    let prefs = Prefs::load(&prefs_path(dir));
    let view = personal.view();
    let lower = q.to_ascii_lowercase();

    // 1. 精确设备名（忽略大小写）
    let mut matched = view
        .devices
        .iter()
        .find(|d| d.name.eq_ignore_ascii_case(q))
        .cloned();

    // 2. 精确指纹或唯一前缀（>= 6 位十六进制）
    if matched.is_none()
        && lower.len() >= 6
        && lower.bytes().all(|b| b.is_ascii_hexdigit())
    {
        let hits: Vec<_> = view
            .devices
            .iter()
            .filter(|d| d.fingerprint.to_ascii_lowercase().starts_with(&lower))
            .cloned()
            .collect();
        if hits.len() == 1 {
            matched = hits.into_iter().next();
        } else if hits.len() > 1 {
            let names: Vec<_> = hits.iter().map(|d| d.name.as_str()).collect();
            return Err(format!("指纹前缀 {q} 匹配到多台设备：{}", names.join("、")));
        }
    }

    if let Some(dev) = matched {
        let fp = Fingerprint::parse(&dev.fingerprint)
            .map_err(|e| format!("设备 {} 指纹无效：{e}", dev.name))?;
        let port = dev
            .services
            .get("desktop")
            .copied()
            .unwrap_or(DEFAULT_DESKTOP_PORT);
        let local_v4 = rf_personal::lan_ipv4_addresses();
        let targets = rf_personal::sort_peer_addrs_with_local(&dev.addrs, &local_v4)
            .into_iter()
            .filter(|a| {
                a.parse::<IpAddr>()
                    .map(|ip| {
                        !ip.is_loopback()
                            && !ip.is_unspecified()
                            && !matches!(ip, IpAddr::V4(v4) if local_v4.contains(&v4))
                    })
                    .unwrap_or(true)
            })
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
        return Ok(PeerTarget {
            label: dev.name,
            targets,
            expected: Some(fp),
            relay,
            use_git: true,
        });
    }

    // 3. 完整 64 位指纹（未在缓存中，经中继/Git 查找）
    if let Ok(fp) = Fingerprint::parse(q) {
        let relay = prefs.relay_addr().map(|addr| RelayTarget {
            addr,
            service: RelayService::Desktop,
            token: prefs.relay_secret(),
        });
        return Ok(PeerTarget {
            label: short_fp(q).to_owned(),
            targets: Vec::new(),
            expected: Some(fp),
            relay,
            use_git: true,
        });
    }

    // 4. 直接 IP / 主机名（查 KnownPeers 固定指纹）
    let addr = normalize_addr(q, DEFAULT_DESKTOP_PORT)
        .ok_or_else(|| format!("未找到设备且无法解析地址：{q}"))?;
    let host = rf_session::host_of(&addr);
    let known = KnownPeers::load(dir.join("devices").join("known.txt"));
    let expected = known.get(host);
    // 提前校验是否至少能解析为套接字地址，避免拼错设备名时等待 DNS 超时。
    let looks_like_addr = addr.parse::<SocketAddr>().is_ok()
        || host.parse::<IpAddr>().is_ok()
        || host.contains('.')
        || host.eq_ignore_ascii_case("localhost")
        || addr.to_socket_addrs().is_ok();
    if !looks_like_addr {
        return Err(format!(
            "未在账号缓存中找到设备「{q}」（运行 rustflows ctl devices --sync 查看）"
        ));
    }
    Ok(PeerTarget {
        label: addr.clone(),
        targets: vec![addr],
        expected,
        relay: None,
        use_git: false,
    })
}

struct CtlSession {
    link: Arc<Link>,
    session: ControllerSession,
    start: Instant,
    granted: CapabilitySet,
    displays: Vec<Screen>,
}

impl CtlSession {
    fn connect(
        peer: &str,
        requested: CapabilitySet,
        timeout: Duration,
    ) -> Result<Self, String> {
        let dir = data_dir();
        let identity = load_identity(&dir)?;
        let personal = open_personal_readonly(&dir);
        let target = resolve_peer(&dir, &personal, peer)?;
        let git_connector: Option<GitConnector> = if target.use_git && target.expected.is_some() {
            let p = personal.clone();
            Some(Box::new(
                move |id: Arc<Identity>,
                      fp: Fingerprint,
                      waker: Option<rf_link::Waker>,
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
            ))
        } else {
            None
        };

        let connecting = connect_smart(
            target.targets,
            target.relay,
            git_connector,
            identity,
            target.expected,
            None,
            String::new(),
        )
        .map_err(|e| format!("发起连接失败：{e}"))?;

        let link = connecting
            .rx
            .recv_timeout(timeout)
            .map_err(|_| format!("连接 {} 超时（{} 秒）", target.label, timeout.as_secs()))?
            .map_err(|e| format!("连接 {} 失败：{e}", target.label))?;
        let link = Arc::new(link);
        let start = Instant::now();
        // 桌面被控端（47802）要求会话包含 View 能力（含 v0.4.x 旧版兼容）；
        // 非截图/隐私命令在激活瞬间立即发送 encode_pause(true)，避免额外推流开销。
        let need_video = requested.contains(Capability::View);
        let session = ControllerSession::new(
            controller_config_for(link.path_kind(), requested.with(Capability::View)),
            0,
        );
        let mut this = Self {
            link,
            session,
            start,
            granted: CapabilitySet::EMPTY,
            displays: Vec::new(),
        };
        this.pump_out();
        let deadline = Instant::now() + timeout;
        let mut consent_warned = false;
        while Instant::now() < deadline {
            if let Some(LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            }) = this.next_event(Duration::from_millis(50))?
                && let Some(screens) = wire::decode_displays(&payload)
            {
                this.displays = screens;
            }
            if this.session.is_active() {
                this.granted = this.session.granted();
                if !need_video && this.granted.contains(Capability::View) {
                    let _ = this.link.send(ChannelKind::Data, encode_pause(true));
                }
                return Ok(this);
            }
            if !consent_warned && this.start.elapsed() >= Duration::from_millis(900) {
                eprintln!("等待远端设备确认连接（同账号免确认设备将自动通过）…");
                consent_warned = true;
            }
        }
        Err(format!("等待 {} 同意会话超时", target.label))
    }

    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    fn pump_out(&mut self) {
        while let Some(out) = self.session.poll_output() {
            match out {
                ControllerOutput::SendControl(m) => wire::send_control(&self.link, &m),
                ControllerOutput::SendInput(m) => wire::send_input(&self.link, &m),
                ControllerOutput::AwaitingConsent => {}
                ControllerOutput::Activated { granted, .. } => {
                    self.granted = granted;
                }
                ControllerOutput::InputReset { .. } | ControllerOutput::Closed { .. } => {}
            }
        }
    }

    fn next_event(&mut self, wait: Duration) -> Result<Option<LinkEvent>, String> {
        let now = self.now_ms();
        if let Some(due) = self.session.poll_timeout()
            && now >= due
        {
            self.session.handle_timeout(now);
            self.pump_out();
            if self.session.is_closed() {
                let reason = self
                    .session
                    .close_reason()
                    .map(close_text)
                    .unwrap_or_else(|| "会话已关闭".to_owned());
                return Err(reason);
            }
        }
        let Some(ev) = self.link.recv_timeout(wait) else {
            return Ok(None);
        };
        match ev {
            LinkEvent::Frame {
                kind: ChannelKind::Control,
                payload,
            } => {
                if let Some(msg) = wire::decode_control(&payload) {
                    self.session.handle_control(self.now_ms(), msg);
                    self.pump_out();
                    if self.session.is_closed() {
                        let reason = self
                            .session
                            .close_reason()
                            .map(close_text)
                            .unwrap_or_else(|| "会话已关闭".to_owned());
                        return Err(reason);
                    }
                }
                Ok(None)
            }
            LinkEvent::Closed(reason) => {
                self.session.transport_lost();
                Err(format!("连接中断：{reason}"))
            }
            other => {
                if let LinkEvent::Frame {
                    kind: ChannelKind::Data,
                    ref payload,
                } = other
                    && let Some(screens) = wire::decode_displays(payload)
                {
                    self.displays = screens;
                }
                Ok(Some(other))
            }
        }
    }

    fn wait_displays(&mut self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        while self.displays.is_empty() && Instant::now() < deadline {
            let _ = self.next_event(Duration::from_millis(30))?;
        }
        Ok(())
    }

    fn send_input(&mut self, ev: InputEvent) -> Result<(), String> {
        self.session
            .send_input(self.now_ms(), ev)
            .map_err(|e| format!("发送输入失败：{e}"))?;
        self.pump_out();
        Ok(())
    }

    fn close(mut self) {
        self.session.close(CloseReason::LocalDisconnect);
        self.pump_out();
        thread::sleep(Duration::from_millis(30));
        self.link.close();
    }
}

fn require_arg<'a>(args: &'a [String], idx: usize, usage: &str) -> Result<&'a str, String> {
    args.get(idx)
        .map(String::as_str)
        .ok_or_else(|| format!("缺少参数，用法：{usage}"))
}

fn cmd_info(args: &[String]) -> Result<(), String> {
    let peer = require_arg(args, 0, "rustflows ctl info <设备>")?;
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY
            .with(Capability::Input)
            .with(Capability::Terminal)
            .with(Capability::DeviceAdmin),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    ctl.link
        .send(ChannelKind::Data, encode_system_ctl(&SystemCtlMsg::InfoReq))
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(LinkEvent::Frame {
            kind: ChannelKind::Data,
            payload,
        }) = ctl.next_event(Duration::from_millis(50))?
            && is_system_ctl_message(&payload)
            && let Some(SystemCtlMsg::InfoResp(json)) = decode_system_ctl(&payload)
        {
            println!("{json}");
            ctl.close();
            return Ok(());
        }
    }
    ctl.close();
    Err("等待远端信息响应超时（对方可能尚未升级至 v0.5.0）".to_owned())
}

fn parse_bool(v: &str) -> Result<bool, String> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => Err(format!("无效布尔值：{other}（请用 1/0 或 on/off）")),
    }
}

fn print_settings(s: &RemoteSettingsSnapshot) {
    let ver = s.version.trim_start_matches('v');
    println!("设备：{} ({}) v{ver}", s.device_name, s.os_label);
    println!("可远程修改：{}", if s.writable { "是" } else { "否" });
    if !s.deny_reason.is_empty() {
        println!("原因：{}", s.deny_reason);
        return;
    }
    println!("  clipboard={}", u8::from(s.clipboard));
    println!("  receive_files={}", u8::from(s.receive_files));
    println!("  swap_shortcut_keys={}", u8::from(s.swap_shortcut_keys));
    println!("  default_view_only={}", u8::from(s.default_view_only));
    println!("  kvm_edge_dwell_ms={}", s.kvm_edge_dwell_ms);
    println!(
        "  autostart_enabled={} (supported={})",
        u8::from(s.autostart_enabled),
        u8::from(s.autostart_supported)
    );
    println!("  autostart_agent={}", u8::from(s.autostart_agent));
    println!("  relay={}", s.relay);
    if let Some(a) = s.auto_accept {
        println!("  auto_accept={}", u8::from(a));
    }
    println!(
        "  privacy_screen_on_remote={}",
        u8::from(s.privacy_screen_on_remote)
    );
    println!(
        "  sleep_display_on_disconnect={}",
        u8::from(s.sleep_display_on_disconnect)
    );
    println!("  allow_remote_shell={}", u8::from(s.allow_remote_shell));
}

fn cmd_settings(args: &[String]) -> Result<(), String> {
    let peer = require_arg(args, 0, "rustflows ctl settings <设备> [get | set 键=值...]")?;
    let mode = args.get(1).map(String::as_str).unwrap_or("get");
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY
            .with(Capability::Input)
            .with(Capability::DeviceAdmin),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    match mode {
        "get" => {
            ctl.link
                .send(ChannelKind::Data, encode_remote_settings_get())
                .map_err(|e| e.to_string())?;
            let deadline = Instant::now() + Duration::from_secs(6);
            while Instant::now() < deadline {
                if let Some(LinkEvent::Frame {
                    kind: ChannelKind::Data,
                    payload,
                }) = ctl.next_event(Duration::from_millis(50))?
                    && is_remote_settings_message(&payload)
                    && let Some(RemoteSettingsMsg::StateResp(snap)) =
                        decode_remote_settings(&payload)
                {
                    print_settings(&snap);
                    ctl.close();
                    return Ok(());
                }
            }
            ctl.close();
            Err("读取远端设置超时".to_owned())
        }
        "set" => {
            let pairs = args.get(2..).unwrap_or_default();
            if pairs.is_empty() {
                ctl.close();
                return Err("请至少提供一个 键=值 参数".to_owned());
            }
            let mut patch = RemoteSettingsPatch::default();
            for pair in pairs {
                let (k, v) = pair
                    .split_once('=')
                    .ok_or_else(|| format!("参数格式应为 键=值：{pair}"))?;
                match k {
                    "clipboard" => patch.clipboard = Some(parse_bool(v)?),
                    "receive_files" => patch.receive_files = Some(parse_bool(v)?),
                    "swap_shortcut_keys" => patch.swap_shortcut_keys = Some(parse_bool(v)?),
                    "default_view_only" => patch.default_view_only = Some(parse_bool(v)?),
                    "kvm_edge_dwell_ms" => {
                        patch.kvm_edge_dwell_ms =
                            Some(v.parse::<u32>().map_err(|_| format!("无效毫秒数：{v}"))?);
                    }
                    "autostart_enabled" => patch.autostart_enabled = Some(parse_bool(v)?),
                    "autostart_agent" => patch.autostart_agent = Some(parse_bool(v)?),
                    "relay" => patch.relay = Some(v.to_owned()),
                    "auto_accept" => patch.auto_accept = Some(parse_bool(v)?),
                    "privacy_screen_on_remote" => {
                        patch.privacy_screen_on_remote = Some(parse_bool(v)?);
                    }
                    "sleep_display_on_disconnect" => {
                        patch.sleep_display_on_disconnect = Some(parse_bool(v)?);
                    }
                    "allow_remote_shell" => patch.allow_remote_shell = Some(parse_bool(v)?),
                    other => return Err(format!("不支持的设置项：{other}")),
                }
            }
            ctl.link
                .send(ChannelKind::Data, encode_remote_settings_update(&patch))
                .map_err(|e| e.to_string())?;
            let deadline = Instant::now() + Duration::from_secs(6);
            while Instant::now() < deadline {
                if let Some(LinkEvent::Frame {
                    kind: ChannelKind::Data,
                    payload,
                }) = ctl.next_event(Duration::from_millis(50))?
                    && is_remote_settings_message(&payload)
                    && let Some(RemoteSettingsMsg::UpdateResp { ok, message, state }) =
                        decode_remote_settings(&payload)
                {
                    if let Some(snap) = &state {
                        print_settings(snap);
                    }
                    ctl.close();
                    if ok {
                        if !message.is_empty() {
                            println!("{message}");
                        }
                        return Ok(());
                    }
                    return Err(message);
                }
            }
            ctl.close();
            Err("修改远端设置超时".to_owned())
        }
        other => {
            ctl.close();
            Err(format!("未知 settings 子操作：{other}（请用 get 或 set）"))
        }
    }
}

fn check_terminal_granted(ctl: &CtlSession, peer: &str) -> Result<(), String> {
    if ctl.granted.contains(Capability::Terminal) {
        return Ok(());
    }
    Err(format!(
        "远端未授予内置命令行权限：请确认双方为同一账号且远端已升级至 v0.5.0+，并在远端「设置 → 常规 → 被控与隐私」开启「允许同账号远程命令行（PTY）」（或执行：rustflows ctl settings {peer} set allow_remote_shell=1）"
    ))
}

fn cmd_exec(args: &[String]) -> Result<ExitCode, String> {
    let peer = require_arg(args, 0, "rustflows ctl exec <设备> [--timeout 毫秒] [--] <命令...>")?;
    let mut timeout = Duration::from_secs(60);
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--timeout" => {
                let raw = require_arg(args, i + 1, "--timeout <毫秒>")?;
                let ms = raw.parse::<u64>().map_err(|_| format!("无效毫秒数：{raw}"))?;
                timeout = Duration::from_millis(ms.max(500));
                i += 2;
            }
            "--" => {
                i += 1;
                break;
            }
            _ => break,
        }
    }
    let cmd_parts = args.get(i..).unwrap_or_default();
    if cmd_parts.is_empty() {
        return Err("请提供要执行的命令".to_owned());
    }
    let command = cmd_parts.join(" ");
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY
            .with(Capability::Terminal)
            .with(Capability::Input),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    if let Err(e) = check_terminal_granted(&ctl, peer) {
        ctl.close();
        return Err(e);
    }
    let id = 1u32;
    ctl.link
        .send(
            ChannelKind::Terminal,
            encode_shell(&ShellMsg::Exec { id, command }),
        )
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    let mut stdout = io::stdout().lock();
    while Instant::now() < deadline {
        if let Some(LinkEvent::Frame {
            kind: ChannelKind::Terminal,
            payload,
        }) = ctl.next_event(Duration::from_millis(30))?
            && is_shell_message(&payload)
            && let Some(msg) = decode_shell(&payload)
        {
            match msg {
                ShellMsg::Stdout { id: mid, data } if mid == id => {
                    let _ = stdout.write_all(&data);
                    let _ = stdout.flush();
                }
                ShellMsg::Exit {
                    id: mid,
                    code,
                    error,
                } if mid == id => {
                    let _ = stdout.flush();
                    drop(stdout);
                    if !error.is_empty() {
                        eprintln!("rustflows ctl exec: {error}");
                    }
                    ctl.close();
                    return Ok(ExitCode::from(if code == 0 {
                        0
                    } else {
                        u8::try_from(code.clamp(1, 255)).unwrap_or(1)
                    }));
                }
                _ => {}
            }
        }
    }
    let _ = ctl
        .link
        .send(ChannelKind::Terminal, encode_shell(&ShellMsg::Close { id }));
    ctl.close();
    Err(format!("远端命令执行超时（{} 秒）", timeout.as_secs()))
}

#[cfg(unix)]
struct RawTermGuard(Option<String>);

#[cfg(unix)]
impl RawTermGuard {
    fn enter() -> Self {
        if !io::stdin().is_terminal() {
            return Self(None);
        }
        let saved = std::process::Command::new("stty")
            .arg("-g")
            .stdin(std::process::Stdio::inherit())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_owned());
        if saved.is_some() {
            let _ = std::process::Command::new("stty")
                .args(["raw", "-echo"])
                .stdin(std::process::Stdio::inherit())
                .status();
        }
        Self(saved)
    }
}

#[cfg(unix)]
impl Drop for RawTermGuard {
    fn drop(&mut self) {
        if let Some(ref saved) = self.0 {
            let _ = std::process::Command::new("stty")
                .arg(saved)
                .stdin(std::process::Stdio::inherit())
                .status();
        }
    }
}

fn cmd_shell(args: &[String]) -> Result<ExitCode, String> {
    let peer = require_arg(args, 0, "rustflows ctl shell <设备> [--cols 列] [--rows 行]")?;
    let mut cols: u16 = 120;
    let mut rows: u16 = 36;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--cols" => {
                cols = require_arg(args, i + 1, "--cols <列>")?
                    .parse::<u16>()
                    .map_err(|_| "无效列数".to_owned())?
                    .clamp(20, 400);
                i += 2;
            }
            "--rows" => {
                rows = require_arg(args, i + 1, "--rows <行>")?
                    .parse::<u16>()
                    .map_err(|_| "无效行数".to_owned())?
                    .clamp(8, 200);
                i += 2;
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY
            .with(Capability::Terminal)
            .with(Capability::Input),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    if let Err(e) = check_terminal_granted(&ctl, peer) {
        ctl.close();
        return Err(e);
    }
    let id = 1u32;
    ctl.link
        .send(
            ChannelKind::Terminal,
            encode_shell(&ShellMsg::OpenPty {
                id,
                cols,
                rows,
                shell: String::new(),
            }),
        )
        .map_err(|e| e.to_string())?;

    #[cfg(unix)]
    let _raw_guard = RawTermGuard::enter();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_in = Arc::clone(&stop);
    let link_in = Arc::clone(&ctl.link);
    let _stdin_thread = thread::Builder::new()
        .name("rf-ctl-stdin".to_owned())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut buf = vec![0u8; SHELL_CHUNK_BYTES.min(4096)];
            while !stop_in.load(Ordering::Acquire) {
                match stdin.read(&mut buf) {
                    Ok(0) => {
                        if !io::stdin().is_terminal() {
                            let _ = link_in.send(
                                ChannelKind::Terminal,
                                encode_shell(&ShellMsg::Stdin {
                                    id,
                                    data: vec![0x04],
                                }),
                            );
                        }
                        break;
                    }
                    Ok(n) => {
                        if link_in
                            .send(
                                ChannelKind::Terminal,
                                encode_shell(&ShellMsg::Stdin {
                                    id,
                                    data: buf[..n].to_vec(),
                                }),
                            )
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

    let auto_reply_dsr = !io::stdin().is_terminal();
    let mut dsr_tail: Vec<u8> = Vec::new();
    let mut stdout = io::stdout().lock();
    let exit_code = loop {
        match ctl.next_event(Duration::from_millis(30)) {
            Ok(Some(LinkEvent::Frame {
                kind: ChannelKind::Terminal,
                payload,
            })) if is_shell_message(&payload) => {
                if let Some(msg) = decode_shell(&payload) {
                    match msg {
                        ShellMsg::Stdout { id: mid, data } if mid == id => {
                            let _ = stdout.write_all(&data);
                            let _ = stdout.flush();
                            if auto_reply_dsr {
                                dsr_tail.extend_from_slice(&data);
                                const QUERIES: &[(&[u8], &[u8])] = &[
                                    (b"\x1b[6n", b"\x1b[1;1R"),
                                    (b"\x1b[?6n", b"\x1b[?1;1R"),
                                    (b"\x1b[5n", b"\x1b[0n"),
                                    (b"\x1b[c", b"\x1b[?1;2c"),
                                    (b"\x1b[0c", b"\x1b[?1;2c"),
                                ];
                                let mut matched_end = 0usize;
                                let mut pos = 0usize;
                                while pos < dsr_tail.len() {
                                    if let Some(&(q, reply)) =
                                        QUERIES.iter().find(|&&(q, _)| dsr_tail[pos..].starts_with(q))
                                    {
                                        let _ = ctl.link.send(
                                            ChannelKind::Terminal,
                                            encode_shell(&ShellMsg::Stdin {
                                                id,
                                                data: reply.to_vec(),
                                            }),
                                        );
                                        pos += q.len();
                                        matched_end = pos;
                                    } else {
                                        pos += 1;
                                    }
                                }
                                let rem = dsr_tail.len().saturating_sub(matched_end);
                                let keep = rem.min(4);
                                let drop_n = dsr_tail.len() - keep;
                                dsr_tail.drain(..drop_n);
                            }
                        }
                        ShellMsg::Exit {
                            id: mid,
                            code,
                            error,
                        } if mid == id => {
                            let _ = stdout.flush();
                            if !error.is_empty() {
                                eprintln!("\r\nrustflows ctl shell: {error}");
                            }
                            break code;
                        }
                        _ => {}
                    }
                }
            }
            Ok(_) => {}
            Err(e) => {
                drop(stdout);
                stop.store(true, Ordering::Release);
                return Err(e);
            }
        }
    };
    drop(stdout);
    stop.store(true, Ordering::Release);
    ctl.close();
    Ok(ExitCode::from(if exit_code == 0 {
        0
    } else {
        u8::try_from(exit_code.clamp(1, 255)).unwrap_or(1)
    }))
}

fn record_tile_coords(packet: &[u8], seen: &mut HashSet<(u16, u16)>) -> Option<(u32, u32)> {
    let v2 = if packet.starts_with(b"RFT2") {
        true
    } else if packet.starts_with(b"RFT1") {
        false
    } else {
        return None;
    };
    if packet.len() < 18 {
        return None;
    }
    let w = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    let h = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
    let count = u16::from_be_bytes([packet[16], packet[17]]);
    let hdr = if v2 { 9usize } else { 8usize };
    let mut at = 18usize;
    for _ in 0..count {
        if packet.len() < at + hdr {
            break;
        }
        let tx = u16::from_be_bytes([packet[at], packet[at + 1]]);
        let ty = u16::from_be_bytes([packet[at + 2], packet[at + 3]]);
        let len_off = if v2 { at + 5 } else { at + 4 };
        let len = u32::from_be_bytes([
            packet[len_off],
            packet[len_off + 1],
            packet[len_off + 2],
            packet[len_off + 3],
        ]) as usize;
        seen.insert((tx, ty));
        at = at.saturating_add(hdr).saturating_add(len);
    }
    Some((w, h))
}

fn write_bgra_png(path: &Path, width: u32, height: u32, bgra: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("无法创建输出目录：{e}"))?;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "画面尺寸溢出".to_owned())?;
    if bgra.len() < expected {
        return Err("画面像素数据不完整".to_owned());
    }
    let mut rgba = Vec::with_capacity(expected);
    for px in bgra[..expected].chunks_exact(4) {
        rgba.extend_from_slice(&[px[2], px[1], px[0], 0xFF]);
    }
    let file = File::create(path).map_err(|e| format!("无法创建 {}：{e}", path.display()))?;
    let mut enc = png::Encoder::new(BufWriter::new(file), width, height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc
        .write_header()
        .map_err(|e| format!("写入 PNG 头失败：{e}"))?;
    writer
        .write_image_data(&rgba)
        .map_err(|e| format!("写入 PNG 数据失败：{e}"))?;
    Ok(())
}

fn cmd_screenshot(args: &[String]) -> Result<(), String> {
    let peer = require_arg(
        args,
        0,
        "rustflows ctl screenshot <设备> <输出.png> [--display 编号] [--timeout 毫秒]",
    )?;
    let out = require_arg(
        args,
        1,
        "rustflows ctl screenshot <设备> <输出.png> [--display 编号] [--timeout 毫秒]",
    )?;
    let mut display: Option<u32> = None;
    let mut timeout = DEFAULT_OP_TIMEOUT;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--display" => {
                display = Some(
                    require_arg(args, i + 1, "--display <编号>")?
                        .parse::<u32>()
                        .map_err(|_| "无效显示器编号".to_owned())?,
                );
                i += 2;
            }
            "--timeout" => {
                let ms = require_arg(args, i + 1, "--timeout <毫秒>")?
                    .parse::<u64>()
                    .map_err(|_| "无效毫秒数".to_owned())?;
                timeout = Duration::from_millis(ms.max(1000));
                i += 2;
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }

    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY.with(Capability::View),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    if !ctl.granted.contains(Capability::View) {
        ctl.close();
        return Err("远端未授予查看屏幕权限".to_owned());
    }
    let _ = ctl
        .link
        .send(ChannelKind::Data, encode_caps(CAP_TILES | CAP_TILES_V2));
    let _ = ctl
        .link
        .send(ChannelKind::Data, encode_quality(QualityMode::Lossless));
    if let Some(d) = display {
        let _ = ctl.link.send(ChannelKind::Data, encode_select(d));
    }
    let _ = ctl.link.send(ChannelKind::Data, encode_keyframe_request());

    let mut decoder = TileDecoder::new();
    let mut h264: Option<Box<dyn rf_platform::VideoDecoder>> = None;
    let mut seen: HashSet<(u16, u16)> = HashSet::new();
    let mut frame_size: Option<(u32, u32)> = None;
    let mut last_packet: Option<Instant> = None;
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        if let Some(ev) = ctl.next_event(Duration::from_millis(30))? {
            match ev {
                LinkEvent::Frame {
                    kind: ChannelKind::Video,
                    payload,
                } => {
                    if let Some((w, h, _, annex_b)) = decode_h264(&payload) {
                        if h264.is_none() {
                            h264 = rf_platform::platform_backend().h264_decoder().ok();
                        }
                        if let Some(dec) = &mut h264
                            && let Ok(Some(frame)) = dec.decode(annex_b)
                            && (frame.width, frame.height) == (w, h)
                        {
                            write_bgra_png(Path::new(out), frame.width, frame.height, &frame.data)?;
                            println!("已保存 {} ({}x{})", out, frame.width, frame.height);
                            ctl.close();
                            return Ok(());
                        }
                    } else if decoder.apply(&payload).is_ok()
                        && let Some(sz) = record_tile_coords(&payload, &mut seen)
                    {
                        if frame_size != Some(sz) {
                            seen.clear();
                            let _ = record_tile_coords(&payload, &mut seen);
                            frame_size = Some(sz);
                        }
                        last_packet = Some(Instant::now());
                        let total = (sz.0.div_ceil(TILE) as usize)
                            .saturating_mul(sz.1.div_ceil(TILE) as usize);
                        if total > 0 && seen.len() >= total {
                            write_bgra_png(Path::new(out), sz.0, sz.1, decoder.pixels())?;
                            println!("已保存 {} ({}x{})", out, sz.0, sz.1);
                            ctl.close();
                            return Ok(());
                        }
                    }
                }
                LinkEvent::Frame {
                    kind: ChannelKind::Data,
                    payload,
                } => {
                    if let Some(err) = decode_capture_error(&payload)
                        && !err.is_empty()
                    {
                        ctl.close();
                        return Err(format!("远端屏幕采集失败：{err}"));
                    }
                }
                _ => {}
            }
        }
        if let (Some((w, h)), Some(lp)) = (frame_size, last_packet)
            && lp.elapsed() >= Duration::from_millis(350)
            && !decoder.pixels().is_empty()
        {
            write_bgra_png(Path::new(out), w, h, decoder.pixels())?;
            println!("已保存 {} ({}x{})", out, w, h);
            ctl.close();
            return Ok(());
        }
    }
    ctl.close();
    Err(format!("等待远端画面超时（{} 秒）", timeout.as_secs()))
}

fn resolve_display_and_norm(
    displays: &[Screen],
    display_id: Option<u32>,
    x: f64,
    y: f64,
) -> Result<(DisplayId, u16, u16), String> {
    let screen = if let Some(id) = display_id {
        displays
            .iter()
            .find(|s| s.id == id)
            .copied()
            .ok_or_else(|| format!("未找到编号为 {id} 的显示器"))?
    } else {
        displays
            .iter()
            .find(|s| s.primary)
            .or_else(|| displays.first())
            .copied()
            .ok_or_else(|| "未收到远端显示器列表".to_owned())?
    };
    let to_u16 = |v: f64, span: f64| -> u16 {
        let ratio = if (0.0..=1.0).contains(&v) && (x <= 1.0 && y <= 1.0) && (x != 0.0 || y != 0.0) {
            v
        } else if span > 1.0 {
            v / (span - 1.0)
        } else {
            0.0
        };
        (ratio.clamp(0.0, 1.0) * f64::from(u16::MAX)).round() as u16
    };
    Ok((
        DisplayId(screen.id),
        to_u16(x, screen.w),
        to_u16(y, screen.h),
    ))
}

fn cmd_move(args: &[String]) -> Result<(), String> {
    let peer = require_arg(args, 0, "rustflows ctl move <设备> <x> <y> [--display 编号]")?;
    let x: f64 = require_arg(args, 1, "x")?
        .parse()
        .map_err(|_| "无效 x 坐标".to_owned())?;
    let y: f64 = require_arg(args, 2, "y")?
        .parse()
        .map_err(|_| "无效 y 坐标".to_owned())?;
    let mut display = None;
    let mut i = 3;
    while i < args.len() {
        if args[i] == "--display" {
            display = Some(
                require_arg(args, i + 1, "--display <编号>")?
                    .parse::<u32>()
                    .map_err(|_| "无效显示器编号".to_owned())?,
            );
            i += 2;
        } else {
            return Err(format!("未知参数：{}", args[i]));
        }
    }
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY.with(Capability::Input),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    if !ctl.granted.contains(Capability::Input) {
        ctl.close();
        return Err("远端未授予输入控制权限".to_owned());
    }
    ctl.wait_displays(Duration::from_secs(3))?;
    let (d, nx, ny) = resolve_display_and_norm(&ctl.displays, display, x, y)?;
    ctl.send_input(InputEvent::PointerAbsolute {
        display: d,
        x: nx,
        y: ny,
    })?;
    ctl.close();
    Ok(())
}

fn cmd_click(args: &[String]) -> Result<(), String> {
    let peer = require_arg(
        args,
        0,
        "rustflows ctl click <设备> <x> <y> [--button left|right|middle] [--double] [--display 编号]",
    )?;
    let x: f64 = require_arg(args, 1, "x")?
        .parse()
        .map_err(|_| "无效 x 坐标".to_owned())?;
    let y: f64 = require_arg(args, 2, "y")?
        .parse()
        .map_err(|_| "无效 y 坐标".to_owned())?;
    let mut button = MouseButton::Left;
    let mut double = false;
    let mut display = None;
    let mut i = 3;
    while i < args.len() {
        match args[i].as_str() {
            "--button" => {
                button = match require_arg(args, i + 1, "--button")?
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "left" | "l" => MouseButton::Left,
                    "right" | "r" => MouseButton::Right,
                    "middle" | "m" => MouseButton::Middle,
                    other => return Err(format!("无效鼠标按键：{other}")),
                };
                i += 2;
            }
            "--double" => {
                double = true;
                i += 1;
            }
            "--display" => {
                display = Some(
                    require_arg(args, i + 1, "--display <编号>")?
                        .parse::<u32>()
                        .map_err(|_| "无效显示器编号".to_owned())?,
                );
                i += 2;
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY.with(Capability::Input),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    if !ctl.granted.contains(Capability::Input) {
        ctl.close();
        return Err("远端未授予输入控制权限".to_owned());
    }
    ctl.wait_displays(Duration::from_secs(3))?;
    let (d, nx, ny) = resolve_display_and_norm(&ctl.displays, display, x, y)?;
    ctl.send_input(InputEvent::PointerAbsolute {
        display: d,
        x: nx,
        y: ny,
    })?;
    thread::sleep(Duration::from_millis(20));
    let taps = if double { 2 } else { 1 };
    for _ in 0..taps {
        ctl.send_input(InputEvent::button_down(button))?;
        thread::sleep(Duration::from_millis(25));
        ctl.send_input(InputEvent::Button {
            button,
            pressed: false,
        })?;
        if double {
            thread::sleep(Duration::from_millis(50));
        }
    }
    ctl.close();
    Ok(())
}

fn parse_hid_token(tok: &str) -> Option<HidUsage> {
    let t = tok.trim().to_ascii_lowercase();
    let code: u16 = match t.as_str() {
        "ctrl" | "control" | "lctrl" => 0xE0,
        "shift" | "lshift" => 0xE1,
        "alt" | "option" | "lalt" => 0xE2,
        "cmd" | "command" | "win" | "super" | "meta" | "gui" | "lgui" => 0xE3,
        "rctrl" => 0xE4,
        "rshift" => 0xE5,
        "ralt" => 0xE6,
        "rgui" => 0xE7,
        "enter" | "return" | "ret" => 0x28,
        "esc" | "escape" => 0x29,
        "backspace" | "bs" => 0x2A,
        "tab" => 0x2B,
        "space" => 0x2C,
        "minus" | "-" => 0x2D,
        "equal" | "equals" | "=" => 0x2E,
        "[" => 0x2F,
        "]" => 0x30,
        "\\" => 0x31,
        ";" => 0x33,
        "'" => 0x34,
        "`" => 0x35,
        "," => 0x36,
        "." => 0x37,
        "/" => 0x38,
        "caps" | "capslock" => 0x39,
        "insert" | "ins" => 0x49,
        "home" => 0x4A,
        "pageup" | "pgup" => 0x4B,
        "delete" | "del" => 0x4C,
        "end" => 0x4D,
        "pagedown" | "pgdn" => 0x4E,
        "right" => 0x4F,
        "left" => 0x50,
        "down" => 0x51,
        "up" => 0x52,
        "printscreen" | "prtsc" => 0x46,
        "scrolllock" => 0x47,
        "pause" => 0x48,
        "numlock" => 0x53,
        "kpdivide" => 0x54,
        "kpmultiply" => 0x55,
        "kpminus" => 0x56,
        "kpplus" => 0x57,
        "kpenter" => 0x58,
        "kp1" => 0x59,
        "kp2" => 0x5A,
        "kp3" => 0x5B,
        "kp4" => 0x5C,
        "kp5" => 0x5D,
        "kp6" => 0x5E,
        "kp7" => 0x5F,
        "kp8" => 0x60,
        "kp9" => 0x61,
        "kp0" => 0x62,
        "kpdecimal" => 0x63,
        "menu" => 0x65,
        "kpequal" => 0x67,
        "kpcomma" => 0x85,
        "0" => 0x27,
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            match b {
                b'a'..=b'z' => 0x04 + u16::from(b - b'a'),
                b'1'..=b'9' => 0x1E + u16::from(b - b'1'),
                _ => return None,
            }
        }
        s if s.starts_with('f') && s.len() <= 3 => {
            let n: u16 = s[1..].parse().ok()?;
            match n {
                1..=12 => 0x3A + (n - 1),
                13..=24 => 0x68 + (n - 13),
                _ => return None,
            }
        }
        s if s.starts_with("0x") => u16::from_str_radix(&s[2..], 16).ok()?,
        _ => return None,
    };
    HidUsage::new(code).ok()
}

fn ascii_to_hid(ch: char) -> Option<(bool, HidUsage)> {
    let (shift, code): (bool, u16) = match ch {
        'a'..='z' => (false, 0x04 + u16::from(ch as u8 - b'a')),
        'A'..='Z' => (true, 0x04 + u16::from(ch as u8 - b'A')),
        '1'..='9' => (false, 0x1E + u16::from(ch as u8 - b'1')),
        '0' => (false, 0x27),
        '!' => (true, 0x1E),
        '@' => (true, 0x1F),
        '#' => (true, 0x20),
        '$' => (true, 0x21),
        '%' => (true, 0x22),
        '^' => (true, 0x23),
        '&' => (true, 0x24),
        '*' => (true, 0x25),
        '(' => (true, 0x26),
        ')' => (true, 0x27),
        '\n' | '\r' => (false, 0x28),
        '\t' => (false, 0x2B),
        ' ' => (false, 0x2C),
        '-' => (false, 0x2D),
        '_' => (true, 0x2D),
        '=' => (false, 0x2E),
        '+' => (true, 0x2E),
        '[' => (false, 0x2F),
        '{' => (true, 0x2F),
        ']' => (false, 0x30),
        '}' => (true, 0x30),
        '\\' => (false, 0x31),
        '|' => (true, 0x31),
        ';' => (false, 0x33),
        ':' => (true, 0x33),
        '\'' => (false, 0x34),
        '"' => (true, 0x34),
        '`' => (false, 0x35),
        '~' => (true, 0x35),
        ',' => (false, 0x36),
        '<' => (true, 0x36),
        '.' => (false, 0x37),
        '>' => (true, 0x37),
        '/' => (false, 0x38),
        '?' => (true, 0x38),
        _ => return None,
    };
    Some((shift, HidUsage::new(code).ok()?))
}

#[test]
fn ctl_keyboard_names_and_printable_ascii_cover_the_full_layout() {
    for (i, usage) in (1..=24).zip((0x3A..=0x45).chain(0x68..=0x73)) {
        assert_eq!(parse_hid_token(&format!("F{i}")).unwrap().get(), usage);
    }
    for (i, usage) in (1..=9).chain([0]).zip(0x59..=0x62) {
        assert_eq!(parse_hid_token(&format!("kp{i}")).unwrap().get(), usage);
    }
    for token in ["f0", "f25", "kp10", "0xFFFF"] {
        assert!(parse_hid_token(token).is_none());
    }
    let mut layout = HashSet::new();
    for ch in ' '..='~' {
        assert!(layout.insert(ascii_to_hid(ch).unwrap()), "{ch}");
    }
}

fn cmd_key(args: &[String]) -> Result<(), String> {
    let peer = require_arg(args, 0, "rustflows ctl key <设备> <组合键>")?;
    let combo = require_arg(args, 1, "rustflows ctl key <设备> <组合键>")?;
    let mut keys = Vec::new();
    for part in combo.split('+') {
        let u = parse_hid_token(part).ok_or_else(|| format!("无法识别的按键：{part}"))?;
        keys.push(u);
    }
    if keys.is_empty() {
        return Err("组合键不能为空".to_owned());
    }
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY.with(Capability::Input),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    if !ctl.granted.contains(Capability::Input) {
        ctl.close();
        return Err("远端未授予输入控制权限".to_owned());
    }
    for &u in &keys {
        ctl.send_input(InputEvent::key_down(u))?;
        thread::sleep(Duration::from_millis(12));
    }
    thread::sleep(Duration::from_millis(25));
    for &u in keys.iter().rev() {
        ctl.send_input(InputEvent::key_up(u))?;
        thread::sleep(Duration::from_millis(12));
    }
    ctl.close();
    Ok(())
}

fn cmd_type(args: &[String]) -> Result<(), String> {
    let peer = require_arg(args, 0, "rustflows ctl type <设备> <文本>")?;
    let text = args.get(1..).unwrap_or_default().join(" ");
    if text.is_empty() {
        return Err("输入文本不能为空".to_owned());
    }
    let mut seq = Vec::with_capacity(text.len());
    for ch in text.chars() {
        let pair = ascii_to_hid(ch).ok_or_else(|| {
            format!("字符「{ch}」不支持直接 HID 键入（目前支持标准 ASCII）")
        })?;
        seq.push(pair);
    }
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY.with(Capability::Input),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    if !ctl.granted.contains(Capability::Input) {
        ctl.close();
        return Err("远端未授予输入控制权限".to_owned());
    }
    for (shift, usage) in seq {
        if shift {
            ctl.send_input(InputEvent::key_down(HidUsage::LEFT_SHIFT))?;
        }
        ctl.send_input(InputEvent::key_down(usage))?;
        thread::sleep(Duration::from_millis(8));
        ctl.send_input(InputEvent::key_up(usage))?;
        if shift {
            ctl.send_input(InputEvent::key_up(HidUsage::LEFT_SHIFT))?;
        }
        thread::sleep(Duration::from_millis(10));
    }
    ctl.close();
    Ok(())
}

fn print_listing(listing: &RemoteDirListing) -> Result<(), String> {
    if let Some(err) = &listing.error {
        return Err(err.clone());
    }
    println!("{}", listing.path);
    for e in &listing.entries {
        if e.is_dir {
            println!("  [DIR]  {}/", e.name);
        } else {
            println!("  {:>10}  {}", format_size(e.size), e.name);
        }
    }
    Ok(())
}

fn cmd_ls(args: &[String]) -> Result<(), String> {
    let peer = require_arg(args, 0, "rustflows ctl ls <设备> [路径]")?;
    let path = args.get(1).map(String::as_str).unwrap_or("");
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY.with(Capability::FileOut),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    if !ctl.granted.contains(Capability::FileOut) {
        ctl.close();
        return Err("远端未授予读取文件权限".to_owned());
    }
    ctl.link
        .send(ChannelKind::Data, encode_list_req(path))
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + DEFAULT_OP_TIMEOUT;
    while Instant::now() < deadline {
        if let Some(LinkEvent::Frame {
            kind: ChannelKind::Data,
            payload,
        }) = ctl.next_event(Duration::from_millis(50))?
            && is_file_browser_message(&payload)
            && let Some(FileBrowserMsg::ListResp(listing)) = decode_file_browser(&payload)
        {
            ctl.close();
            return print_listing(&listing);
        }
    }
    ctl.close();
    Err("读取远端目录超时".to_owned())
}

fn wait_fb_op(ctl: &mut CtlSession, expected_op: u8, timeout: Duration) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(LinkEvent::Frame {
            kind: ChannelKind::Data,
            payload,
        }) = ctl.next_event(Duration::from_millis(40))?
            && is_file_browser_message(&payload)
            && let Some(FileBrowserMsg::OpResp { ok, op, message }) = decode_file_browser(&payload)
            && op == expected_op
        {
            return if ok { Ok(message) } else { Err(message) };
        }
    }
    Err("等待远端文件操作响应超时".to_owned())
}

fn cmd_mkdir(args: &[String]) -> Result<(), String> {
    let peer = require_arg(args, 0, "rustflows ctl mkdir <设备> <远端路径>")?;
    let path = require_arg(args, 1, "rustflows ctl mkdir <设备> <远端路径>")?;
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY.with(Capability::FileIn),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    if !ctl.granted.contains(Capability::FileIn) {
        ctl.close();
        return Err("远端未授予写入文件权限".to_owned());
    }
    ctl.link
        .send(ChannelKind::Data, encode_mkdir_req(path))
        .map_err(|e| e.to_string())?;
    let res = wait_fb_op(&mut ctl, rf_session::OP_MKDIR_REQ, DEFAULT_OP_TIMEOUT);
    ctl.close();
    let msg = res?;
    println!("{msg}");
    Ok(())
}

fn cmd_rm(args: &[String]) -> Result<(), String> {
    let peer = require_arg(args, 0, "rustflows ctl rm <设备> <远端路径>")?;
    let path = require_arg(args, 1, "rustflows ctl rm <设备> <远端路径>")?;
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY.with(Capability::FileIn),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    if !ctl.granted.contains(Capability::FileIn) {
        ctl.close();
        return Err("远端未授予写入文件权限".to_owned());
    }
    ctl.link
        .send(ChannelKind::Data, encode_delete_req(path))
        .map_err(|e| e.to_string())?;
    let res = wait_fb_op(&mut ctl, rf_session::OP_DELETE_REQ, DEFAULT_OP_TIMEOUT);
    ctl.close();
    let msg = res?;
    println!("{msg}");
    Ok(())
}

fn cmd_mv(args: &[String]) -> Result<(), String> {
    let peer = require_arg(args, 0, "rustflows ctl mv <设备> <源路径> <目标路径>")?;
    let from = require_arg(args, 1, "rustflows ctl mv <设备> <源路径> <目标路径>")?;
    let to = require_arg(args, 2, "rustflows ctl mv <设备> <源路径> <目标路径>")?;
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY.with(Capability::FileIn),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    if !ctl.granted.contains(Capability::FileIn) {
        ctl.close();
        return Err("远端未授予写入文件权限".to_owned());
    }
    ctl.link
        .send(ChannelKind::Data, encode_rename_req(from, to))
        .map_err(|e| e.to_string())?;
    let res = wait_fb_op(&mut ctl, rf_session::OP_RENAME_REQ, DEFAULT_OP_TIMEOUT);
    ctl.close();
    let msg = res?;
    println!("{msg}");
    Ok(())
}

fn cmd_get(args: &[String]) -> Result<(), String> {
    let peer = require_arg(args, 0, "rustflows ctl get <设备> <远端路径> [本地目录]")?;
    let remote = require_arg(args, 1, "rustflows ctl get <设备> <远端路径> [本地目录]")?;
    let local_dir = args
        .get(2)
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY.with(Capability::FileOut),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    if !ctl.granted.contains(Capability::FileOut) {
        ctl.close();
        return Err("远端未授予读取文件权限".to_owned());
    }
    let mut receiver = FileReceiver::new(local_dir);
    ctl.link
        .send(ChannelKind::Data, encode_download_req(remote))
        .map_err(|e| e.to_string())?;
    let mut last_activity = Instant::now();
    while last_activity.elapsed() < Duration::from_secs(30) {
        if let Some(ev) = ctl.next_event(Duration::from_millis(40))? {
            match ev {
                LinkEvent::Frame {
                    kind: ChannelKind::File,
                    payload,
                } => {
                    last_activity = Instant::now();
                    if let Some(ack) = receiver.on_message(&payload) {
                        let _ = ctl.link.send(ChannelKind::Data, ack);
                    }
                    if let Some(saved) = receiver.saved.pop() {
                        println!("已下载：{}", saved.display());
                        ctl.close();
                        return Ok(());
                    }
                    if let Some((name, reason)) = receiver.failed.pop() {
                        ctl.close();
                        return Err(format!("下载 {name} 失败：{reason}"));
                    }
                }
                LinkEvent::Frame {
                    kind: ChannelKind::Data,
                    payload,
                } if is_file_browser_message(&payload) => {
                    if let Some(FileBrowserMsg::OpResp { ok: false, message, .. }) =
                        decode_file_browser(&payload)
                    {
                        ctl.close();
                        return Err(message);
                    }
                }
                _ => {}
            }
        }
    }
    ctl.close();
    Err("下载超时或未收到文件数据".to_owned())
}

fn cmd_put(args: &[String]) -> Result<(), String> {
    let peer = require_arg(args, 0, "rustflows ctl put <设备> <本地路径> [远端目录]")?;
    let local = PathBuf::from(require_arg(
        args,
        1,
        "rustflows ctl put <设备> <本地路径> [远端目录]",
    )?);
    if !local.is_file() {
        return Err(format!("本地文件不存在：{}", local.display()));
    }
    let total_size = std::fs::metadata(&local).map(|m| m.len()).unwrap_or(0);
    let remote_dir = args.get(2).map(String::as_str);
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY.with(Capability::FileIn),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    if !ctl.granted.contains(Capability::FileIn) {
        ctl.close();
        return Err("远端未授予写入文件权限".to_owned());
    }
    if let Some(dir) = remote_dir {
        ctl.link
            .send(ChannelKind::Data, encode_set_upload_dir(dir))
            .map_err(|e| e.to_string())?;
        if let Err(e) = wait_fb_op(&mut ctl, rf_session::OP_SET_UPLOAD_DIR, DEFAULT_OP_TIMEOUT) {
            ctl.close();
            return Err(e);
        }
    }
    let mut outbox = Outbox::default();
    outbox
        .send(Arc::clone(&ctl.link), &local)
        .map_err(|e| format!("无法发送文件：{e}"))?;
    let mut last_activity = Instant::now();
    let mut last_sent = 0u64;
    while last_activity.elapsed() < Duration::from_secs(60) {
        if let Some(LinkEvent::Frame {
            kind: ChannelKind::Data,
            payload,
        }) = ctl.next_event(Duration::from_millis(40))?
            && is_file_ack(&payload)
        {
            outbox.on_ack(&payload);
            last_activity = Instant::now();
        }
        let mut all_done = true;
        for item in outbox.active() {
            if let Some(err) = item.error() {
                ctl.close();
                return Err(format!("上传失败：{err}"));
            }
            if item.sent() != last_sent {
                last_sent = item.sent();
                last_activity = Instant::now();
            }
            if !item.finished() {
                all_done = false;
            }
        }
        if all_done {
            println!("已上传：{}（{}）", local.display(), format_size(total_size.max(last_sent)));
            ctl.close();
            return Ok(());
        }
    }
    ctl.close();
    Err("上传超时".to_owned())
}

fn cmd_privacy(args: &[String]) -> Result<(), String> {
    let peer = require_arg(args, 0, "rustflows ctl privacy <设备> on|off")?;
    let enabled = parse_bool(require_arg(args, 1, "rustflows ctl privacy <设备> on|off")?)?;
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY
            .with(Capability::View)
            .with(Capability::Input),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    // 先消耗会话激活瞬间由被控端自动推送的初始隐私状态帧，避免误将其当作本次切换指令的回执。
    let drain_until = Instant::now() + Duration::from_millis(120);
    while Instant::now() < drain_until {
        match ctl.next_event(Duration::from_millis(20))? {
            Some(LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            }) if decode_privacy_state(&payload).is_some() => break,
            _ => {}
        }
    }
    ctl.link
        .send(ChannelKind::Data, encode_privacy_set_persistent(enabled))
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if let Some(LinkEvent::Frame {
            kind: ChannelKind::Data,
            payload,
        }) = ctl.next_event(Duration::from_millis(40))?
            && let Some((supported, active)) = decode_privacy_state(&payload)
        {
            ctl.close();
            if !supported {
                return Err("远端系统不支持隐私黑屏防窥".to_owned());
            }
            if active != enabled {
                return Err(format!(
                    "远端未能切换隐私黑屏至目标状态（当前：{}）",
                    if active { "已开启" } else { "已关闭" }
                ));
            }
            println!("隐私黑屏：{}", if active { "已开启" } else { "已关闭" });
            return Ok(());
        }
    }
    ctl.close();
    Err("等待远端隐私黑屏状态反馈超时".to_owned())
}

fn print_volume(v: AudioVolume) {
    println!(
        "音量：{}%{}",
        v.percent,
        if v.muted { "（已静音）" } else { "" }
    );
}

fn cmd_volume(args: &[String]) -> Result<(), String> {
    let peer = require_arg(
        args,
        0,
        "rustflows ctl volume <设备> [get|0..100|mute|unmute]",
    )?;
    let arg = args.get(1).map(String::as_str).unwrap_or("get");
    let msg = match arg.to_ascii_lowercase().as_str() {
        "get" => SystemCtlMsg::VolumeGetReq,
        "mute" => SystemCtlMsg::VolumeSetReq {
            percent: None,
            muted: Some(true),
        },
        "unmute" => SystemCtlMsg::VolumeSetReq {
            percent: None,
            muted: Some(false),
        },
        other => {
            let pct = other
                .trim_end_matches('%')
                .parse::<u8>()
                .map_err(|_| format!("无效音量参数：{other}（请用 get、0..100、mute 或 unmute）"))?
                .min(100);
            SystemCtlMsg::VolumeSetReq {
                percent: Some(pct),
                muted: None,
            }
        }
    };
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY.with(Capability::Input),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    ctl.link
        .send(ChannelKind::Data, encode_system_ctl(&msg))
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(LinkEvent::Frame {
            kind: ChannelKind::Data,
            payload,
        }) = ctl.next_event(Duration::from_millis(40))?
            && is_system_ctl_message(&payload)
            && let Some(SystemCtlMsg::VolumeResp {
                ok,
                volume,
                message,
            }) = decode_system_ctl(&payload)
        {
            ctl.close();
            if ok {
                print_volume(volume);
                return Ok(());
            }
            return Err(message);
        }
    }
    ctl.close();
    Err("等待远端音量响应超时".to_owned())
}

fn cmd_system_action(args: &[String], action: SystemAction) -> Result<(), String> {
    let peer = require_arg(args, 0, "rustflows ctl <lock|sleep|reboot|shutdown|cad> <设备>")?;
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY
            .with(Capability::Input)
            .with(Capability::DeviceAdmin),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    ctl.link
        .send(
            ChannelKind::Data,
            encode_system_ctl(&SystemCtlMsg::ActionReq(action)),
        )
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if let Some(LinkEvent::Frame {
            kind: ChannelKind::Data,
            payload,
        }) = ctl.next_event(Duration::from_millis(40))?
            && is_system_ctl_message(&payload)
            && let Some(SystemCtlMsg::ActionResp { ok, message, .. }) = decode_system_ctl(&payload)
        {
            ctl.close();
            return if ok {
                println!("{message}");
                Ok(())
            } else {
                Err(message)
            };
        }
    }
    ctl.close();
    Err(format!("等待远端执行「{}」响应超时", action.label()))
}

fn storage_kind_label(kind: KeyStorageKind) -> &'static str {
    match kind {
        KeyStorageKind::Keychain => "系统钥匙串（macOS Keychain / Linux Secret Service）",
        KeyStorageKind::SealedFile => "平台密封文件（Windows DPAPI，device.key.sealed）",
        KeyStorageKind::PlainFile => "本地受限文件（0600，device.key.der）",
    }
}

fn local_pairing_addrs() -> Vec<String> {
    rf_personal::lan_ipv4_addresses()
        .into_iter()
        .take(2)
        .map(|ip| format!("{ip}:{DEFAULT_DESKTOP_PORT}"))
        .collect()
}

fn cmd_identity(args: &[String]) -> Result<(), String> {
    let dir = data_dir();
    let id_dir = dir.join("identity");
    let action = args.first().map(String::as_str).unwrap_or("show");
    match action {
        "show" => {
            let (id, kind) = rf_session::load_device_identity(&id_dir)
                .map_err(|e| format!("无法加载设备身份：{e}"))?;
            let fp = id.fingerprint();
            let addrs = local_pairing_addrs();
            let uri = rf_link::pairing_uri(fp, &addrs);
            let self_sas = rf_link::sas_code(fp, fp);
            println!("设备指纹（分组）：{fp}");
            println!("设备指纹（HEX） ：{}", id.fingerprint_hex());
            println!("私钥存储方式    ：{}", storage_kind_label(kind));
            println!("自检安全码      ：{self_sas}");
            println!("配对 URI        ：{uri}");
            println!("默认加密套件    ：intl-tls13-v1（兼容 v0.4–v0.8；已内置 SM2/SM3/SM4 与混合抗降级协商）");
            Ok(())
        }
        "qr" => {
            let (id, _) = rf_session::load_device_identity(&id_dir)
                .map_err(|e| format!("无法加载设备身份：{e}"))?;
            let addrs = local_pairing_addrs();
            let uri = rf_link::pairing_uri(id.fingerprint(), &addrs);
            let qr = rf_link::render_qr_unicode(&uri)
                .map_err(|e| format!("生成配对二维码失败：{e}"))?;
            println!("{uri}\n");
            println!("{qr}");
            Ok(())
        }
        "sas" => {
            let peer_spec = require_arg(args, 1, "rustflows ctl identity sas <设备>")?;
            let (id, _) = rf_session::load_device_identity(&id_dir)
                .map_err(|e| format!("无法加载设备身份：{e}"))?;
            let personal = open_personal_readonly(&dir);
            let peer = resolve_peer(&dir, &personal, peer_spec)?;
            let peer_fp = peer.expected.ok_or_else(|| {
                format!("设备「{}」尚未记录公钥指纹，无法计算 SAS 安全码", peer.label)
            })?;
            let sas = rf_link::sas_code(id.fingerprint(), peer_fp);
            println!("对端设备  ：{}", peer.label);
            println!("对端指纹  ：{peer_fp}");
            println!("SAS 安全码：{sas}");
            Ok(())
        }
        "seal" => {
            #[cfg(target_os = "windows")]
            let res = Identity::load_or_create_with_seal(
                &id_dir,
                rf_platform::protect_local_secret,
                rf_platform::unprotect_local_secret,
            );
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            let res = Identity::load_or_create_with_store(
                &id_dir,
                "device-primary",
                &rf_link::OsKeyStore::default(),
            );
            #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
            let res: Result<(Identity, KeyStorageKind), rf_link::LinkError> =
                Err(rf_link::LinkError::Identity("当前平台不支持 CLI 密钥库迁移".to_owned()));
            let (id, kind) = res.map_err(|e| format!("迁移私钥失败：{e}"))?;
            println!("设备指纹    ：{}", id.fingerprint_hex());
            println!("当前存储方式：{}", storage_kind_label(kind));
            if kind == KeyStorageKind::Keychain {
                println!("提示：后续启动请设置环境变量 RUSTFLOWS_KEYCHAIN=1 以从系统钥匙串加载私钥。");
            }
            if kind == KeyStorageKind::SealedFile {
                println!("提示：DPAPI 绑定当前 Windows 登录用户；若与 SYSTEM 服务共享同一数据目录，请保持明文或为服务单独指定 --data-dir。");
            }
            Ok(())
        }
        "rotate" => {
            if !args.iter().skip(1).any(|a| a == "--yes") {
                return Err(
                    "轮换设备密钥将生成新的公钥指纹，现有已配对/白名单设备需重新信任。\n如确认执行，请运行：rustflows ctl identity rotate --yes".to_owned(),
                );
            }
            let (new_id, old_fp) = Identity::rotate(&id_dir)
                .map_err(|e| format!("轮换设备密钥失败：{e}"))?;
            if let Some(old) = old_fp {
                println!("旧指纹：{old}");
            }
            println!("新指纹：{}", new_id.fingerprint());
            println!("已完成轮换；请重启正在运行的 RustFlows 应用以向账号目录发布新指纹。");
            Ok(())
        }
        other => Err(format!(
            "未知 identity 操作：{other}（可选：show / qr / sas <设备> / seal / rotate --yes）"
        )),
    }
}

fn cmd_policy(args: &[String]) -> Result<(), String> {
    let action = args.first().map(String::as_str).unwrap_or("status");
    if action != "status" {
        return Err(format!("未知 policy 操作：{action}（仅支持 status）"));
    }
    let dir = data_dir();
    let personal = open_personal_readonly(&dir);
    let summary = personal.policy_summary();
    if summary.active {
        println!("策略状态：已启用");
        if let Some(rev) = summary.revision {
            println!("策略版本：v{rev}");
        }
        if let Some(iat) = summary.issued_at {
            println!("签发时间：{iat} (Unix 秒)");
        }
        if let Some(exp) = summary.expires_at {
            println!("过期时间：{exp} (Unix 秒)");
        }
        println!("已撤销设备：{}", summary.revoked_count);
        println!("设备分组数：{}", summary.group_count);
    } else {
        println!("策略状态：未启用（标准个人模式；在账号仓库添加已签名 policy.json 后自动生效）");
    }
    if let Some(err) = summary.last_error {
        println!("最近告警：{err}");
    }
    Ok(())
}

fn print_json(v: &serde_json::Value) {
    let pretty = serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string());
    println!("{pretty}");
}

fn call_fabric_or_daemon(
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let dir = data_dir();
    if let Some(client) = DaemonClient::try_connect(&dir) {
        return client.call(method, params);
    }
    let pool = rf_fabric::FleetPool::open(dir)?;
    dispatch_tool(
        &pool,
        method,
        &params,
        "human:ctl",
        rf_fabric::ActorKind::Human,
        None,
    )
}

fn cmd_fleet_exec(args: &[String]) -> Result<ExitCode, String> {
    let raw_targets = require_arg(
        args,
        0,
        "rustflows ctl fleet-exec <设备1,设备2...> [--timeout 毫秒] [--] <命令...>",
    )?;
    let devices: Vec<String> = raw_targets
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let mut timeout_ms = 30_000u64;
    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--timeout" => {
                let raw = require_arg(args, i + 1, "--timeout <毫秒>")?;
                timeout_ms = raw.parse::<u64>().map_err(|_| format!("无效毫秒数：{raw}"))?;
                i += 2;
            }
            "--" => {
                i += 1;
                break;
            }
            _ => break,
        }
    }
    let cmd_parts = args.get(i..).unwrap_or_default();
    if cmd_parts.is_empty() {
        return Err("请提供要在目标设备上并发执行的命令".to_owned());
    }
    let command = cmd_parts.join(" ");
    let val = call_fabric_or_daemon(
        "fleet_exec",
        serde_json::json!({
            "devices": devices,
            "command": command,
            "timeout_ms": timeout_ms,
        }),
    )?;
    print_json(&val);
    let all_ok = val
        .as_array()
        .is_some_and(|arr| arr.iter().all(|r| r["ok"].as_bool().unwrap_or(false)));
    Ok(if all_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn cmd_tunnel(args: &[String]) -> Result<(), String> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let dir = data_dir();
    match sub {
        "list" => {
            let v = call_fabric_or_daemon("tunnel_list", serde_json::json!({}))?;
            print_json(&v);
            Ok(())
        }
        "close" => {
            let id = require_arg(args, 1, "rustflows ctl tunnel close <隧道编号>")?;
            let v = call_fabric_or_daemon("tunnel_close", serde_json::json!({ "tunnel_id": id }))?;
            print_json(&v);
            Ok(())
        }
        "forward" | "reverse" => {
            let dev = require_arg(
                args,
                1,
                "rustflows ctl tunnel forward|reverse <设备> <端口1> <端口2>",
            )?;
            let p1 = require_arg(args, 2, "需要第一个端口")?
                .parse::<u16>()
                .map_err(|_| "无效端口号".to_owned())?;
            let p2 = require_arg(args, 3, "需要第二个端口")?
                .parse::<u16>()
                .map_err(|_| "无效端口号".to_owned())?;
            let mut remote_host = "127.0.0.1".to_owned();
            let mut i = 4usize;
            while i < args.len() {
                if args[i] == "--host" {
                    remote_host = require_arg(args, i + 1, "--host <地址>")?.to_owned();
                    i += 2;
                } else {
                    return Err(format!("未知 tunnel 参数：{}", args[i]));
                }
            }
            let (local_port, remote_port) = if sub == "forward" { (p1, p2) } else { (p2, p1) };
            let params = serde_json::json!({
                "device": dev,
                "mode": sub,
                "local_port": local_port,
                "remote_port": remote_port,
                "remote_host": remote_host,
            });
            if let Some(client) = DaemonClient::try_connect(&dir) {
                let v = client.call("tunnel_open", params)?;
                print_json(&v);
                return Ok(());
            }
            // 无常驻 daemon 时在前台保持隧道存活直到 Ctrl+C。
            let pool = rf_fabric::FleetPool::open(dir)?;
            let v = dispatch_tool(
                &pool,
                "tunnel_open",
                &params,
                "human:ctl",
                rf_fabric::ActorKind::Human,
                None,
            )?;
            print_json(&v);
            eprintln!("[rustflows ctl] 加密隧道已在前台保持运行（Ctrl+C 断开；建议先启动 rustflows daemon 实现后台常驻）");
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        other => Err(format!(
            "未知 tunnel 子操作：{other}（支持 forward / reverse / list / close）"
        )),
    }
}

fn cmd_browser(args: &[String]) -> Result<(), String> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    if sub != "cdp" {
        return Err("用法：rustflows ctl browser cdp <设备> [--remote-port 9222] [--local-port 0]".to_owned());
    }
    let dev = require_arg(
        args,
        1,
        "rustflows ctl browser cdp <设备> [--remote-port 9222] [--local-port 0]",
    )?;
    let mut remote_port = 9222u16;
    let mut local_port = 0u16;
    let mut i = 2usize;
    while i < args.len() {
        match args[i].as_str() {
            "--remote-port" => {
                remote_port = require_arg(args, i + 1, "--remote-port <端口>")?
                    .parse::<u16>()
                    .map_err(|_| "无效远端端口".to_owned())?;
                i += 2;
            }
            "--local-port" => {
                local_port = require_arg(args, i + 1, "--local-port <端口>")?
                    .parse::<u16>()
                    .map_err(|_| "无效本地端口".to_owned())?;
                i += 2;
            }
            other => return Err(format!("未知 browser cdp 参数：{other}")),
        }
    }
    let v = call_fabric_or_daemon(
        "browser_cdp",
        serde_json::json!({
            "device": dev,
            "remote_port": remote_port,
            "local_port": local_port,
        }),
    )?;
    print_json(&v);
    Ok(())
}

fn cmd_bare(args: &[String]) -> Result<(), String> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    match sub {
        "attach" => {
            let alias = require_arg(args, 1, "rustflows ctl bare attach <别名> <传输地址> [--fp 指纹]")?;
            let transport = require_arg(args, 2, "需要传输地址（virtual://、tcp:// 或 serial://）")?;
            let mut fp = None;
            let mut i = 3usize;
            while i < args.len() {
                if args[i] == "--fp" {
                    fp = Some(require_arg(args, i + 1, "--fp <64位指纹>")?.to_owned());
                    i += 2;
                } else {
                    return Err(format!("未知 bare attach 参数：{}", args[i]));
                }
            }
            let v = call_fabric_or_daemon(
                "bare_attach",
                serde_json::json!({ "alias": alias, "transport": transport, "expected_fp": fp }),
            )?;
            print_json(&v);
            Ok(())
        }
        "serial" => {
            let dev = require_arg(args, 1, "rustflows ctl bare serial <别名> [发送文本] [--expect 子串]")?;
            let mut tx = String::new();
            let mut expect: Option<String> = None;
            let mut i = 2usize;
            while i < args.len() {
                if args[i] == "--expect" {
                    expect = Some(require_arg(args, i + 1, "--expect <子串>")?.to_owned());
                    i += 2;
                } else if tx.is_empty() {
                    tx = args[i].clone();
                    i += 1;
                } else {
                    return Err(format!("未知 bare serial 参数：{}", args[i]));
                }
            }
            let v = call_fabric_or_daemon(
                "bare_serial",
                serde_json::json!({ "device": dev, "tx": tx, "expect": expect }),
            )?;
            print_json(&v);
            Ok(())
        }
        "gpio" => {
            let dev = require_arg(args, 1, "rustflows ctl bare gpio <别名> <引脚> [0|1]")?;
            let pin = require_arg(args, 2, "需要 GPIO 引脚编号")?
                .parse::<u16>()
                .map_err(|_| "无效 GPIO 引脚编号".to_owned())?;
            let high = args
                .get(3)
                .map(|s| matches!(s.as_str(), "1" | "true" | "high" | "on"));
            let v = call_fabric_or_daemon(
                "bare_gpio",
                serde_json::json!({ "device": dev, "pin": pin, "high": high }),
            )?;
            print_json(&v);
            Ok(())
        }
        "mem" => {
            let dev = require_arg(args, 1, "rustflows ctl bare mem <别名> <地址> [--len N | --write-hex HEX]")?;
            let addr = require_arg(args, 2, "需要内存/MMIO 地址（如 0x10）")?;
            let mut len = 16u64;
            let mut write_hex: Option<String> = None;
            let mut i = 3usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--len" => {
                        len = require_arg(args, i + 1, "--len <字节数>")?
                            .parse::<u64>()
                            .map_err(|_| "无效读取长度".to_owned())?;
                        i += 2;
                    }
                    "--write-hex" => {
                        write_hex = Some(require_arg(args, i + 1, "--write-hex <十六进制>")?.to_owned());
                        i += 2;
                    }
                    other => return Err(format!("未知 bare mem 参数：{other}")),
                }
            }
            let v = call_fabric_or_daemon(
                "bare_mem",
                serde_json::json!({ "device": dev, "addr": addr, "len": len, "write_hex": write_hex }),
            )?;
            print_json(&v);
            Ok(())
        }
        "monitor" => {
            let dev = require_arg(args, 1, "rustflows ctl bare monitor <别名> <命令...>")?;
            let cmd = args.get(2..).unwrap_or_default().join(" ");
            if cmd.is_empty() {
                return Err("请提供固件监视器命令".to_owned());
            }
            let v = call_fabric_or_daemon(
                "fleet_exec",
                serde_json::json!({ "device": dev, "command": cmd }),
            )?;
            print_json(&v);
            Ok(())
        }
        other => Err(format!(
            "未知 bare 子操作：{other}（支持 attach / serial / gpio / mem / monitor）"
        )),
    }
}

fn cmd_lease(args: &[String]) -> Result<(), String> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    let params = match sub {
        "status" => serde_json::json!({ "action": "status" }),
        "pause" => serde_json::json!({ "action": "pause_all" }),
        "resume" => serde_json::json!({ "action": "resume_all" }),
        "pause-device" => {
            let dev = require_arg(args, 1, "rustflows ctl lease pause-device <设备>")?;
            serde_json::json!({ "action": "pause_device", "device": dev })
        }
        "resume-device" => {
            let dev = require_arg(args, 1, "rustflows ctl lease resume-device <设备>")?;
            serde_json::json!({ "action": "resume_device", "device": dev })
        }
        other => {
            return Err(format!(
                "未知 lease 操作：{other}（支持 status / pause / resume / pause-device / resume-device）"
            ));
        }
    };
    let v = call_fabric_or_daemon("lease_control", params)?;
    print_json(&v);
    Ok(())
}
