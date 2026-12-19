//! `rf-rattle`：面向 Anthropic Rattle 语言的跨后端强兼容核心引擎。
//!
//! 解决 Rattle 官方编译器仅支持 `x86-64 Linux` 的后端局限，提供双向强兼容：
//! 1. **正向跨后端编译执行（Rattle → 全平台 LLVM / 裸机）**：
//!    直接解析 `.rt` 与 `.rs`（Rust 方言），处理 `#![dialect(Rust)]`、`#[total]`、
//!    `#[never_panics]`、`#[derive(Drop)]`、`ghost`/`proof`/`impl Model`、
//!    `requires`/`ensures`/`always` 契约、`std::io::{Errno, read, write}` 与 `fn main() -> u8`，
//!    把可判定 AnTT 契约降级为运行期断言或 Kani 证明义务，编译运行到 macOS / Windows /
//!    Linux / ARM64 / RISC-V / ARM Cortex-M / WASM。
//! 2. **反向证明生态互操作（Rust / `.rt` → Rattle Bazel 模块）**：
//!    审计任意 crate 的 Rattle 证明就绪度（FFI / `unsafe` / 契约覆盖），自动生成官方格式
//!    `MODULE.bazel` + `BUILD.bazel` + `specs/Lib.antt`，配合 RustFlows 跨机能力直送
//!    x86-64 Linux 节点运行原生 Rattle 形式化证明。
//! 3. **沙盒协处理器桥接**：
//!    以超时保护的 JSON-line / stdio 沙盒方式接入任意编译好的 Rattle 验证模块。

pub mod audit;
pub mod export;
pub mod runner;
pub mod samples;
pub mod transpile;

pub use audit::{AuditReport, FileAudit, audit_path, audit_source};
pub use export::{BazelExportOptions, BazelExportReport, export_bazel_workspace};
pub use runner::{
    BuildReport, BuildRequest, RunError, RunReport, RunRequest, SelfTestItem, SelfTestReport,
    SidecarRequest, SidecarResponse, ToolchainStatus, build_rattle, run_rattle, run_selftest,
    run_sidecar,
};
pub use samples::{
    SAMPLE_BANK_DIALECT, SAMPLE_BARE_COBS_NOSTD, SAMPLE_CAT_IO, SAMPLE_CONTRACTS_ARITH,
    SAMPLE_EVEN_MODEL,
};
pub use transpile::{
    ContractMode, ExtractedContract, ProjectTranspileReport, RattleDialect, TranspileError,
    TranspileOptions, TranspileOutput, lower_antt_expr, transpile_path, transpile_source,
};

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn transpiles_all_builtin_rattle_samples_cleanly() {
        let bank = transpile_source(SAMPLE_BANK_DIALECT, &TranspileOptions::default());
        assert_eq!(bank.dialect, RattleDialect::Rust);
        assert!(bank.rust_source.contains("fn transfer"));
        assert!(!bank.rust_source.contains("#![dialect(Rust)]\n"));

        let even = transpile_source(SAMPLE_EVEN_MODEL, &TranspileOptions::default());
        assert_eq!(even.dialect, RattleDialect::Rattle);
        assert!(even.ghost_items_stripped >= 2);
        assert_eq!(even.contracts.len(), 4);
        assert!(even.rust_source.contains("#[derive(Debug)]"));
        assert!(!even.rust_source.contains("impl Model for Even"));

        let cat = transpile_source(SAMPLE_CAT_IO, &TranspileOptions::default());
        assert!(cat.injected_compat_shim);
        assert!(cat.wrapped_main_u8);
        assert_eq!(cat.contracts.len(), 8);
        assert!(cat.rust_source.contains("fn __rattle_main() -> u8"));
        assert!(cat.rust_source.contains("std::process::ExitCode::from(__rattle_main())"));

        let arith = transpile_source(SAMPLE_CONTRACTS_ARITH, &TranspileOptions::default());
        assert_eq!(arith.contracts.len(), 3);
        assert_eq!(arith.lowered_contract_count(), 3);
        assert!(arith.rust_source.contains("assert!(b != 0"));

        let kani = transpile_source(
            SAMPLE_CONTRACTS_ARITH,
            &TranspileOptions {
                contracts: ContractMode::KaniProof,
                ..TranspileOptions::default()
            },
        );
        assert!(kani.rust_source.contains("kani::assume(b != 0)"));
        assert!(kani.rust_source.contains("kani::assert("));
    }

    #[test]
    fn lowers_antt_predicates_and_skips_higher_order_terms() {
        assert_eq!(
            lower_antt_expr("b ≠ 0 × a ≤ 100", false).as_deref(),
            Some("b != 0 && a <= 100")
        );
        assert_eq!(
            lower_antt_expr("result ≥ x × result ≥ y", true).as_deref(),
            Some("__rattle_result >= x && __rattle_result >= y")
        );
        assert_eq!(
            lower_antt_expr("length out ≥ length input + 2", false).as_deref(),
            Some("out.len() >= input.len() + 2")
        );
        assert_eq!(
            lower_antt_expr("x +ℤ pos 1 >ℤ pos 0", false).as_deref(),
            Some("x + 1 > 0")
        );
        assert!(lower_antt_expr("specs.Behind io.old []", false).is_none());
        assert!(lower_antt_expr("∀ x. x ≥ 0", false).is_none());
    }

    #[test]
    fn full_selftest_passes_end_to_end() {
        let report = run_selftest();
        assert!(report.passed(), "Rattle selftest failed:\n{report}");
    }
}
