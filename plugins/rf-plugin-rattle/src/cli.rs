//! `rustflows rattle ...` 命令行子命令实现。

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::Command;

use rf_plugin::CommandOutcome;
use rf_rattle::{
    BazelExportOptions, BuildRequest, ContractMode, RunRequest, SAMPLE_BANK_DIALECT,
    SAMPLE_BARE_COBS_NOSTD, SAMPLE_CAT_IO, SAMPLE_CONTRACTS_ARITH, SAMPLE_EVEN_MODEL,
    SidecarRequest, ToolchainStatus, TranspileOptions, audit_path, build_rattle,
    export_bazel_workspace, run_rattle, run_selftest, run_sidecar, transpile_path,
    transpile_source,
};

const RATTLE_CLI_USAGE: &str = "\
用法：rustflows rattle <子命令> [选项]

子命令：
  info [--json]
      探测本机 Rattle（rattle/bazel/antt）与跨后端 LLVM（rustc/kani/裸机目标）工具链
  selftest [--json]
      运行端到端 Rattle 强兼容自检（Rust 方言 / Ghost+Model / Cat IO / 契约违约拦截 / 裸机交叉编译）
  audit <路径> [--json]
      审计 .rt/.rs 文件或 crate 目录的 Rattle 方言兼容度、契约覆盖率与 FFI/unsafe 风险
  transpile <源.rt|目录> [-o <输出文件或目录>] [--contracts check|erase|kani] [--no-std] [--json]
      将 Rattle 源码强兼容转译为标准 Rust（Edition 2024）源码，保留结构化契约与可选运行期/Kani 检查
  build <源.rt|目录> [-o <产物>] [--target <三元组>] [--contracts check|erase|kani]
        [--no-std] [--release] [--native-rattle] [--json]
      编译 Rattle 代码到任意 LLVM 后端（macOS/Windows/Linux/ARM64/RISC-V/Cortex-M/WASM）或原生 Rattle
  run <源.rt|目录> [--contracts check|erase|kani] [--release] [--stdin <文本>]
      [--timeout-ms <毫秒>] [--json] [-- <程序参数...>]
      一键编译并在当前平台直接运行 .rt 程序（默认启用 AnTT 契约运行期防线）
  verify <源.rt|目录> [--remote <Linux设备>] [--rattle-path <路径>] [--json]
      本地静态审计 + 跨后端契约编译校验；若本机为 Linux x86-64 则运行原生 Rattle/Bazel，
      或通过 --remote 借用 RustFlows 跨机送到远端 Linux x86-64 节点执行真实形式化证明
  export-bazel <源|crate目录> -o <输出目录> [--name <包名>] [--rattle-path <路径>] [--json]
      反向导出符合 anthropics/rattle 规范的 MODULE.bazel + BUILD.bazel + specs/Lib.antt 工程
  sidecar <源.rt|二进制> [--method <方法>] [--input <JSON>] [--contracts check|erase]
          [--timeout-ms <毫秒>] [--json]
      以带超时保护的沙盒协处理器方式调用 Rattle 模块（JSON-line stdin/stdout）
  sample <bank|even|cat|arith|bare-cobs> [-o <输出.rt>]
      导出内置的 Anthropic Rattle 兼容示例源码，便于立即体验 transpile/build/run/verify";

pub(crate) fn run_rattle_cli(
    args: &[String],
    out: &mut dyn Write,
) -> io::Result<CommandOutcome> {
    let Some(sub) = args.first().map(String::as_str) else {
        writeln!(out, "{RATTLE_CLI_USAGE}")?;
        return Ok(CommandOutcome::Success);
    };
    let rest = args.get(1..).unwrap_or_default();
    match sub {
        "help" | "--help" | "-h" => {
            writeln!(out, "{RATTLE_CLI_USAGE}")?;
            Ok(CommandOutcome::Success)
        }
        "info" => cmd_info(rest, out),
        "selftest" => cmd_selftest(rest, out),
        "audit" => cmd_audit(rest, out),
        "transpile" => cmd_transpile(rest, out),
        "build" => cmd_build(rest, out),
        "run" => cmd_run(rest, out),
        "verify" => cmd_verify(rest, out),
        "export-bazel" => cmd_export_bazel(rest, out),
        "sidecar" => cmd_sidecar(rest, out),
        "sample" => cmd_sample(rest, out),
        other => {
            writeln!(out, "未知 rattle 子命令：{other}\n\n{RATTLE_CLI_USAGE}")?;
            Ok(CommandOutcome::Failure)
        }
    }
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let mut i = 0usize;
    while i + 1 < args.len() {
        if args[i] == flag {
            return Some(args[i + 1].as_str());
        }
        i += 1;
    }
    None
}

fn first_positional<'a>(args: &'a [String], value_flags: &[&str]) -> Option<&'a str> {
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            return None;
        }
        if value_flags.contains(&a) {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        return Some(a);
    }
    None
}

fn write_json(out: &mut dyn Write, value: &impl serde::Serialize) -> io::Result<()> {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_owned());
    writeln!(out, "{text}")
}

fn cmd_info(args: &[String], out: &mut dyn Write) -> io::Result<CommandOutcome> {
    let status = ToolchainStatus::detect();
    if has_flag(args, "--json") {
        write_json(out, &status)?;
        return Ok(CommandOutcome::Success);
    }
    writeln!(
        out,
        "RustFlows Rattle 强兼容引擎（宿主：{}-{}）",
        status.host_arch, status.host_os
    )?;
    writeln!(
        out,
        "  原生 Rattle 宿主支持  {}",
        if status.native_rattle_host_supported {
            "是（x86_64-linux）"
        } else {
            "否（自动启用 LLVM 跨后端强兼容模式，支持 --remote 远端 Linux 证明）"
        }
    )?;
    writeln!(
        out,
        "  rattle 可执行文件     {}",
        status.rattle_bin.as_deref().unwrap_or("未安装")
    )?;
    writeln!(
        out,
        "  bazel / bazelisk      {}",
        status.bazel_version.as_deref().unwrap_or("未安装")
    )?;
    writeln!(
        out,
        "  antt 证明检查器       {}",
        status.antt_version.as_deref().unwrap_or("未安装")
    )?;
    writeln!(
        out,
        "  rustc（跨后端引擎）   {}",
        status.rustc_version.as_deref().unwrap_or("未安装")
    )?;
    writeln!(
        out,
        "  cargo-kani            {}",
        status.kani_version.as_deref().unwrap_or("未安装")
    )?;
    writeln!(
        out,
        "  已安装编译目标数      {}（含裸机/WASM：{}）",
        status.installed_targets.len(),
        if status.bare_metal_targets.is_empty() {
            "无".to_owned()
        } else {
            status.bare_metal_targets.join(", ")
        }
    )?;
    Ok(CommandOutcome::Success)
}

fn cmd_selftest(args: &[String], out: &mut dyn Write) -> io::Result<CommandOutcome> {
    let report = run_selftest();
    if has_flag(args, "--json") {
        write_json(out, &report)?;
    } else {
        write!(out, "{report}")?;
    }
    Ok(if report.passed() {
        CommandOutcome::Success
    } else {
        CommandOutcome::Failure
    })
}

fn cmd_audit(args: &[String], out: &mut dyn Write) -> io::Result<CommandOutcome> {
    let Some(path_str) = first_positional(args, &[]) else {
        writeln!(out, "缺少待审计路径：rustflows rattle audit <路径> [--json]")?;
        return Ok(CommandOutcome::Failure);
    };
    let report = match audit_path(&PathBuf::from(path_str)) {
        Ok(r) => r,
        Err(e) => {
            writeln!(out, "审计失败：{e}")?;
            return Ok(CommandOutcome::Failure);
        }
    };
    if has_flag(args, "--json") {
        write_json(out, &report)?;
        return Ok(CommandOutcome::Success);
    }
    writeln!(out, "Rattle 兼容性审计：{}", report.root.display())?;
    writeln!(
        out,
        "  文件统计      总计 {}（.rt: {}，.rs: {}）",
        report.file_count, report.rt_files, report.rs_files
    )?;
    writeln!(
        out,
        "  契约与 Ghost  契约 {} 条（可降级 {} 条），ghost/Model {} 处",
        report.total_contracts, report.lowered_contracts, report.ghost_items
    )?;
    writeln!(
        out,
        "  风险项        unsafe {} 处，extern FFI {} 处",
        report.unsafe_count, report.ffi_count
    )?;
    writeln!(
        out,
        "  原生证明就绪  {} | 跨后端强兼容就绪 {}",
        if report.native_rattle_provable {
            "是"
        } else {
            "否"
        },
        if report.cross_backend_ready {
            "是"
        } else {
            "否"
        }
    )?;
    for rec in &report.recommendations {
        writeln!(out, "  • {rec}")?;
    }
    Ok(CommandOutcome::Success)
}

fn cmd_transpile(args: &[String], out: &mut dyn Write) -> io::Result<CommandOutcome> {
    let value_flags = ["-o", "--output", "--contracts"];
    let Some(input_str) = first_positional(args, &value_flags) else {
        writeln!(
            out,
            "缺少输入文件或目录：rustflows rattle transpile <源.rt|目录> [-o <输出>] [--contracts check|erase|kani] [--no-std]"
        )?;
        return Ok(CommandOutcome::Failure);
    };
    let contracts = match flag_value(args, "--contracts") {
        Some(v) => match ContractMode::parse(v) {
            Some(m) => m,
            None => {
                writeln!(out, "无效 --contracts 模式：{v}（可选 check / erase / kani）")?;
                return Ok(CommandOutcome::Failure);
            }
        },
        None => ContractMode::RuntimeChecks,
    };
    let no_std = has_flag(args, "--no-std");
    let json = has_flag(args, "--json");
    let out_opt = flag_value(args, "-o").or_else(|| flag_value(args, "--output"));
    let input = PathBuf::from(input_str);
    let opts = TranspileOptions {
        contracts,
        no_std,
        wrap_main_u8: !no_std,
        source_name: input.file_name().and_then(|s| s.to_str()).map(str::to_owned),
        is_crate_root: true,
    };

    if input.is_file() {
        let raw = match fs::read_to_string(&input) {
            Ok(s) => s,
            Err(e) => {
                writeln!(out, "读取源文件失败：{e}")?;
                return Ok(CommandOutcome::Failure);
            }
        };
        let res = transpile_source(&raw, &opts);
        if let Some(dest_str) = out_opt {
            let dest = PathBuf::from(dest_str);
            let final_path = if dest.is_dir() {
                let stem = input
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("main");
                dest.join(format!("{stem}.rs"))
            } else {
                if let Some(p) = dest.parent()
                    && !p.as_os_str().is_empty()
                {
                    fs::create_dir_all(p)?;
                }
                dest
            };
            fs::write(&final_path, &res.rust_source)?;
            if json {
                write_json(
                    out,
                    &serde_json::json!({
                        "output_file": final_path,
                        "dialect": res.dialect,
                        "contracts": res.contracts,
                        "lowered_contracts": res.lowered_contract_count(),
                        "ghost_items_stripped": res.ghost_items_stripped,
                        "injected_compat_shim": res.injected_compat_shim,
                        "wrapped_main_u8": res.wrapped_main_u8,
                        "warnings": res.warnings,
                    }),
                )?;
            } else {
                writeln!(
                    out,
                    "已转译至 {}（契约 {} 条，降级 {} 条，剥离 ghost/Model {} 处）",
                    final_path.display(),
                    res.contracts.len(),
                    res.lowered_contract_count(),
                    res.ghost_items_stripped
                )?;
            }
        } else if json {
            write_json(out, &res)?;
        } else {
            write!(out, "{}", res.rust_source)?;
        }
        return Ok(CommandOutcome::Success);
    }

    let Some(out_dir_str) = out_opt else {
        writeln!(out, "转译目录时必须通过 -o <输出目录> 指定目标目录")?;
        return Ok(CommandOutcome::Failure);
    };
    match transpile_path(&input, &PathBuf::from(out_dir_str), &opts) {
        Ok(rep) => {
            if json {
                write_json(out, &rep)?;
            } else {
                writeln!(
                    out,
                    "已转译 {} 个文件到 {}（入口：{}，契约 {} 条，降级 {} 条）",
                    rep.files_transpiled,
                    rep.output_dir.display(),
                    rep.entry_rust_file.display(),
                    rep.total_contracts,
                    rep.lowered_contracts
                )?;
            }
            Ok(CommandOutcome::Success)
        }
        Err(e) => {
            writeln!(out, "转译失败：{e}")?;
            Ok(CommandOutcome::Failure)
        }
    }
}

fn cmd_build(args: &[String], out: &mut dyn Write) -> io::Result<CommandOutcome> {
    let value_flags = ["-o", "--output", "--target", "--contracts"];
    let Some(input_str) = first_positional(args, &value_flags) else {
        writeln!(
            out,
            "缺少输入路径：rustflows rattle build <源.rt|目录> [-o <产物>] [--target <三元组>] [--no-std] [--release]"
        )?;
        return Ok(CommandOutcome::Failure);
    };
    let contracts = match flag_value(args, "--contracts") {
        Some(v) => match ContractMode::parse(v) {
            Some(m) => m,
            None => {
                writeln!(out, "无效 --contracts 模式：{v}")?;
                return Ok(CommandOutcome::Failure);
            }
        },
        None => ContractMode::RuntimeChecks,
    };
    let mut req = BuildRequest::new(input_str);
    req.output = flag_value(args, "-o")
        .or_else(|| flag_value(args, "--output"))
        .map(PathBuf::from);
    req.target = flag_value(args, "--target").map(str::to_owned);
    req.contracts = contracts;
    req.no_std = has_flag(args, "--no-std");
    req.release = has_flag(args, "--release");
    req.native_rattle = has_flag(args, "--native-rattle");

    match build_rattle(&req) {
        Ok(rep) => {
            if has_flag(args, "--json") {
                write_json(out, &rep)?;
            } else {
                writeln!(
                    out,
                    "编译成功 [{} / {} / {}] -> {} ({} 字节，耗时 {}ms；契约 {}/{} 已降级)",
                    rep.backend,
                    rep.target,
                    rep.crate_type,
                    rep.artifact_path.display(),
                    rep.artifact_bytes,
                    rep.elapsed_ms,
                    rep.transpile.lowered_contracts,
                    rep.transpile.total_contracts
                )?;
            }
            Ok(CommandOutcome::Success)
        }
        Err(e) => {
            writeln!(out, "{e}")?;
            Ok(CommandOutcome::Failure)
        }
    }
}

fn cmd_run(args: &[String], out: &mut dyn Write) -> io::Result<CommandOutcome> {
    let split_pos = args.iter().position(|a| a == "--");
    let (own_args, prog_args) = match split_pos {
        Some(pos) => (&args[..pos], args[pos + 1..].to_vec()),
        None => (args, Vec::new()),
    };
    let value_flags = ["--contracts", "--stdin", "--timeout-ms"];
    let Some(input_str) = first_positional(own_args, &value_flags) else {
        writeln!(
            out,
            "缺少输入路径：rustflows rattle run <源.rt|目录> [--contracts check|erase|kani] [--stdin <文本>] [-- <参数...>]"
        )?;
        return Ok(CommandOutcome::Failure);
    };
    let contracts = match flag_value(own_args, "--contracts") {
        Some(v) => match ContractMode::parse(v) {
            Some(m) => m,
            None => {
                writeln!(out, "无效 --contracts 模式：{v}")?;
                return Ok(CommandOutcome::Failure);
            }
        },
        None => ContractMode::RuntimeChecks,
    };
    let mut req = RunRequest::new(input_str);
    req.contracts = contracts;
    req.release = has_flag(own_args, "--release");
    req.args = prog_args;
    if let Some(stdin_text) = flag_value(own_args, "--stdin") {
        req.stdin = stdin_text.as_bytes().to_vec();
    }
    if let Some(ms_str) = flag_value(own_args, "--timeout-ms")
        && let Ok(ms) = ms_str.parse::<u64>()
    {
        req.timeout_ms = ms;
    }

    match run_rattle(&req) {
        Ok(rep) => {
            if has_flag(own_args, "--json") {
                write_json(out, &rep)?;
            } else {
                write!(out, "{}", rep.stdout)?;
                if !rep.stderr.is_empty() {
                    writeln!(out, "[stderr]\n{}", rep.stderr.trim_end())?;
                }
                if rep.contract_violated {
                    writeln!(out, "[Rattle 契约防线已拦截违约调用]")?;
                }
            }
            Ok(if rep.success {
                CommandOutcome::Success
            } else {
                CommandOutcome::Failure
            })
        }
        Err(e) => {
            writeln!(out, "{e}")?;
            Ok(CommandOutcome::Failure)
        }
    }
}

fn cmd_export_bazel(args: &[String], out: &mut dyn Write) -> io::Result<CommandOutcome> {
    let value_flags = ["-o", "--output", "--name", "--rattle-path"];
    let Some(input_str) = first_positional(args, &value_flags) else {
        writeln!(
            out,
            "缺少输入路径：rustflows rattle export-bazel <源|crate目录> -o <输出目录> [--name <包名>]"
        )?;
        return Ok(CommandOutcome::Failure);
    };
    let Some(out_dir_str) = flag_value(args, "-o").or_else(|| flag_value(args, "--output")) else {
        writeln!(out, "请通过 -o <输出目录> 指定 Bazel 模块导出目录")?;
        return Ok(CommandOutcome::Failure);
    };
    let opts = BazelExportOptions {
        crate_name: flag_value(args, "--name").map(str::to_owned),
        rattle_local_path: flag_value(args, "--rattle-path").map(str::to_owned),
        force_binary: None,
        include_o3_target: true,
    };
    match export_bazel_workspace(&PathBuf::from(input_str), &PathBuf::from(out_dir_str), &opts) {
        Ok(rep) => {
            if has_flag(args, "--json") {
                write_json(out, &rep)?;
            } else {
                writeln!(
                    out,
                    "已导出 Rattle Bazel 模块 `{}` ({}) 到 {}（源码 {} 个，原生证明就绪：{}）",
                    rep.crate_name,
                    rep.rule_kind,
                    rep.output_dir.display(),
                    rep.source_files,
                    if rep.audit.native_rattle_provable {
                        "是"
                    } else {
                        "否（含 FFI）"
                    }
                )?;
            }
            Ok(CommandOutcome::Success)
        }
        Err(e) => {
            writeln!(out, "导出失败：{e}")?;
            Ok(CommandOutcome::Failure)
        }
    }
}

fn cmd_verify(args: &[String], out: &mut dyn Write) -> io::Result<CommandOutcome> {
    let value_flags = ["--remote", "--rattle-path"];
    let Some(input_str) = first_positional(args, &value_flags) else {
        writeln!(
            out,
            "缺少待验证路径：rustflows rattle verify <源.rt|目录> [--remote <Linux设备>] [--json]"
        )?;
        return Ok(CommandOutcome::Failure);
    };
    let input = PathBuf::from(input_str);
    let json = has_flag(args, "--json");
    let remote = flag_value(args, "--remote");
    let rattle_path = flag_value(args, "--rattle-path");
    let toolchain = ToolchainStatus::detect();

    let audit = match audit_path(&input) {
        Ok(a) => a,
        Err(e) => {
            writeln!(out, "审计失败：{e}")?;
            return Ok(CommandOutcome::Failure);
        }
    };

    // 1. 跨后端强兼容契约编译校验（在任意平台验证语义与契约降级均可通过类型检查）
    let mut compat_req = BuildRequest::new(&input);
    compat_req.contracts = ContractMode::RuntimeChecks;
    compat_req.no_std = audit.files.iter().any(|f| f.no_std);
    let compat_build = build_rattle(&compat_req);
    let (compat_ok, compat_detail) = match compat_build {
        Ok(rep) => {
            if let Some(dir) = rep.artifact_path.parent() {
                let _ = fs::remove_dir_all(dir);
            }
            (
                true,
                format!(
                    "跨后端契约构建通过（{}，{}B，契约 {}/{} 降级为可执行检查）",
                    rep.target,
                    rep.artifact_bytes,
                    rep.transpile.lowered_contracts,
                    rep.transpile.total_contracts
                ),
            )
        }
        Err(e) => (false, format!("跨后端契约构建失败：{e}")),
    };

    // 2. 原生或远端 Linux x86-64 Rattle 证明调度
    let mut overall_ok = compat_ok;
    let (native_status, native_detail) = if let Some(remote_dev) = remote {
        // 导出 Bazel 工程并尝试通过当前 rustflows 可执行文件的 `ctl` 推送并远程执行 bazel build
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let export_dir = std::env::temp_dir().join(format!("rf-rattle-remote-{stamp}"));
        let exp_opts = BazelExportOptions {
            crate_name: None,
            rattle_local_path: rattle_path.map(str::to_owned),
            force_binary: None,
            include_o3_target: false,
        };
        let outcome = match export_bazel_workspace(&input, &export_dir, &exp_opts) {
            Ok(exp) => {
                let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rustflows"));
                let upload_ok = Command::new(&exe)
                    .args([
                        "ctl",
                        "upload",
                        remote_dev,
                        &export_dir.display().to_string(),
                    ])
                    .output();
                match upload_ok {
                    Ok(u) if u.status.success() => {
                        let remote_cmd = format!(
                            "cd ~ && find . -maxdepth 3 -name BUILD.bazel -path '*{}/BUILD.bazel' -execdir bazel build //:{} \\;",
                            export_dir
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("rf-rattle-remote"),
                            exp.crate_name
                        );
                        let exec_res = Command::new(&exe)
                            .args(["ctl", "exec", remote_dev, &remote_cmd])
                            .output();
                        match exec_res {
                            Ok(o) if o.status.success() => (
                                "remote_proved".to_owned(),
                                String::from_utf8_lossy(&o.stdout).trim().to_owned(),
                            ),
                            Ok(o) => {
                                overall_ok = false;
                                (
                                    "remote_failed".to_owned(),
                                    format!(
                                        "{}{}",
                                        String::from_utf8_lossy(&o.stdout),
                                        String::from_utf8_lossy(&o.stderr)
                                    )
                                    .trim()
                                    .to_owned(),
                                )
                            }
                            Err(e) => {
                                overall_ok = false;
                                ("remote_error".to_owned(), format!("无法调用远端 ctl exec：{e}"))
                            }
                        }
                    }
                    Ok(u) => {
                        overall_ok = false;
                        (
                            "remote_upload_failed".to_owned(),
                            format!(
                                "推送到远端设备 `{remote_dev}` 失败：{}",
                                String::from_utf8_lossy(&u.stderr).trim()
                            ),
                        )
                    }
                    Err(e) => {
                        overall_ok = false;
                        ("remote_error".to_owned(), format!("无法启动 ctl 推送：{e}"))
                    }
                }
            }
            Err(e) => {
                overall_ok = false;
                ("export_failed".to_owned(), e.to_string())
            }
        };
        let _ = fs::remove_dir_all(&export_dir);
        outcome
    } else if toolchain.can_native_prove() && audit.native_rattle_provable {
        let mut native_req = BuildRequest::new(&input);
        native_req.native_rattle = true;
        match build_rattle(&native_req) {
            Ok(rep) => (
                "local_proved".to_owned(),
                format!("本机原生 Rattle 证明并构建完成：{}", rep.artifact_path.display()),
            ),
            Err(e) => {
                overall_ok = false;
                ("local_failed".to_owned(), e.to_string())
            }
        }
    } else {
        (
            "skipped".to_owned(),
            format!(
                "当前宿主 {}-{} 非 Linux x86-64 原生 Rattle 环境；已完成跨后端契约编译校验。若需执行完整 AnTT 机器码证明，请附加 `--remote <已配对Linux设备>`。",
                toolchain.host_arch, toolchain.host_os
            ),
        )
    };

    let summary = serde_json::json!({
        "ok": overall_ok,
        "compat_ok": compat_ok,
        "compat_detail": compat_detail,
        "native_status": native_status,
        "native_detail": native_detail,
        "audit": audit,
    });
    if json {
        write_json(out, &summary)?;
    } else {
        writeln!(
            out,
            "[{}] 跨后端强兼容校验：{}",
            if compat_ok { "通过" } else { "失败" },
            compat_detail
        )?;
        writeln!(out, "[{native_status}] 原生 Rattle 证明：{native_detail}")?;
    }
    Ok(if overall_ok {
        CommandOutcome::Success
    } else {
        CommandOutcome::Failure
    })
}

fn cmd_sidecar(args: &[String], out: &mut dyn Write) -> io::Result<CommandOutcome> {
    let value_flags = ["--method", "--input", "--contracts", "--timeout-ms"];
    let Some(target_str) = first_positional(args, &value_flags) else {
        writeln!(
            out,
            "缺少目标路径：rustflows rattle sidecar <源.rt|二进制> [--method <方法>] [--input <JSON>]"
        )?;
        return Ok(CommandOutcome::Failure);
    };
    let contracts = flag_value(args, "--contracts")
        .and_then(ContractMode::parse)
        .unwrap_or(ContractMode::RuntimeChecks);
    let timeout_ms = flag_value(args, "--timeout-ms")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(15_000);
    let input_val = match flag_value(args, "--input") {
        Some(raw) => serde_json::from_str::<serde_json::Value>(raw)
            .unwrap_or_else(|_| serde_json::Value::String(raw.to_owned())),
        None => serde_json::json!({}),
    };
    let req = SidecarRequest {
        target: PathBuf::from(target_str),
        method: flag_value(args, "--method").map(str::to_owned),
        input: input_val,
        contracts,
        timeout_ms,
    };
    match run_sidecar(&req) {
        Ok(resp) => {
            if has_flag(args, "--json") {
                write_json(out, &resp)?;
            } else {
                write!(out, "{}", resp.stdout)?;
                if !resp.stderr.is_empty() {
                    writeln!(out, "[stderr]\n{}", resp.stderr.trim_end())?;
                }
            }
            Ok(if resp.ok {
                CommandOutcome::Success
            } else {
                CommandOutcome::Failure
            })
        }
        Err(e) => {
            writeln!(out, "沙盒协处理器调用失败：{e}")?;
            Ok(CommandOutcome::Failure)
        }
    }
}

fn cmd_sample(args: &[String], out: &mut dyn Write) -> io::Result<CommandOutcome> {
    let Some(name) = first_positional(args, &["-o", "--output"]) else {
        writeln!(
            out,
            "请指定样例名：bank | even | cat | arith | bare-cobs（可选 -o <文件.rt>）"
        )?;
        return Ok(CommandOutcome::Failure);
    };
    let content = match name {
        "bank" => SAMPLE_BANK_DIALECT,
        "even" => SAMPLE_EVEN_MODEL,
        "cat" => SAMPLE_CAT_IO,
        "arith" => SAMPLE_CONTRACTS_ARITH,
        "bare-cobs" | "cobs" => SAMPLE_BARE_COBS_NOSTD,
        other => {
            writeln!(
                out,
                "未知样例 `{other}`（可选：bank / even / cat / arith / bare-cobs）"
            )?;
            return Ok(CommandOutcome::Failure);
        }
    };
    if let Some(dest) = flag_value(args, "-o").or_else(|| flag_value(args, "--output")) {
        let path = PathBuf::from(dest);
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, content)?;
        writeln!(out, "已导出 Rattle 样例 `{name}` 至 {}", path.display())?;
    } else {
        write!(out, "{content}")?;
    }
    Ok(CommandOutcome::Success)
}
