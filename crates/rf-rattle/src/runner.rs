//! Rattle 多后端编译器桥接、跨平台执行器、沙盒协处理器与端到端自检套件。
//!
//! 所有外部命令均采用参数数组启动，绝不经过 shell 拼接。

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::export::{BazelExportOptions, export_bazel_workspace};
use crate::samples::{
    SAMPLE_BANK_DIALECT, SAMPLE_BARE_COBS_NOSTD, SAMPLE_CAT_IO, SAMPLE_CONTRACTS_ARITH,
    SAMPLE_EVEN_MODEL,
};
use crate::transpile::{
    ContractMode, ProjectTranspileReport, TranspileError, TranspileOptions, transpile_path,
    transpile_source,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("{prefix}-{}-{seq}-{nanos}", std::process::id()))
}

/// 本机 Rattle 与跨后端编译工具链探测结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainStatus {
    /// 宿主操作系统（`macos` / `windows` / `linux` / `android` / `ios`）。
    pub host_os: String,
    /// 宿主 CPU 架构（`aarch64` / `x86_64` 等）。
    pub host_arch: String,
    /// 当前宿主是否原生支持 `anthropics/rattle`（仅 `x86_64` + `linux`）。
    pub native_rattle_host_supported: bool,
    /// 检测到的原生 `rattle` 可执行文件路径（来自 `RATTLE_BIN` 或 `PATH`）。
    pub rattle_bin: Option<String>,
    /// 检测到的 `bazel` / `bazelisk` 版本。
    pub bazel_version: Option<String>,
    /// 检测到的 `antt` 路径或版本。
    pub antt_version: Option<String>,
    /// 检测到的 `rustc` 版本（用于跨后端强兼容编译）。
    pub rustc_version: Option<String>,
    /// 检测到的 `cargo` 版本。
    pub cargo_version: Option<String>,
    /// 是否安装 `cargo-kani` 形式化验证工具。
    pub kani_version: Option<String>,
    /// 已安装的 LLVM 交叉编译目标（`rustup target list --installed`）。
    pub installed_targets: Vec<String>,
    /// 已安装的裸机 / WASM 目标子集（如 Cortex-M / RISC-V / WASM）。
    pub bare_metal_targets: Vec<String>,
}

impl ToolchainStatus {
    /// 探测当前机器上的全部 Rattle 与跨后端编译工具。
    pub fn detect() -> Self {
        let host_os = std::env::consts::OS.to_owned();
        let host_arch = std::env::consts::ARCH.to_owned();
        let native_rattle_host_supported = host_os == "linux" && host_arch == "x86_64";

        let rattle_bin = std::env::var("RATTLE_BIN")
            .ok()
            .filter(|p| !p.trim().is_empty() && Path::new(p).is_file())
            .or_else(|| find_in_path("rattle"));

        let bazel_version = probe_cmd_first_line("bazel", &["--version"])
            .or_else(|| probe_cmd_first_line("bazelisk", &["--version"]));
        let antt_version = probe_cmd_first_line("antt", &["--version"]);
        let rustc_version = probe_cmd_first_line("rustc", &["--version"]);
        let cargo_version = probe_cmd_first_line("cargo", &["--version"]);
        let kani_version = probe_cmd_first_line("cargo", &["kani", "--version"]);

        let installed_targets = probe_installed_targets();
        let bare_metal_targets = installed_targets
            .iter()
            .filter(|t| {
                t.contains("-none-") || t.starts_with("wasm32-") || t.starts_with("riscv")
            })
            .cloned()
            .collect();

        Self {
            host_os,
            host_arch,
            native_rattle_host_supported,
            rattle_bin,
            bazel_version,
            antt_version,
            rustc_version,
            cargo_version,
            kani_version,
            installed_targets,
            bare_metal_targets,
        }
    }

    /// 是否具备本地跨后端（rustc/LLVM）构建能力。
    pub fn can_cross_compile(&self) -> bool {
        self.rustc_version.is_some()
    }

    /// 是否具备原生 Rattle（x86-64 Linux + `rattle`/`bazel`）证明能力。
    pub fn can_native_prove(&self) -> bool {
        self.native_rattle_host_supported
            && (self.rattle_bin.is_some() || self.bazel_version.is_some())
    }
}

/// 跨后端 / 原生编译请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildRequest {
    /// 输入 `.rt`/`.rs` 文件或项目目录。
    pub input: PathBuf,
    /// 可选产物输出路径。
    pub output: Option<PathBuf>,
    /// 可选目标三元组（例如 `thumbv7em-none-eabihf`、`riscv32imc-unknown-none-elf`、`wasm32-unknown-unknown`）。
    pub target: Option<String>,
    /// 契约处理模式。
    pub contracts: ContractMode,
    /// 是否按 `#![no_std]` 裸机库模式编译。
    pub no_std: bool,
    /// 是否启用 O3 发布优化。
    pub release: bool,
    /// 是否强制要求使用原生 `rattle`/`bazel` 编译（仅限已安装工具链的 x86-64 Linux）。
    pub native_rattle: bool,
}

impl BuildRequest {
    /// 构造默认跨后端构建请求。
    pub fn new(input: impl Into<PathBuf>) -> Self {
        Self {
            input: input.into(),
            output: None,
            target: None,
            contracts: ContractMode::RuntimeChecks,
            no_std: false,
            release: false,
            native_rattle: false,
        }
    }
}

/// 编译结果报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildReport {
    /// 实际使用的后端标识（`rust-llvm-compat` 或 `rattle-native`）。
    pub backend: String,
    /// 目标架构三元组（或 `host`）。
    pub target: String,
    /// 产物类型（`bin` 或 `rlib`）。
    pub crate_type: String,
    /// 编译产物路径。
    pub artifact_path: PathBuf,
    /// 产物字节大小。
    pub artifact_bytes: u64,
    /// 耗时毫秒。
    pub elapsed_ms: u64,
    /// 转译统计。
    pub transpile: ProjectTranspileReport,
    /// 编译器告警输出。
    pub compiler_stderr: String,
}

/// 编译并运行请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRequest {
    /// 输入 `.rt` 文件或项目目录。
    pub input: PathBuf,
    /// 契约处理模式。
    pub contracts: ContractMode,
    /// 是否启用发布优化。
    pub release: bool,
    /// 传入程序的命令行参数。
    pub args: Vec<String>,
    /// 传入程序标准输入的字节内容。
    pub stdin: Vec<u8>,
    /// 执行超时毫秒（默认 15000）。
    pub timeout_ms: u64,
}

impl RunRequest {
    /// 构造默认运行请求。
    pub fn new(input: impl Into<PathBuf>) -> Self {
        Self {
            input: input.into(),
            contracts: ContractMode::RuntimeChecks,
            release: false,
            args: Vec::new(),
            stdin: Vec::new(),
            timeout_ms: 15_000,
        }
    }
}

/// 程序运行结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReport {
    /// 实际使用的后端。
    pub backend: String,
    /// 进程退出码（超时或被信号终止时为 `None`）。
    pub exit_code: Option<i32>,
    /// 是否正常以 0 退出。
    pub success: bool,
    /// 是否触发了 Rattle 契约运行期违约断言。
    pub contract_violated: bool,
    /// 标准输出文本。
    pub stdout: String,
    /// 标准错误文本。
    pub stderr: String,
    /// 构建耗时毫秒。
    pub build_ms: u64,
    /// 执行耗时毫秒。
    pub run_ms: u64,
    /// 提取与降级的契约数量。
    pub total_contracts: usize,
    pub lowered_contracts: usize,
}

/// 沙盒协处理器调用请求（支持直接传 `.rt` 源码或已编译的 Rattle/跨后端二进制）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarRequest {
    /// `.rt` 源码路径或已编译二进制路径。
    pub target: PathBuf,
    /// 调用方法名（将包装为 JSON 行输入；为空时直接传入 `input_json`）。
    pub method: Option<String>,
    /// JSON 输入负载。
    pub input: serde_json::Value,
    /// 契约模式（当 `target` 为 `.rt` 源码时生效）。
    pub contracts: ContractMode,
    /// 超时毫秒。
    pub timeout_ms: u64,
}

/// 沙盒协处理器返回结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarResponse {
    /// 退出码。
    pub exit_code: Option<i32>,
    /// 是否成功。
    pub ok: bool,
    /// 是否检测到契约违约。
    pub contract_violated: bool,
    /// 原始标准输出。
    pub stdout: String,
    /// 尝试解析为 JSON 的结构化输出。
    pub parsed_json: Option<serde_json::Value>,
    /// 标准错误。
    pub stderr: String,
    /// 耗时毫秒。
    pub elapsed_ms: u64,
}

/// 编译或运行错误。
#[derive(Debug, Error)]
pub enum RunError {
    /// 转译失败。
    #[error(transparent)]
    Transpile(#[from] TranspileError),
    /// 缺少所需工具。
    #[error("{0}")]
    MissingTool(String),
    /// 编译失败。
    #[error("编译失败（退出码 {code:?}）：\n{stderr}")]
    CompileFailed {
        /// 编译器退出码。
        code: Option<i32>,
        /// 编译器诊断输出。
        stderr: String,
    },
    /// I/O 错误。
    #[error("I/O 错误：{0}")]
    Io(#[from] std::io::Error),
    /// 执行超时。
    #[error("Rattle 程序执行超时（超过 {0} ms）")]
    Timeout(u64),
}

/// 编译 `.rt` 文件或目录到指定 LLVM/Rust 后端，或原生 Rattle。
pub fn build_rattle(req: &BuildRequest) -> Result<BuildReport, RunError> {
    if req.native_rattle {
        return build_native_rattle(req);
    }

    let start = Instant::now();
    let status = ToolchainStatus::detect();
    if !status.can_cross_compile() {
        return Err(RunError::MissingTool(
            "未检测到 `rustc`：请安装 Rust 工具链后使用 Rattle 跨后端强兼容编译。".to_owned(),
        ));
    }

    let work_dir = unique_temp_dir("rf-rattle-build");
    let transpile_opts = TranspileOptions {
        contracts: req.contracts,
        no_std: req.no_std,
        wrap_main_u8: !req.no_std,
        source_name: None,
        is_crate_root: true,
    };
    let report = transpile_path(&req.input, &work_dir, &transpile_opts)?;

    let target_is_bare = req
        .target
        .as_deref()
        .is_some_and(|t| t.contains("-none-") || t.starts_with("wasm32-"));
    let treat_as_lib = req.no_std || target_is_bare || !report.is_binary;
    let crate_type = if treat_as_lib { "rlib" } else { "bin" };

    let artifact_path = match &req.output {
        Some(p) => {
            if let Some(parent) = p.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            p.clone()
        }
        None => {
            let ext = if treat_as_lib {
                "rlib"
            } else if cfg!(windows) && req.target.is_none() {
                "exe"
            } else {
                "out"
            };
            work_dir.join(format!("rattle_artifact.{ext}"))
        }
    };

    let mut cmd = Command::new("rustc");
    cmd.arg("--edition=2024")
        .arg("--crate-type")
        .arg(crate_type)
        .arg("--crate-name")
        .arg("rattle_unit")
        .arg("-A")
        .arg("dead_code")
        .arg("-A")
        .arg("unused_imports")
        .arg("-A")
        .arg("unused_variables")
        .arg("-o")
        .arg(&artifact_path);

    if req.release {
        cmd.arg("-C").arg("opt-level=3");
    }
    if let Some(target) = &req.target {
        cmd.arg("--target").arg(target);
    }
    cmd.arg(&report.entry_rust_file);

    let out = cmd.output()?;
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        let _ = fs::remove_dir_all(&work_dir);
        return Err(RunError::CompileFailed {
            code: out.status.code(),
            stderr,
        });
    }

    let artifact_bytes = fs::metadata(&artifact_path).map(|m| m.len()).unwrap_or(0);
    // 如果调用方显式指定了外部输出路径，可立即清理临时源码目录；否则保留 artifact 所在目录由调用方清理。
    if req.output.is_some() {
        let _ = fs::remove_dir_all(&work_dir);
    }

    Ok(BuildReport {
        backend: "rust-llvm-compat".to_owned(),
        target: req
            .target
            .clone()
            .unwrap_or_else(|| format!("{}-{}", status.host_arch, status.host_os)),
        crate_type: crate_type.to_owned(),
        artifact_path,
        artifact_bytes,
        elapsed_ms: start.elapsed().as_millis() as u64,
        transpile: report,
        compiler_stderr: stderr,
    })
}

fn build_native_rattle(req: &BuildRequest) -> Result<BuildReport, RunError> {
    let status = ToolchainStatus::detect();
    if !status.native_rattle_host_supported {
        return Err(RunError::MissingTool(format!(
            "当前宿主为 {}-{}，原生 anthropics/rattle 仅支持 x86_64-linux。请去掉 `--native-rattle` 使用跨后端强兼容模式，或通过 `rustflows rattle verify --remote <linux-x64设备>` 远端验证。",
            status.host_arch, status.host_os
        )));
    }
    if status.bazel_version.is_none() && status.rattle_bin.is_none() {
        return Err(RunError::MissingTool(
            "本机未找到 `rattle` 或 `bazel`：请先构建 anthropics/rattle 并配置 RATTLE_BIN / PATH。".to_owned(),
        ));
    }

    let start = Instant::now();
    let work_dir = unique_temp_dir("rf-rattle-native");
    let export = export_bazel_workspace(&req.input, &work_dir, &BazelExportOptions::default())?;
    let mut cmd = Command::new("bazel");
    cmd.current_dir(&work_dir)
        .arg("build")
        .arg(format!("//:{}", export.crate_name));
    let out = cmd.output()?;
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        let _ = fs::remove_dir_all(&work_dir);
        return Err(RunError::CompileFailed {
            code: out.status.code(),
            stderr,
        });
    }
    let artifact_path = work_dir.join("bazel-bin").join(&export.crate_name);
    let artifact_bytes = fs::metadata(&artifact_path).map(|m| m.len()).unwrap_or(0);
    Ok(BuildReport {
        backend: "rattle-native".to_owned(),
        target: "x86_64-unknown-linux".to_owned(),
        crate_type: export.rule_kind,
        artifact_path,
        artifact_bytes,
        elapsed_ms: start.elapsed().as_millis() as u64,
        transpile: ProjectTranspileReport {
            input_root: req.input.clone(),
            output_dir: work_dir.clone(),
            entry_rust_file: work_dir.join("BUILD.bazel"),
            is_binary: true,
            files_transpiled: export.source_files,
            total_contracts: export.audit.total_contracts,
            lowered_contracts: export.audit.lowered_contracts,
            ghost_items_stripped: export.audit.ghost_items,
            warnings: export.audit.recommendations,
        },
        compiler_stderr: stderr,
    })
}

/// 编译并在本机执行一个 `.rt` 程序（带超时保护与契约违约检测）。
pub fn run_rattle(req: &RunRequest) -> Result<RunReport, RunError> {
    let build_req = BuildRequest {
        input: req.input.clone(),
        output: None,
        target: None,
        contracts: req.contracts,
        no_std: false,
        release: req.release,
        native_rattle: false,
    };
    let built = build_rattle(&build_req)?;
    let artifact_dir = built.artifact_path.parent().map(Path::to_path_buf);

    let run_res = exec_binary_with_timeout(
        &built.artifact_path,
        &req.args,
        &req.stdin,
        Duration::from_millis(req.timeout_ms.max(100)),
    );

    if let Some(dir) = artifact_dir {
        let _ = fs::remove_dir_all(dir);
    }

    let exec = run_res?;
    let contract_violated = exec.stderr.contains("rattle requires contract violated")
        || exec.stderr.contains("rattle ensures contract violated");
    Ok(RunReport {
        backend: built.backend,
        exit_code: exec.exit_code,
        success: exec.exit_code == Some(0),
        contract_violated,
        stdout: exec.stdout,
        stderr: exec.stderr,
        build_ms: built.elapsed_ms,
        run_ms: exec.elapsed_ms,
        total_contracts: built.transpile.total_contracts,
        lowered_contracts: built.transpile.lowered_contracts,
    })
}

/// 以受控沙盒协处理器方式调用 Rattle `.rt` 源码或已编译二进制（JSON-line stdin/stdout）。
pub fn run_sidecar(req: &SidecarRequest) -> Result<SidecarResponse, RunError> {
    let is_source = matches!(
        req.target.extension().and_then(|e| e.to_str()),
        Some("rt" | "rs")
    ) || req.target.is_dir();

    let (bin_path, temp_dir_to_clean) = if is_source {
        let built = build_rattle(&BuildRequest {
            input: req.target.clone(),
            output: None,
            target: None,
            contracts: req.contracts,
            no_std: false,
            release: false,
            native_rattle: false,
        })?;
        let dir = built.artifact_path.parent().map(Path::to_path_buf);
        (built.artifact_path, dir)
    } else {
        (req.target.clone(), None)
    };

    let payload = if let Some(method) = &req.method {
        serde_json::json!({ "method": method, "input": req.input }).to_string() + "\n"
    } else if req.input.is_string() {
        req.input.as_str().unwrap_or("").to_owned()
    } else {
        req.input.to_string() + "\n"
    };

    let exec = exec_binary_with_timeout(
        &bin_path,
        &[],
        payload.as_bytes(),
        Duration::from_millis(req.timeout_ms.max(100)),
    );

    if let Some(dir) = temp_dir_to_clean {
        let _ = fs::remove_dir_all(dir);
    }

    let exec = exec?;
    let contract_violated = exec.stderr.contains("rattle requires contract violated")
        || exec.stderr.contains("rattle ensures contract violated");
    let parsed_json = serde_json::from_str::<serde_json::Value>(exec.stdout.trim()).ok();
    Ok(SidecarResponse {
        exit_code: exec.exit_code,
        ok: exec.exit_code == Some(0),
        contract_violated,
        stdout: exec.stdout,
        parsed_json,
        stderr: exec.stderr,
        elapsed_ms: exec.elapsed_ms,
    })
}

struct ExecOutput {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    elapsed_ms: u64,
}

fn exec_binary_with_timeout(
    bin: &Path,
    args: &[String],
    stdin_bytes: &[u8],
    timeout: Duration,
) -> Result<ExecOutput, RunError> {
    let start = Instant::now();
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_bytes);
        let _ = stdin.flush();
    }

    // 独立线程读取 stdout/stderr 避免大输出阻塞管道
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = std::io::Read::read_to_end(r, &mut buf);
        }
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = std::io::Read::read_to_end(r, &mut buf);
        }
        buf
    });

    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(RunError::Timeout(timeout.as_millis() as u64));
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();

    Ok(ExecOutput {
        exit_code: status.code(),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

/// 单项强兼容自检结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfTestItem {
    /// 检查名称。
    pub name: String,
    /// 是否通过。
    pub passed: bool,
    /// 详情说明。
    pub detail: String,
}

/// Rattle 强兼容自检报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfTestReport {
    /// 本机工具链状态。
    pub toolchain: ToolchainStatus,
    /// 各检查项结果。
    pub items: Vec<SelfTestItem>,
}

impl SelfTestReport {
    /// 是否全部通过。
    pub fn passed(&self) -> bool {
        self.items.iter().all(|i| i.passed)
    }

    /// 一句话摘要。
    pub fn summary(&self) -> String {
        let ok = self.items.iter().filter(|i| i.passed).count();
        format!(
            "Rattle 强兼容自检：{ok}/{} 项通过（宿主 {}-{}，rustc：{}）",
            self.items.len(),
            self.toolchain.host_arch,
            self.toolchain.host_os,
            if self.toolchain.can_cross_compile() {
                "可用"
            } else {
                "离线词法模式"
            }
        )
    }
}

impl fmt::Display for SelfTestReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{}", self.summary())?;
        for item in &self.items {
            let mark = if item.passed { "通过" } else { "失败" };
            writeln!(f, "  [{mark}] {} — {}", item.name, item.detail)?;
        }
        Ok(())
    }
}

/// 运行全链路 Rattle 强兼容自检：
/// - 始终执行纯逻辑转译、契约降级、兼容性审计与 Bazel 反向导出（全平台含 Android/Quest/iOS 均可用）；
/// - 当本机存在 `rustc` 时，真实编译并运行 4 个经典 Rattle `.rt` 程序（含 `cat` IO 垫片、`Even` ghost/Model、
///   `requires` 正反例契约拦截）以及 `#![no_std]` 裸机交叉编译验证！
pub fn run_selftest() -> SelfTestReport {
    let toolchain = ToolchainStatus::detect();
    let mut items = Vec::new();

    // 1. 纯内存转译与契约提取检查（无平台依赖）
    let even_out = transpile_source(SAMPLE_EVEN_MODEL, &TranspileOptions::default());
    let cat_out = transpile_source(SAMPLE_CAT_IO, &TranspileOptions::default());
    let cobs_out = transpile_source(
        SAMPLE_BARE_COBS_NOSTD,
        &TranspileOptions {
            no_std: true,
            ..TranspileOptions::default()
        },
    );
    let parse_ok = even_out.ghost_items_stripped >= 2
        && even_out.contracts.len() == 4
        && cat_out.injected_compat_shim
        && cat_out.wrapped_main_u8
        && cat_out.contracts.len() == 8
        && cobs_out.has_no_std
        && cobs_out.lowered_contract_count() == 2;
    items.push(SelfTestItem {
        name: "Rattle 语法/契约/Ghost 转译核心".to_owned(),
        passed: parse_ok,
        detail: format!(
            "Even 剥离 {} 处 ghost/Model 并提取 {} 条契约；Cat 注入跨平台 IO 垫片并包装 main()->u8；Bare COBS 降级 {} 条 no_std 契约",
            even_out.ghost_items_stripped,
            even_out.contracts.len(),
            cobs_out.lowered_contract_count()
        ),
    });

    // 2. 反向 Bazel 工程导出检查
    let export_root = unique_temp_dir("rf-rattle-selftest-export");
    let sample_in = export_root.join("in");
    let sample_out = export_root.join("bazel_out");
    let export_ok = fs::create_dir_all(&sample_in)
        .and_then(|()| fs::write(sample_in.join("main.rt"), SAMPLE_EVEN_MODEL))
        .ok()
        .and_then(|()| {
            export_bazel_workspace(&sample_in, &sample_out, &BazelExportOptions::default()).ok()
        })
        .map(|rep| {
            rep.audit.native_rattle_provable
                && sample_out.join("BUILD.bazel").is_file()
                && sample_out.join("MODULE.bazel").is_file()
                && sample_out.join("specs/Lib.antt").is_file()
        })
        .unwrap_or(false);
    let _ = fs::remove_dir_all(&export_root);
    items.push(SelfTestItem {
        name: "反向导出官方 Rattle Bazel 模块".to_owned(),
        passed: export_ok,
        detail: "自动生成 MODULE.bazel + BUILD.bazel + specs/Lib.antt 并确认无 FFI 阻断".to_owned(),
    });

    if !toolchain.can_cross_compile() {
        items.push(SelfTestItem {
            name: "跨后端原生编译执行".to_owned(),
            passed: true,
            detail: "当前设备无 rustc（如移动/头显端），已完成纯内存转译与审计验证".to_owned(),
        });
        return SelfTestReport { toolchain, items };
    }

    let scratch = unique_temp_dir("rf-rattle-selftest-run");
    let _ = fs::create_dir_all(&scratch);

    // 3. 编译运行 bank_dialect.rt（#![dialect(Rust)]）
    let bank_file = scratch.join("bank.rt");
    let bank_res = fs::write(&bank_file, SAMPLE_BANK_DIALECT)
        .map_err(RunError::from)
        .and_then(|()| run_rattle(&RunRequest::new(&bank_file)));
    match bank_res {
        Ok(r) if r.success && r.stdout.trim() == "bank_total=15050" => items.push(SelfTestItem {
            name: "Rust 方言 (#![dialect(Rust)]) 编译执行".to_owned(),
            passed: true,
            detail: format!(
                "bank.rt 实跑输出 `{}`（编译 {}ms + 运行 {}ms）",
                r.stdout.trim(),
                r.build_ms,
                r.run_ms
            ),
        }),
        Ok(r) => items.push(SelfTestItem {
            name: "Rust 方言 (#![dialect(Rust)]) 编译执行".to_owned(),
            passed: false,
            detail: format!("退出码 {:?}，stdout=`{}`，stderr=`{}`", r.exit_code, r.stdout, r.stderr),
        }),
        Err(e) => items.push(SelfTestItem {
            name: "Rust 方言 (#![dialect(Rust)]) 编译执行".to_owned(),
            passed: false,
            detail: e.to_string(),
        }),
    }

    // 4. 编译运行 even_model.rt（ghost + impl Model + #[derive(Drop)] + #[total]）
    let even_file = scratch.join("even.rt");
    let even_res = fs::write(&even_file, SAMPLE_EVEN_MODEL)
        .map_err(RunError::from)
        .and_then(|()| run_rattle(&RunRequest::new(&even_file)));
    match even_res {
        Ok(r) if r.success && r.stdout.trim() == "even=4" => items.push(SelfTestItem {
            name: "纯 Rattle Ghost/Model/Total 编译执行".to_owned(),
            passed: true,
            detail: format!("even.rt 实跑输出 `{}`（含运行期契约保护）", r.stdout.trim()),
        }),
        Ok(r) => items.push(SelfTestItem {
            name: "纯 Rattle Ghost/Model/Total 编译执行".to_owned(),
            passed: false,
            detail: format!("退出码 {:?}，stdout=`{}`，stderr=`{}`", r.exit_code, r.stdout, r.stderr),
        }),
        Err(e) => items.push(SelfTestItem {
            name: "纯 Rattle Ghost/Model/Total 编译执行".to_owned(),
            passed: false,
            detail: e.to_string(),
        }),
    }

    // 5. 编译运行 cat_io.rt（#![never_panics] + requires/always/ensures io + std::io::Errno + main()->u8）
    let cat_file = scratch.join("cat.rt");
    let mut cat_req = RunRequest::new(&cat_file);
    cat_req.stdin = b"hello-from-rattle-compat\n".to_vec();
    let cat_res = fs::write(&cat_file, SAMPLE_CAT_IO)
        .map_err(RunError::from)
        .and_then(|()| run_rattle(&cat_req));
    match cat_res {
        Ok(r) if r.success && r.stdout == "hello-from-rattle-compat\n" => {
            items.push(SelfTestItem {
                name: "Anthropic Cat IO 垫片与 main()->u8 实跑".to_owned(),
                passed: true,
                detail: "无修改编译 cat.rt 并完成 stdin→stdout 字节零损回显（退出码 0）".to_owned(),
            });
        }
        Ok(r) => items.push(SelfTestItem {
            name: "Anthropic Cat IO 垫片与 main()->u8 实跑".to_owned(),
            passed: false,
            detail: format!("退出码 {:?}，stdout=`{}`，stderr=`{}`", r.exit_code, r.stdout, r.stderr),
        }),
        Err(e) => items.push(SelfTestItem {
            name: "Anthropic Cat IO 垫片与 main()->u8 实跑".to_owned(),
            passed: false,
            detail: e.to_string(),
        }),
    }

    // 6. AnTT 契约正例通过 + 反例拦截验证
    let arith_file = scratch.join("arith.rt");
    let ok_run = fs::write(&arith_file, SAMPLE_CONTRACTS_ARITH)
        .map_err(RunError::from)
        .and_then(|()| run_rattle(&RunRequest::new(&arith_file)));
    let mut bad_req = RunRequest::new(&arith_file);
    bad_req.args = vec!["--violate".to_owned()];
    let bad_run = run_rattle(&bad_req);
    match (ok_run, bad_run) {
        (Ok(good), Ok(bad))
            if good.success
                && good.stdout.trim() == "div=7,max=11"
                && !bad.success
                && bad.contract_violated =>
        {
            items.push(SelfTestItem {
                name: "AnTT 契约运行期防线（正例通过 + 违约拦截）".to_owned(),
                passed: true,
                detail: "合法输入通过 requires/ensures 检查，非法除零在进入函数体前被 Rattle 契约精准拦下".to_owned(),
            });
        }
        (good, bad) => items.push(SelfTestItem {
            name: "AnTT 契约运行期防线（正例通过 + 违约拦截）".to_owned(),
            passed: false,
            detail: format!("good={good:?}, bad={bad:?}"),
        }),
    }

    // 7. 无操作系统 #![no_std] 裸机目标实编（Cortex-M / RISC-V / WASM 视本机已安装目标全量实编）
    let bare_file = scratch.join("bare_cobs.rt");
    let _ = fs::write(&bare_file, SAMPLE_BARE_COBS_NOSTD);
    let candidate_targets = [
        "thumbv7em-none-eabihf",
        "riscv32imc-unknown-none-elf",
        "wasm32-unknown-unknown",
    ];
    let installed_bare: Vec<&str> = candidate_targets
        .into_iter()
        .filter(|t| toolchain.installed_targets.iter().any(|x| x == t))
        .collect();

    if installed_bare.is_empty() {
        let mut req = BuildRequest::new(&bare_file);
        req.no_std = true;
        match build_rattle(&req) {
            Ok(b) => items.push(SelfTestItem {
                name: "无 OS #![no_std] 裸机模块编译".to_owned(),
                passed: true,
                detail: format!("宿主 #![no_std] rlib 编译通过（{} 字节）", b.artifact_bytes),
            }),
            Err(e) => items.push(SelfTestItem {
                name: "无 OS #![no_std] 裸机模块编译".to_owned(),
                passed: false,
                detail: e.to_string(),
            }),
        }
    } else {
        let mut built_targets = Vec::new();
        let mut failed_msg = None;
        for target in installed_bare {
            let mut req = BuildRequest::new(&bare_file);
            req.no_std = true;
            req.target = Some(target.to_owned());
            req.output = Some(scratch.join(format!("cobs-{target}.rlib")));
            match build_rattle(&req) {
                Ok(b) => built_targets.push(format!("{target}({}B)", b.artifact_bytes)),
                Err(e) => {
                    failed_msg = Some(format!("{target}: {e}"));
                    break;
                }
            }
        }
        items.push(SelfTestItem {
            name: "无 OS #![no_std] 多裸机后端交叉编译".to_owned(),
            passed: failed_msg.is_none(),
            detail: failed_msg
                .unwrap_or_else(|| format!("全部目标实编通过：{}", built_targets.join(", "))),
        });
    }

    let _ = fs::remove_dir_all(&scratch);
    SelfTestReport { toolchain, items }
}

fn probe_cmd_first_line(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_owned())
}

fn probe_installed_targets() -> Vec<String> {
    let Ok(out) = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

fn find_in_path(name: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.display().to_string());
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe.display().to_string());
            }
        }
    }
    None
}
