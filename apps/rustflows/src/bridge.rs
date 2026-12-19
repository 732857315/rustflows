//! `rustflows bridge` 与 `rustflows fabric`：
//!
//! - `rustflows bridge`：把完全没有操作系统的硬件设备（裸机 MCU、BIOS/UEFI 机器、工控串口、
//!   CH9329 硬件 USB-HID 键鼠模块或内置虚拟开发板）桥接为标准加密 RustFlows 设备节点；
//! - `rustflows fabric`：加载并执行声明式多设备工作台（`fabric.toml` / JSON），
//!   让人类、AI 与 SI 用一条命令组合多台电脑、手机、Quest 3 与无 OS 裸机板卡。

use std::fs::OpenOptions;
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rf_bare::{BareFingerprint, ch9329};
use rf_fabric::{ActorKind, FabricSpec, FleetPool, spawn_virtual_bare_tcp_server};

use crate::daemon::DaemonClient;
use crate::data_dir;

/// `rustflows bridge` 命令行入口。
pub fn run_bridge(args: &[String]) -> ExitCode {
    let mut virtual_board: Option<String> = None;
    let mut bare_listen: SocketAddr = SocketAddr::from(([127, 0, 0, 1], 47910));
    let mut pin_client: Option<BareFingerprint> = None;
    let mut ch9329_port: Option<String> = None;
    let mut ch9329_test_key: Option<u8> = None;

    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--help" | "-h" => {
                println!(
                    "用法：rustflows bridge [选项]\n\
                     \n\
                     无操作系统裸机 / 硬件桥接选项：\n\
                       --virtual-board <名称>     启动内置 #![no_std] 零分配虚拟裸机节点（含 UART/GPIO/HID/MMIO/OLED）\n\
                       --bare-listen <地址:端口>  裸机 rf-bare 协议监听地址（默认 127.0.0.1:47910）\n\
                       --allow-bare-fp <64位指纹> 固定唯一允许接入的控制端 X25519 公钥指纹\n\
                       --ch9329 <串口路径>        向硬件 CH9329 USB-HID 模块输出 BIOS/无 OS 键鼠帧\n\
                       --ch9329-tap <HID键码>     配合 --ch9329 发送一次按键并立即释放（十六进制如 0x04 或十进制）"
                );
                return ExitCode::SUCCESS;
            }
            "--virtual-board" => {
                let Some(v) = it.next() else {
                    eprintln!("rustflows bridge: --virtual-board 需要板卡名称");
                    return ExitCode::from(2);
                };
                virtual_board = Some(v.clone());
            }
            "--bare-listen" | "--listen" => {
                let Some(v) = it.next() else {
                    eprintln!("rustflows bridge: --bare-listen 需要 地址:端口");
                    return ExitCode::from(2);
                };
                match v.parse::<SocketAddr>() {
                    Ok(a) => bare_listen = a,
                    Err(_) => {
                        eprintln!("rustflows bridge: 无效监听地址：{v}");
                        return ExitCode::from(2);
                    }
                }
            }
            "--allow-bare-fp" => {
                let Some(v) = it.next() else {
                    eprintln!("rustflows bridge: --allow-bare-fp 需要 64 位十六进制指纹");
                    return ExitCode::from(2);
                };
                match BareFingerprint::parse_hex(v) {
                    Some(fp) => pin_client = Some(fp),
                    None => {
                        eprintln!("rustflows bridge: 无效 64 位指纹：{v}");
                        return ExitCode::from(2);
                    }
                }
            }
            "--ch9329" => {
                let Some(v) = it.next() else {
                    eprintln!("rustflows bridge: --ch9329 需要串口设备路径");
                    return ExitCode::from(2);
                };
                ch9329_port = Some(v.clone());
            }
            "--ch9329-tap" => {
                let Some(v) = it.next() else {
                    eprintln!("rustflows bridge: --ch9329-tap 需要 USB HID 键码");
                    return ExitCode::from(2);
                };
                let parsed = if let Some(hex) = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X"))
                {
                    u8::from_str_radix(hex, 16).ok()
                } else {
                    v.parse::<u8>().ok()
                };
                match parsed {
                    Some(code) => ch9329_test_key = Some(code),
                    None => {
                        eprintln!("rustflows bridge: 无效 HID 键码：{v}");
                        return ExitCode::from(2);
                    }
                }
            }
            other => {
                eprintln!("rustflows bridge: 未知参数：{other}");
                return ExitCode::from(2);
            }
        }
    }

    if let (Some(port_path), Some(usage)) = (&ch9329_port, ch9329_test_key) {
        let press = ch9329::encode_keyboard(0, [usage, 0, 0, 0, 0, 0]);
        let release = ch9329::encode_keyboard_release_all();
        match OpenOptions::new().write(true).open(port_path) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(&press).and_then(|()| {
                    thread::sleep(Duration::from_millis(40));
                    f.write_all(&release)
                }) {
                    eprintln!("rustflows bridge: 写入 CH9329 串口 {port_path} 失败：{e}");
                    return ExitCode::FAILURE;
                }
                println!("已向 CH9329（{port_path}）发送硬件 USB-HID 按键 0x{usage:02x} 并释放");
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("rustflows bridge: 无法打开 CH9329 串口 {port_path}：{e}");
                return ExitCode::FAILURE;
            }
        }
    }

    let board_name = virtual_board.unwrap_or_else(|| "rf-bare-board".to_owned());
    match spawn_virtual_bare_tcp_server(board_name.clone(), bare_listen, pin_client) {
        Ok((bound, fp, _stop)) => {
            let hex = fp.to_hex();
            let fp_str = std::str::from_utf8(&hex).unwrap_or("");
            eprintln!("RustFlows 无操作系统裸机桥接节点已启动（#![no_std] 零堆分配核心）");
            eprintln!("  板卡名称  {board_name}");
            eprintln!("  协议监听  tcp://{bound}（COBS + CRC32C + X25519/ChaCha20-Poly1305）");
            eprintln!("  设备指纹  {fp_str}");
            eprintln!(
                "  接入示例  rustflows ctl bare attach {board_name} tcp://{bound} --fp {fp_str}"
            );
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        Err(e) => {
            eprintln!("rustflows bridge: 启动裸机节点失败：{e}");
            ExitCode::FAILURE
        }
    }
}

/// `rustflows fabric <工作台.toml> [up|run|status] [--json]` 命令行入口。
pub fn run_fabric(args: &[String]) -> ExitCode {
    let Some(first) = args.first().map(String::as_str) else {
        println!(
            "用法：rustflows fabric <工作台.toml|json> [run|up|status] [--json]\n\
             加载声明式多设备工作台（角色、分组、无 OS 裸机挂载、加密隧道与多设备步骤）。"
        );
        return ExitCode::SUCCESS;
    };
    if matches!(first, "-h" | "--help" | "help") {
        println!(
            "用法：rustflows fabric <工作台.toml|json> [run|up|status] [--json]\n\
               run     物化工作台、执行全部声明步骤并输出 JSON 报告（默认）\n\
               up      物化工作台并常驻保持全部正向/反向加密隧道存活\n\
               status  仅校验并打印解析后的工作台拓扑结构"
        );
        return ExitCode::SUCCESS;
    }

    let path = PathBuf::from(first);
    let mut mode = "run";
    let mut as_json = false;
    for a in args.iter().skip(1) {
        match a.as_str() {
            "run" | "up" | "status" => mode = a.as_str(),
            "--json" => as_json = true,
            other => {
                eprintln!("rustflows fabric: 未知参数：{other}");
                return ExitCode::from(2);
            }
        }
    }

    let spec = match FabricSpec::load(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("rustflows fabric: {e}");
            return ExitCode::FAILURE;
        }
    };

    if mode == "status" {
        match serde_json::to_string_pretty(&spec) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("rustflows fabric: 序列化失败：{e}");
                return ExitCode::FAILURE;
            }
        }
        return ExitCode::SUCCESS;
    }

    let dir = data_dir();
    let keep_alive = mode == "up";
    let result = if !keep_alive
        && let Some(client) = DaemonClient::try_connect(&dir)
    {
        serde_json::to_value(&spec)
            .map_err(|e| e.to_string())
            .and_then(|v| {
                client.call(
                    "fabric_apply",
                    serde_json::json!({ "spec": v, "run_steps": true }),
                )
            })
    } else {
        FleetPool::open(dir).and_then(|pool| {
            let pool = Arc::new(pool);
            let out = pool.apply_fabric("human:fabric", ActorKind::Human, None, spec, true)?;
            if keep_alive {
                let pretty = serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string());
                println!("{pretty}");
                eprintln!("[rustflows fabric] 工作台隧道已常驻运行（Ctrl+C 退出）");
                loop {
                    thread::sleep(Duration::from_secs(60));
                }
            }
            Ok(out)
        })
    };

    match result {
        Ok(val) => {
            let _ = as_json;
            let pretty = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
            println!("{pretty}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("rustflows fabric: 执行失败：{e}");
            ExitCode::FAILURE
        }
    }
}
