#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! 桌面平台的命令行入口（需要 `cli` feature）。移动平台不编译本文件。
//!
//! 内置命令之外的子命令由插件提供，例如诊断插件的 `selftest`。

use std::io::Write;
use std::process::ExitCode;

use rustflows::{CommandOutcome, Host, Role, build_info, host_readonly, run};

const USAGE: &str = "\
用法：rustflows [--profile 名称] [--data-dir 目录] [命令]

内置命令：
  controller   打开控制端界面
  agent [--port 端口] [--listen 地址1,地址2...] [--listen-range 起始-结束]
        [--max-sessions N] [--allow-lan-tunnel] [--relay 地址] [--relay-token 口令]
        [--ssh-forward 127.0.0.1:22] [--allow-fingerprint 指纹] [--unattended]
               启动独立被控端进程（支持多端口并发与人机/AI 多会话）
               白名单和无人值守仅允许接入。终端、远程设置、重启和关机仍需同账号。
  server [--listen 地址] [--token 口令] [--max-waiting N] [--max-sessions N]
               启动零信任密文中继与会合服务器（默认 0.0.0.0:47800）
  daemon [--listen 127.0.0.1:端口] [--fabric 工作台.toml]
               启动常驻多设备连接池与本地 JSON-RPC 2.0 控制总线（毫秒级复用）
  mcp [--actor 名称] [--kind ai|si|human] [--allow-devices 列表] [--allow-caps 列表]
      [--ttl 秒] [--fabric 工作台.toml] [--http 127.0.0.1:端口]
               启动内置 MCP Server（stdio / HTTP），供 AI 与 SI 直接编排全部设备
  bridge [--virtual-board 名称] [--bare-listen 127.0.0.1:47910] [--ch9329 串口]
               桥接无操作系统裸机节点（rf-bare）或 CH9329 硬件 USB-HID（控制 BIOS/无 OS 主机）
  fabric <工作台.toml|json> [run|up|status] [--json]
               加载并执行声明式多设备组合工作台（电脑 + 手机 + Quest + 无 OS 裸机）
  ctl [--json] <子命令> [参数]
               远程控制与自动化命令行（devices/info/exec/fleet-exec/shell/screenshot/tunnel/browser/bare/lease 等）
  service install|uninstall|status|run [--data-dir 路径]
               管理 Windows SYSTEM 无人值守系统服务（支持锁屏、UAC 与 Ctrl+Alt+Del）
  info         显示本构建的平台、角色和插件
  snapshot <输出.png> [--page 页面] [--set 输入框=值]... [--invoke 操作]...
           [--wait 毫秒] [--size 宽x高] [--scale 倍数] [--dark]
               不打开窗口，把界面渲染成 PNG（可先填写、点击并等待输出）
  --version    显示版本
  --help       显示本帮助

全局多实例选项：
  --profile <名称>     独立隔离配置、身份、实例锁与守护端点（支持同机并发启动任意多个实例）
  --data-dir <目录>    显式指定数据目录
  --silent             后台静默启动（不弹出主窗口，常驻快捷小悬浮球与远程共享服务）

不带命令时启动本构建包含的第一个角色（controller → agent → server）。";

fn usage(host: Option<&Host>) -> String {
    let mut text = USAGE.to_owned();
    if let Some(h) = host {
        let commands = h.commands();
        if !commands.is_empty() {
            text.push_str("\n\n插件命令：");
            for c in commands {
                text.push_str(&format!("\n  {:<12} {}", c.name, c.summary));
            }
        }
    }
    text
}

fn usage_error(host: Option<&Host>, msg: &str) -> ExitCode {
    eprintln!("rustflows: {msg}\n\n{}", usage(host));
    ExitCode::from(2)
}

fn main() -> ExitCode {
    // 自动更新原地替换并拉起新版本后，短暂等待内核回收套接字；被控端启动亦内置 3 秒端口重绑重试。
    if std::env::var_os("RUSTFLOWS_UPDATE_RESTART").is_some() {
        std::thread::sleep(std::time::Duration::from_millis(250));
    }

    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let mut idx = 0usize;
    while idx < raw_args.len() {
        match raw_args[idx].as_str() {
            "--profile" => {
                let Some(name) = raw_args.get(idx + 1) else {
                    return usage_error(None, "--profile 需要实例名称");
                };
                rustflows::set_profile_override(name.clone());
                idx += 2;
            }
            "--data-dir" => {
                let Some(dir) = raw_args.get(idx + 1) else {
                    return usage_error(None, "--data-dir 需要目录路径");
                };
                rustflows::set_data_dir_override(std::path::PathBuf::from(dir));
                idx += 2;
            }
            "--silent" | "--background" => {
                rustflows::set_start_silent(true);
                idx += 1;
            }
            _ => break,
        }
    }
    let args = raw_args.get(idx..).unwrap_or_default();
    let command = args.first().map(String::as_str);
    let rest = args.get(1..).unwrap_or_default();

    // 仅在显式执行 CLI 子命令时附着父终端；双击启动或默认 GUI 启动绝不弹出黑窗口。
    if !matches!(command, None | Some("controller")) {
        rf_platform::attach_parent_console();
    }

    // 启动 GUI / 独立后台服务 / 离屏截图 / 版本查询时不预先构造多余的插件宿主，
    // 避免双重初始化后台线程与重复读写账号缓存。
    match command {
        None => {
            if let Some(extra) = rest.first() {
                return usage_error(None, &format!("多余的参数：{extra}"));
            }
            return match Role::ALL.into_iter().find(|r| r.compiled()) {
                Some(role) => start(role),
                None => usage_error(None, "此构建没有可启动的角色"),
            };
        }
        Some("controller") => {
            for arg in rest {
                match arg.as_str() {
                    "--silent" | "--background" => rustflows::set_start_silent(true),
                    other => return usage_error(None, &format!("多余的参数：{other}")),
                }
            }
            return start(Role::Controller);
        }
        Some("agent") => return start_agent(None, rest),
        Some("server") => return start_server(None, rest),
        Some("daemon") => return rustflows::run_daemon(rest),
        Some("mcp") => return rustflows::run_mcp(rest),
        Some("bridge") => return rustflows::run_bridge(rest),
        Some("fabric") => return rustflows::run_fabric(rest),
        Some("ctl") => return rustflows::run_ctl(rest),
        Some("service") => return rustflows::run_service_cli(rest),
        Some("snapshot") => return snapshot(None, rest),
        Some("--version" | "-V") => {
            if let Some(extra) = rest.first() {
                return usage_error(None, &format!("多余的参数：{extra}"));
            }
            println!("rustflows {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    let mut host = match host_readonly() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("rustflows: 插件装配失败：{e}");
            return ExitCode::FAILURE;
        }
    };
    let takes_args = command.is_some_and(|c| host.commands().iter().any(|s| s.name == c));
    if !takes_args && let Some(extra) = rest.first() {
        return usage_error(Some(&host), &format!("多余的参数：{extra}"));
    }
    match command {
        Some("info") => {
            println!("{}", build_info());
            println!("\n插件");
            for m in host.manifests() {
                println!("  {:<24} {:<10} {}", m.id, m.maturity.label(), m.name);
            }
            ExitCode::SUCCESS
        }
        Some("--help" | "-h" | "help") => {
            println!("{}", usage(Some(&host)));
            ExitCode::SUCCESS
        }
        Some(name) => {
            if let Some(role) = Role::parse(name) {
                drop(host);
                return start(role);
            }
            let mut out = std::io::stdout().lock();
            match host.run_command(name, rest, &mut out) {
                Some(Ok(CommandOutcome::Success)) => {
                    let _ = out.flush();
                    ExitCode::SUCCESS
                }
                Some(Ok(CommandOutcome::Failure)) => ExitCode::FAILURE,
                Some(Err(e)) => {
                    eprintln!("rustflows: {name}：{e}");
                    ExitCode::FAILURE
                }
                None => {
                    drop(out);
                    usage_error(Some(&host), &format!("未知命令：{name}"))
                }
            }
        }
        None => ExitCode::SUCCESS,
    }
}

fn start(role: Role) -> ExitCode {
    match run(role) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rustflows: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(feature = "agent"))]
fn start_agent(host: Option<&Host>, _args: &[String]) -> ExitCode {
    usage_error(host, "此构建未包含 agent 角色")
}

#[cfg(feature = "agent")]
fn start_agent(host: Option<&Host>, args: &[String]) -> ExitCode {
    let opts = match rustflows::AgentCliOptions::parse(args) {
        Ok(o) => o,
        Err(e) => return usage_error(host, &e),
    };
    match rustflows::run_agent(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rustflows: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(feature = "server"))]
fn start_server(host: Option<&Host>, _args: &[String]) -> ExitCode {
    usage_error(host, "此构建未包含 server 角色")
}

#[cfg(feature = "server")]
fn start_server(host: Option<&Host>, args: &[String]) -> ExitCode {
    let opts = match rustflows::ServerOptions::parse(args) {
        Ok(o) => o,
        Err(e) => return usage_error(host, &e),
    };
    match rustflows::run_server(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rustflows: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(feature = "controller"))]
fn snapshot(host: Option<&Host>, _args: &[String]) -> ExitCode {
    usage_error(host, "此构建不包含界面（controller）")
}

#[cfg(feature = "controller")]
fn snapshot(host: Option<&Host>, args: &[String]) -> ExitCode {
    use rustflows::{SnapshotOptions, ui_snapshot};

    let mut out: Option<&str> = None;
    let mut opts = SnapshotOptions::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--dark" => opts.dark = true,
            "--page" => match it.next() {
                Some(p) => opts.page = Some(p.clone()),
                None => return usage_error(host, "--page 需要页面标识"),
            },
            "--invoke" => match it.next() {
                Some(a) => opts.invoke.push(a.clone()),
                None => return usage_error(host, "--invoke 需要操作标识"),
            },
            "--set" => match it.next().and_then(|v| v.split_once('=')) {
                Some((k, v)) => opts.fields.push((k.to_owned(), v.to_owned())),
                None => return usage_error(host, "--set 需要 输入框=值"),
            },
            "--wait" => match it.next().and_then(|v| v.parse::<u64>().ok()) {
                Some(ms) if ms <= 60_000 => opts.wait_ms = ms,
                _ => return usage_error(host, "--wait 需要 0–60000 毫秒"),
            },
            "--size" => {
                let parsed = it.next().and_then(|v| {
                    let (w, h) = v.split_once('x')?;
                    Some((w.parse().ok()?, h.parse().ok()?))
                });
                match parsed {
                    Some((w, h)) if (200..=4096).contains(&w) && (200..=4096).contains(&h) => {
                        opts.width = w;
                        opts.height = h;
                    }
                    _ => {
                        return usage_error(
                            host,
                            "--size 需要 宽x高，例如 960x640（200–4096）",
                        );
                    }
                }
            }
            "--scale" => match it.next().and_then(|v| v.parse::<f32>().ok()) {
                Some(s) if (0.5..=4.0).contains(&s) => opts.scale = s,
                _ => return usage_error(host, "--scale 需要 0.5–4 之间的数"),
            },
            path if out.is_none() && !path.starts_with('-') => out = Some(path),
            other => return usage_error(host, &format!("无法识别的参数：{other}")),
        }
    }
    let Some(out) = out else {
        return usage_error(host, "snapshot 需要输出文件路径");
    };
    match ui_snapshot(&opts) {
        Ok(shot) => match std::fs::write(out, &shot.png) {
            Ok(()) => {
                println!(
                    "{out}：{}x{} 逻辑像素 ×{}，GPU {}，字体 {}",
                    opts.width, opts.height, opts.scale, shot.adapter, shot.font_family
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("rustflows: 无法写入 {out}：{e}");
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            eprintln!("rustflows: 截图失败：{e}");
            ExitCode::FAILURE
        }
    }
}
