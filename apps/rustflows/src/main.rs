//! 桌面平台的命令行入口（需要 `cli` feature）。移动平台不编译本文件。

use std::process::ExitCode;

use rustflows::{Role, build_info, run, run_selftest};

const USAGE: &str = "\
用法：rustflows [命令]

命令：
  controller   启动控制端
  agent        启动被控端（独立进程）
  server       启动 Rendezvous / Relay 服务器
  info         显示本构建的平台、角色和能力
  selftest     在本机运行协议核心自检
  --version    显示版本
  --help       显示本帮助

不带命令时启动本构建包含的第一个角色（controller → agent → server）。";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let command = args.next();
    if let Some(extra) = args.next() {
        eprintln!("rustflows: 多余的参数：{extra}\n\n{USAGE}");
        return ExitCode::from(2);
    }
    match command.as_deref() {
        None => match Role::ALL.into_iter().find(|r| r.compiled()) {
            Some(role) => start(role),
            None => {
                eprintln!("{USAGE}");
                ExitCode::from(2)
            }
        },
        Some("info") => {
            println!("{}", build_info());
            ExitCode::SUCCESS
        }
        Some("selftest") => {
            let report = run_selftest();
            print!("{report}");
            if report.passed() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Some("--version" | "-V") => {
            println!("rustflows {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some(other) => match Role::parse(other) {
            Some(role) => start(role),
            None => {
                eprintln!("rustflows: 未知命令：{other}\n\n{USAGE}");
                ExitCode::from(2)
            }
        },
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
