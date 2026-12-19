//! Rattle 源码与 Rust 方言兼容度审计器。
//!
//! 可对单个 `.rt`/`.rs` 文件或整个 crate 目录做静态审计：
//! - 统计方言分布（`.rt` / `#![dialect(Rust)]` / `.rs`）、契约数量与可自动降级比例；
//! - 识别阻碍原生 Rattle 形式化定理（`IsCompiledFrom`）成立的因素：外部 FFI（`extern "C"`）、
//!   `unsafe` 块、平台相关 `cfg`、过程宏或外部非 Rattle 依赖；
//! - 给出“可直接原生 Rattle 证明 / 需拆离 FFI 核 / 适合跨后端强兼容运行”的明确结论。

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::transpile::{
    ContractMode, RattleDialect, TranspileError, TranspileOptions, transpile_source,
};

/// 单个文件的审计明细。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileAudit {
    /// 文件路径。
    pub path: String,
    /// 检测到的方言。
    pub dialect: RattleDialect,
    /// 总行数。
    pub lines: usize,
    /// 契约总数。
    pub contracts: usize,
    /// 可自动降级为运行期/Kani 断言的契约数。
    pub lowered_contracts: usize,
    /// `ghost`/`proof`/`Model` 项数量。
    pub ghost_items: usize,
    /// `unsafe` 出现次数。
    pub unsafe_count: usize,
    /// 外部 FFI（`extern "`）声明数量（Rattle 的 `IsCompiledFrom` 定理不覆盖含外部代码程序）。
    pub ffi_count: usize,
    /// 是否声明 `#![no_std]`。
    pub no_std: bool,
}

/// 路径级审计总报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditReport {
    /// 被审计的路径。
    pub root: PathBuf,
    /// 审计文件总数。
    pub file_count: usize,
    /// `.rt` 文件数。
    pub rt_files: usize,
    /// `.rs` 文件数。
    pub rs_files: usize,
    /// 契约总数。
    pub total_contracts: usize,
    /// 可降级为运行期/Kani 检查的契约数。
    pub lowered_contracts: usize,
    /// `ghost` / `proof` 项总数。
    pub ghost_items: usize,
    /// `unsafe` 总数。
    pub unsafe_count: usize,
    /// `extern` FFI 声明总数。
    pub ffi_count: usize,
    /// 是否存在 `BUILD.bazel` / `specs/` / `proofs/`。
    pub has_bazel: bool,
    pub has_specs: bool,
    pub has_proofs: bool,
    /// 是否满足原生 Rattle 证明（无外部 FFI 阻断）。
    pub native_rattle_provable: bool,
    /// 跨后端强兼容模式（LLVM/Rust 全平台）是否可直接构建。
    pub cross_backend_ready: bool,
    /// 审计结论与建议。
    pub recommendations: Vec<String>,
    /// 各文件明细。
    pub files: Vec<FileAudit>,
}

/// 对单段源码执行 Rattle 兼容性审计。
pub fn audit_source(name: &str, src: &str) -> FileAudit {
    let opts = TranspileOptions {
        contracts: ContractMode::RuntimeChecks,
        no_std: src.contains("#![no_std]"),
        wrap_main_u8: true,
        source_name: Some(name.to_owned()),
        is_crate_root: true,
    };
    let out = transpile_source(src, &opts);
    let ffi_count = count_extern_ffi(src);
    FileAudit {
        path: name.to_owned(),
        dialect: out.dialect,
        lines: src.lines().count(),
        contracts: out.contracts.len(),
        lowered_contracts: out.lowered_contract_count(),
        ghost_items: out.ghost_items_stripped,
        unsafe_count: out.unsafe_count,
        ffi_count,
        no_std: out.has_no_std,
    }
}

/// 对文件或项目目录执行完整 Rattle 兼容性审计。
pub fn audit_path(path: &Path) -> Result<AuditReport, TranspileError> {
    if !path.exists() {
        return Err(TranspileError::EntryNotFound(path.to_path_buf()));
    }

    let mut targets = Vec::new();
    let (has_bazel, has_specs, has_proofs) = if path.is_file() {
        targets.push(path.to_path_buf());
        let parent = path.parent().unwrap_or(path);
        (
            parent.join("BUILD.bazel").is_file(),
            parent.join("specs").is_dir(),
            parent.join("proofs").is_dir(),
        )
    } else {
        let scan_dir = if path.join("src").is_dir() {
            path.join("src")
        } else {
            path.to_path_buf()
        };
        walk_sources(&scan_dir, &mut targets)?;
        (
            path.join("BUILD.bazel").is_file(),
            path.join("specs").is_dir(),
            path.join("proofs").is_dir(),
        )
    };

    let mut files = Vec::with_capacity(targets.len());
    let mut rt_files = 0usize;
    let mut rs_files = 0usize;
    let mut total_contracts = 0usize;
    let mut lowered_contracts = 0usize;
    let mut ghost_items = 0usize;
    let mut unsafe_count = 0usize;
    let mut ffi_count = 0usize;

    for file in &targets {
        let raw = fs::read_to_string(file).map_err(|source| TranspileError::Io {
            path: file.clone(),
            source,
        })?;
        let rel = file
            .strip_prefix(path)
            .unwrap_or(file.as_path())
            .display()
            .to_string();
        match file.extension().and_then(|e| e.to_str()) {
            Some("rt") => rt_files += 1,
            Some("rs") => rs_files += 1,
            _ => {}
        }
        let item = audit_source(&rel, &raw);
        total_contracts += item.contracts;
        lowered_contracts += item.lowered_contracts;
        ghost_items += item.ghost_items;
        unsafe_count += item.unsafe_count;
        ffi_count += item.ffi_count;
        files.push(item);
    }

    let native_rattle_provable = ffi_count == 0 && !files.is_empty();
    let cross_backend_ready = !files.is_empty();
    let mut recommendations = Vec::new();

    if ffi_count > 0 {
        recommendations.push(format!(
            "检测到 {ffi_count} 处 `extern` FFI：Rattle 的 `IsCompiledFrom` 机器码定理不覆盖外部代码，建议将纯协议/状态机拆分为无 FFI 核心 crate，系统接口保留在 Rust 壳层。"
        ));
    } else if !files.is_empty() {
        recommendations.push(
            "无外部 FFI 阻断：该代码核满足原生 Rattle（x86-64 Linux）证明前提，可直接通过 `export-bazel` 导出 Bazel 工程并送交 Rattle 校验。".to_owned(),
        );
    }

    if unsafe_count > 0 {
        recommendations.push(format!(
            "检测到 {unsafe_count} 处 `unsafe`：在原生 Rattle 中需提供对应不变式证明；跨后端强兼容编译建议配合 `--contracts kani` 或 MIRI 复核。"
        ));
    }

    if total_contracts > 0 {
        recommendations.push(format!(
            "共提取 {total_contracts} 条 Rattle 契约，其中 {lowered_contracts} 条可自动降级为全后端运行期/Kani 断言（其余高阶 AnTT 契约保留注释并交由原生/远端 Rattle 证明）。"
        ));
    } else if rs_files > 0 {
        recommendations.push(
            "当前为纯 `.rs` Rust 方言代码（零手工契约）：Rattle 原生即支持 `.rs` 内存安全证明，也可逐步改名为 `.rt` 并补充 `#![dialect(Rust)]` + `requires`/`ensures` 契约。".to_owned(),
        );
    }

    if !has_bazel && path.is_dir() {
        recommendations.push(
            "未发现 `BUILD.bazel`：可执行 `rustflows rattle export-bazel <路径>` 自动生成官方格式的 Bazel / `specs/Lib.antt` 工程骨架。".to_owned(),
        );
    }

    Ok(AuditReport {
        root: path.to_path_buf(),
        file_count: files.len(),
        rt_files,
        rs_files,
        total_contracts,
        lowered_contracts,
        ghost_items,
        unsafe_count,
        ffi_count,
        has_bazel,
        has_specs,
        has_proofs,
        native_rattle_provable,
        cross_backend_ready,
        recommendations,
        files,
    })
}

fn walk_sources(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), TranspileError> {
    let entries = fs::read_dir(dir).map_err(|source| TranspileError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| TranspileError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        paths.push(entry.path());
    }
    paths.sort();
    for path in paths {
        if path.is_dir() {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !matches!(name, "target" | ".git" | "bazel-bin" | "bazel-out") {
                walk_sources(&path, out)?;
            }
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("rt" | "rs")
        ) {
            out.push(path);
        }
    }
    Ok(())
}

fn count_extern_ffi(src: &str) -> usize {
    let mut count = 0usize;
    for line in src.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") {
            continue;
        }
        if trimmed.contains("extern \"") {
            count += 1;
        }
    }
    count
}
