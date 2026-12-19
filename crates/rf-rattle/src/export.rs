//! 反向 Rattle Bazel 工程导出器。
//!
//! 将任意 Rust crate（利用 Rattle 原生 `.rs` Rust 方言）或 `.rt` 源码一键打包为符合
//! `anthropics/rattle` 官方规范的外部 Bazel 模块（`MODULE.bazel`、`BUILD.bazel`、
//! `specs/Lib.antt`、`proofs/README.md` 与 `src/`），既可直接在本机 Linux x86-64 上运行
//! `bazel test`，也可通过 RustFlows 自动推送到远端 Linux x86-64 节点执行真实形式化证明。

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::audit::{AuditReport, audit_path};
use crate::transpile::TranspileError;

/// Bazel 工程导出选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BazelExportOptions {
    /// 导出的 Rattle crate 名（必须为合法标识符，连字符将自动转为下划线）。
    pub crate_name: Option<String>,
    /// 本机或远端 Rattle 仓库绝对路径（写入 `local_path_override`，缺省为 `../rattle/rattle`）。
    pub rattle_local_path: Option<String>,
    /// 是否强制按二进制规则导出（默认自动根据是否存在 `main.rt`/`main.rs` 判定）。
    pub force_binary: Option<bool>,
    /// 是否生成 O3 优化证明目标（`NAME.o3`）。
    pub include_o3_target: bool,
}

impl Default for BazelExportOptions {
    fn default() -> Self {
        Self {
            crate_name: None,
            rattle_local_path: None,
            force_binary: None,
            include_o3_target: true,
        }
    }
}

/// Bazel 导出结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BazelExportReport {
    /// 生成的 crate 名称。
    pub crate_name: String,
    /// 目标输出目录。
    pub output_dir: PathBuf,
    /// 规则类型（`rattle_binary` 或 `rattle_library`）。
    pub rule_kind: String,
    /// 复制/生成的源码文件数。
    pub source_files: usize,
    /// 生成的配置文件清单。
    pub generated_files: Vec<PathBuf>,
    /// 同步产出的兼容性审计。
    pub audit: AuditReport,
}

/// 将单文件或 crate 目录导出为完整 Rattle Bazel 模块。
pub fn export_bazel_workspace(
    input: &Path,
    output_dir: &Path,
    options: &BazelExportOptions,
) -> Result<BazelExportReport, TranspileError> {
    let audit = audit_path(input)?;
    let raw_name = options
        .crate_name
        .clone()
        .or_else(|| {
            input
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "rattle_pkg".to_owned());
    let crate_name = sanitize_crate_ident(&raw_name);

    let out_src = output_dir.join("src");
    let out_specs = output_dir.join("specs");
    let out_proofs = output_dir.join("proofs");
    for d in [output_dir, &out_src, &out_specs, &out_proofs] {
        fs::create_dir_all(d).map_err(|source| TranspileError::Io {
            path: d.to_path_buf(),
            source,
        })?;
    }

    let mut source_files = 0usize;
    let is_binary = if input.is_file() {
        let content = fs::read_to_string(input).map_err(|source| TranspileError::Io {
            path: input.to_path_buf(),
            source,
        })?;
        let ext = input
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("rt");
        let is_bin = options
            .force_binary
            .unwrap_or_else(|| content.contains("fn main(") || content.contains("fn main ("));
        let root_name = if is_bin {
            format!("main.{ext}")
        } else {
            format!("lib.{ext}")
        };
        let dest = out_src.join(root_name);
        fs::write(&dest, content).map_err(|source| TranspileError::Io { path: dest, source })?;
        source_files = 1;
        is_bin
    } else {
        let in_src = if input.join("src").is_dir() {
            input.join("src")
        } else {
            input.to_path_buf()
        };
        copy_source_tree(&in_src, &out_src, &mut source_files)?;
        let is_bin = options.force_binary.unwrap_or_else(|| {
            out_src.join("main.rt").is_file() || out_src.join("main.rs").is_file()
        });
        // 如果原目录已有 specs/ 或 proofs/，原样同步过去
        if input.join("specs").is_dir() {
            let _ = copy_dir_all(&input.join("specs"), &out_specs);
        }
        if input.join("proofs").is_dir() {
            let _ = copy_dir_all(&input.join("proofs"), &out_proofs);
        }
        is_bin
    };

    let rule_kind = if is_binary {
        "rattle_binary"
    } else {
        "rattle_library"
    };

    let rattle_path = options
        .rattle_local_path
        .as_deref()
        .unwrap_or("../rattle/rattle");

    let mut generated_files = Vec::new();

    // 1. MODULE.bazel
    let module_bazel = format!(
        r#"# 由 RustFlows Rattle 强兼容插件自动生成（兼容 anthropics/rattle Bazel 模块规范）
module(
    name = "{crate_name}",
    version = "0.1.0",
)

bazel_dep(name = "rattle", version = "0.1.0")
local_path_override(
    module_name = "rattle",
    path = "{rattle_path}",
)
"#
    );
    let module_path = output_dir.join("MODULE.bazel");
    fs::write(&module_path, module_bazel).map_err(|source| TranspileError::Io {
        path: module_path.clone(),
        source,
    })?;
    generated_files.push(module_path);

    // 2. BUILD.bazel
    let o3_block = if options.include_o3_target && is_binary {
        format!(
            r#"
{rule_kind}(
    name = "{crate_name}.o3",
    o3 = True,
    whole_program = True,
    deps = ["@rattle//library/std"],
)
"#
        )
    } else {
        String::new()
    };

    let build_bazel = format!(
        r#"# 由 RustFlows Rattle 强兼容插件自动生成
load("@rattle//bazel:rules.bzl", "{rule_kind}")

{rule_kind}(
    name = "{crate_name}",
    deps = ["@rattle//library/std"],
)
{o3_block}"#
    );
    let build_path = output_dir.join("BUILD.bazel");
    fs::write(&build_path, build_bazel).map_err(|source| TranspileError::Io {
        path: build_path.clone(),
        source,
    })?;
    generated_files.push(build_path);

    // 3. specs/Lib.antt（若原本不存在）
    let lib_antt_path = out_specs.join("Lib.antt");
    if !lib_antt_path.is_file() {
        let lib_antt = format!(
            r#"-- 由 RustFlows Rattle 强兼容插件自动生成的 AnTT 规约骨架（crate: {crate_name}）
-- 可在此定义供 `.rt` 中 `requires` / `ensures` 引用的数学规约函数。

from Prim.Native.Nat use ℕ
from native.Bool use ltb
from std.Bool use cond

abbrev pub max_nat : ℕ → ℕ → ℕ
max_nat x y = cond (ltb x y) y x
"#
        );
        fs::write(&lib_antt_path, lib_antt).map_err(|source| TranspileError::Io {
            path: lib_antt_path.clone(),
            source,
        })?;
        generated_files.push(lib_antt_path);
    }

    // 4. proofs/README.md
    let proofs_readme = out_proofs.join("README.md");
    if !proofs_readme.is_file() {
        let text = format!(
            "# {crate_name} Proofs\n\n\
             在装有 `anthropics/rattle` 与 Bazel 的 x86-64 Linux 节点上运行：\n\n\
             ```sh\n\
             bazel build //:{crate_name}\n\
             bazel test //:{crate_name}.proved\n\
             ```\n\n\
             在 macOS / Windows / ARM64 / 裸机端则可直接通过 `rustflows rattle build` 与 `rustflows rattle run` 跨后端强兼容编译运行。\n"
        );
        fs::write(&proofs_readme, text).map_err(|source| TranspileError::Io {
            path: proofs_readme.clone(),
            source,
        })?;
        generated_files.push(proofs_readme);
    }

    Ok(BazelExportReport {
        crate_name,
        output_dir: output_dir.to_path_buf(),
        rule_kind: rule_kind.to_owned(),
        source_files,
        generated_files,
        audit,
    })
}

fn sanitize_crate_ident(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for (idx, ch) in raw.chars().enumerate() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if idx == 0 && ch.is_ascii_digit() {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else if ch == '-' {
            out.push('_');
        }
    }
    if out.is_empty() {
        "rattle_pkg".to_owned()
    } else {
        out
    }
}

fn copy_source_tree(src: &Path, dst: &Path, count: &mut usize) -> Result<(), TranspileError> {
    let entries = fs::read_dir(src).map_err(|source| TranspileError::Io {
        path: src.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| TranspileError::Io {
            path: src.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            let s = name.to_string_lossy();
            if matches!(s.as_ref(), "target" | ".git" | "bazel-bin" | "bazel-out") {
                continue;
            }
            let sub_dst = dst.join(&name);
            fs::create_dir_all(&sub_dst).map_err(|source| TranspileError::Io {
                path: sub_dst.clone(),
                source,
            })?;
            copy_source_tree(&path, &sub_dst, count)?;
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("rt" | "rs")
        ) {
            let dest = dst.join(&name);
            fs::copy(&path, &dest).map_err(|source| TranspileError::Io { path: dest, source })?;
            *count += 1;
        }
    }
    Ok(())
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<(), TranspileError> {
    fs::create_dir_all(dst).map_err(|source| TranspileError::Io {
        path: dst.to_path_buf(),
        source,
    })?;
    let entries = fs::read_dir(src).map_err(|source| TranspileError::Io {
        path: src.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| TranspileError::Io {
            path: src.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let dest = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_all(&path, &dest)?;
        } else {
            fs::copy(&path, &dest).map_err(|source| TranspileError::Io { path: dest, source })?;
        }
    }
    Ok(())
}
