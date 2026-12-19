//! `rustflows service`：Windows SYSTEM 系统服务管理与调度入口（零 `unsafe`）。
//!
//! 非 Windows 平台返回明确提示（macOS/Linux 通过 `autostart` 与 `rustflows agent` 实现）。

use std::path::PathBuf;
use std::process::ExitCode;

use crate::data_dir;

const SERVICE_USAGE: &str = "\
用法：rustflows service <子命令> [参数]

子命令（仅 Windows 支持）：
  install [--data-dir <路径>]   安装并启动 RustFlows SYSTEM 服务（开机自启、支持锁屏/UAC/Ctrl+Alt+Del）
  uninstall                     停止并卸载 RustFlows SYSTEM 服务
  status                        查看系统服务安装、运行与当前权限状态
  run [--data-dir <路径>]       由 Windows SCM 调用的服务主入口（请勿手动直接运行）";

fn parse_data_dir(args: &[String]) -> Result<Option<PathBuf>, String> {
    let mut out = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--data-dir" => {
                let raw = it
                    .next()
                    .ok_or_else(|| "--data-dir 需要目录路径".to_owned())?;
                out = Some(PathBuf::from(raw));
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }
    Ok(out)
}

/// 执行 `rustflows service <args...>`。
pub fn run_service_cli(args: &[String]) -> ExitCode {
    let Some((sub, rest)) = args.split_first() else {
        println!("{SERVICE_USAGE}");
        return ExitCode::SUCCESS;
    };
    let res = match sub.as_str() {
        "-h" | "--help" | "help" => {
            println!("{SERVICE_USAGE}");
            Ok(())
        }
        "status" => {
            let st = rf_platform::service_status();
            if !st.supported {
                println!("当前平台不支持内置 Windows SYSTEM 服务。");
            } else {
                println!(
                    "服务状态：{} · {} · 当前权限：{}",
                    if st.installed { "已安装" } else { "未安装" },
                    if st.running { "运行中" } else { "未运行" },
                    if st.elevated { "管理员" } else { "普通用户" }
                );
            }
            Ok(())
        }
        "install" => parse_data_dir(rest).and_then(|dir| {
            let resolved = dir.unwrap_or_else(data_dir);
            rf_platform::install_service(Some(&resolved))?;
            println!(
                "已安装并启动 RustFlowsService（数据目录：{}）。",
                resolved.display()
            );
            Ok(())
        }),
        "uninstall" => {
            if let Some(extra) = rest.first() {
                Err(format!("多余的参数：{extra}"))
            } else {
                rf_platform::uninstall_service().map(|()| {
                    println!("已停止并卸载 RustFlowsService。");
                })
            }
        }
        "run" => parse_data_dir(rest).and_then(rf_platform::run_service),
        other => Err(format!(
            "未知子命令：{other}（运行 rustflows service --help 查看用法）"
        )),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rustflows service: {e}");
            ExitCode::FAILURE
        }
    }
}
