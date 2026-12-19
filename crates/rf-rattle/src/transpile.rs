//! Rattle（`.rt` / `.rs` 方言）→ Rust（Edition 2024）强兼容词法与语法降级引擎。
//!
//! 支持直接消费 Anthropic Rattle 源码（包含 `#![dialect(Rust)]`、`#![never_panics]`、
//! `#![total]`、`#[total]`、`#[partial]`、`#[never_panics]`、`#[unconfined]`、
//! `#[derive(Drop)]`、`requires`/`ensures`/`always`/`total_if`/`panics_only_if`/
//! `limited_to`/`decreases`/`invariant` 契约子句、`ghost` 字段/块/函数/类型模型、
//! `proof { ... }`、`impl Model for ...`、`std::io::{Errno, read, write}` 以及
//! `fn main() -> u8`），在不改动原 `.rt` 源码的前提下生成可被 `rustc` / LLVM
//! 全后端（macOS / Windows / Linux / ARM64 / RISC-V / Cortex-M 裸机 / WASM）
//! 直接编译执行的标准 Rust 源码，并可将可判定 AnTT 契约降级为运行期断言或 Kani 证明义务。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 契约在跨后端 Rust 输出中的降级模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContractMode {
    /// 将可判定 AnTT 契约降级为运行期 `assert!` 前置/后置检查（默认，兼顾强兼容与安全防线）。
    #[default]
    RuntimeChecks,
    /// 完全擦除契约，仅保留结构化文档注释（零开销，适合 `#![no_std]` 裸机与极限性能）。
    Erase,
    /// 生成 `#[cfg(kani)]` 的 `kani::assume` / `kani::assert` 形式化验证义务，并在非 Kani 构建下保留运行期检查。
    KaniProof,
}

impl ContractMode {
    /// 从命令行参数解析契约模式。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "check" | "runtime" | "runtime_checks" | "assert" => Some(Self::RuntimeChecks),
            "erase" | "strip" | "none" => Some(Self::Erase),
            "kani" | "kani_proof" | "proof" => Some(Self::KaniProof),
            _ => None,
        }
    }

    /// 简短显示名。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RuntimeChecks => "check",
            Self::Erase => "erase",
            Self::KaniProof => "kani",
        }
    }
}

/// 源码方言。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RattleDialect {
    /// 纯 Rattle（默认 `.rt`）。
    #[default]
    Rattle,
    /// Rust 方言（`.rs` 或声明了 `#![dialect(Rust)]` 的 `.rt`）。
    Rust,
}

/// 转译选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranspileOptions {
    /// 契约处理模式。
    pub contracts: ContractMode,
    /// 目标是否为无操作系统 `#![no_std]` 裸机环境（不注入 `std` 垫片与 `ExitCode` 包装）。
    pub no_std: bool,
    /// 是否将 `main() -> u8` 自动包装为 `std::process::ExitCode`。
    pub wrap_main_u8: bool,
    /// 源文件名提示（用于判断 `.rs` 默认方言和注释溯源）。
    pub source_name: Option<String>,
    /// 当前文件是否为 crate 根模块（决定是否在文件末尾注入 `pub(crate) mod __rattle_compat`）。
    pub is_crate_root: bool,
}

impl Default for TranspileOptions {
    fn default() -> Self {
        Self {
            contracts: ContractMode::RuntimeChecks,
            no_std: false,
            wrap_main_u8: true,
            source_name: None,
            is_crate_root: true,
        }
    }
}

/// 从 `.rt` 源码中提取的一条 Rattle 契约。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedContract {
    /// 所属函数或闭包名。
    pub item: String,
    /// 契约关键字（`requires` / `ensures` / `always` / `total_if` / `panics_only_if` / `limited_to` / `decreases` / `invariant`）。
    pub kind: String,
    /// 可选资源绑定名（例如 `requires io { ... }` 中的 `io`）。
    pub binder: Option<String>,
    /// 原始 AnTT 命题文本（去除外层花括号）。
    pub antt_expr: String,
    /// 是否成功降级为可执行的 Rust / Kani 布尔表达式。
    pub lowered_expr: Option<String>,
}

/// 单文件转译产物与结构化分析报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranspileOutput {
    /// 生成的标准 Rust（Edition 2024）源码。
    pub rust_source: String,
    /// 检测到的方言。
    pub dialect: RattleDialect,
    /// 提取的全部契约子句。
    pub contracts: Vec<ExtractedContract>,
    /// 剥离或改写的 Rattle 专属属性列表。
    pub stripped_attributes: Vec<String>,
    /// 剥离的 `ghost` / `proof` / `Model` 项计数。
    pub ghost_items_stripped: usize,
    /// 源码中检测到的 `unsafe` 块/函数数量。
    pub unsafe_count: usize,
    /// 是否检测到 `#![no_std]`。
    pub has_no_std: bool,
    /// 是否注入了 `rattle_compat` 兼容垫片（`io::{read, write, Errno}` / `marker::Model`）。
    pub injected_compat_shim: bool,
    /// 是否重写了 `fn main() -> u8`。
    pub wrapped_main_u8: bool,
    /// 兼容提示与告警。
    pub warnings: Vec<String>,
}

impl TranspileOutput {
    /// 成功降级为运行期/Kani 断言的契约数量。
    pub fn lowered_contract_count(&self) -> usize {
        self.contracts
            .iter()
            .filter(|c| c.lowered_expr.is_some())
            .count()
    }
}

/// 目录级转译产物汇总。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectTranspileReport {
    /// 输入目录或根文件路径。
    pub input_root: PathBuf,
    /// 输出目录路径。
    pub output_dir: PathBuf,
    /// 入口 `.rs` 文件路径（例如 `src/main.rs` 或 `src/lib.rs`）。
    pub entry_rust_file: PathBuf,
    /// 是否为可执行程序入口（存在 `main`）。
    pub is_binary: bool,
    /// 已转译文件数。
    pub files_transpiled: usize,
    /// 提取契约总数。
    pub total_contracts: usize,
    /// 成功降级为可执行断言的契约总数。
    pub lowered_contracts: usize,
    /// 剥离的 ghost/proof 项总数。
    pub ghost_items_stripped: usize,
    /// 各文件明细。
    pub warnings: Vec<String>,
}

/// 转译错误。
#[derive(Debug, Error)]
pub enum TranspileError {
    /// I/O 失败。
    #[error("读写文件失败（{path}）：{source}")]
    Io {
        /// 路径。
        path: PathBuf,
        /// 底层错误。
        #[source]
        source: std::io::Error,
    },
    /// 入口文件未找到。
    #[error("未找到 Rattle 入口文件（期望 .rt/.rs 文件或包含 src/main.rt、src/lib.rt 的目录）：{0}")]
    EntryNotFound(PathBuf),
}

/// 词法单元类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokKind {
    Ident,
    Lifetime,
    Number,
    String,
    Char,
    Comment,
    Whitespace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Punct,
}

/// 带字节跨度的词法单元。
#[derive(Debug, Clone, Copy)]
struct Tok {
    kind: TokKind,
    start: usize,
    end: usize,
}

impl Tok {
    fn text<'a>(&self, src: &'a str) -> &'a str {
        src.get(self.start..self.end).unwrap_or("")
    }

    fn is_trivia(&self) -> bool {
        matches!(self.kind, TokKind::Whitespace | TokKind::Comment)
    }
}

/// 精确扫描 Rattle / Rust 词法流（正确处理嵌套块注释、原始字符串 `r#"..."#`、生命周期 `'a`、Unicode 数学符号）。
fn tokenize(src: &str) -> Vec<Tok> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::with_capacity(len / 4 + 16);

    while i < len {
        let start = i;
        let b = bytes[i];

        // 空白
        if b.is_ascii_whitespace() {
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            out.push(Tok {
                kind: TokKind::Whitespace,
                start,
                end: i,
            });
            continue;
        }

        // 行注释
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(Tok {
                kind: TokKind::Comment,
                start,
                end: i,
            });
            continue;
        }

        // 可嵌套块注释
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            out.push(Tok {
                kind: TokKind::Comment,
                start,
                end: i,
            });
            continue;
        }

        // 原始字符串：r"..." / r#"..."# / br#"..."# / cr#"..."#
        if let Some(end) = scan_raw_string(bytes, i) {
            out.push(Tok {
                kind: TokKind::String,
                start,
                end,
            });
            i = end;
            continue;
        }

        // 字节/C 字符串：b"..." / c"..."
        if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'"' {
            let end = scan_quoted_string(bytes, i + 1);
            out.push(Tok {
                kind: TokKind::String,
                start,
                end,
            });
            i = end;
            continue;
        }

        // 字节字符：b'x'
        if b == b'b'
            && i + 1 < len
            && bytes[i + 1] == b'\''
            && let Some(end) = scan_char_literal(src, i + 1)
        {
            out.push(Tok {
                kind: TokKind::Char,
                start,
                end,
            });
            i = end;
            continue;
        }

        // 普通字符串
        if b == b'"' {
            let end = scan_quoted_string(bytes, i);
            out.push(Tok {
                kind: TokKind::String,
                start,
                end,
            });
            i = end;
            continue;
        }

        // 字符字面量 vs 生命周期
        if b == b'\'' {
            if let Some(end) = scan_char_literal(src, i) {
                out.push(Tok {
                    kind: TokKind::Char,
                    start,
                    end,
                });
                i = end;
                continue;
            }
            // 生命周期：'ident 或 '_
            let mut j = i + 1;
            if j < len && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'_') {
                while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                out.push(Tok {
                    kind: TokKind::Lifetime,
                    start,
                    end: j,
                });
                i = j;
                continue;
            }
            out.push(Tok {
                kind: TokKind::Punct,
                start,
                end: i + 1,
            });
            i += 1;
            continue;
        }

        // 原始标识符 r#ident
        if b == b'r'
            && i + 2 < len
            && bytes[i + 1] == b'#'
            && (bytes[i + 2].is_ascii_alphabetic() || bytes[i + 2] == b'_')
        {
            i += 2;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(Tok {
                kind: TokKind::Ident,
                start,
                end: i,
            });
            continue;
        }

        // 数字字面量
        if b.is_ascii_digit() {
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
            {
                i += 1;
            }
            out.push(Tok {
                kind: TokKind::Number,
                start,
                end: i,
            });
            continue;
        }

        // 标识符（支持 UTF-8 字母）
        if let Some(ch) = src.get(i..).and_then(|s| s.chars().next()) {
            if ch.is_alphabetic() || ch == '_' {
                i += ch.len_utf8();
                while let Some(next_ch) = src.get(i..).and_then(|s| s.chars().next()) {
                    if next_ch.is_alphanumeric() || next_ch == '_' {
                        i += next_ch.len_utf8();
                    } else {
                        break;
                    }
                }
                out.push(Tok {
                    kind: TokKind::Ident,
                    start,
                    end: i,
                });
                continue;
            }

            // 括号
            let delim = match ch {
                '(' => Some(TokKind::LParen),
                ')' => Some(TokKind::RParen),
                '[' => Some(TokKind::LBracket),
                ']' => Some(TokKind::RBracket),
                '{' => Some(TokKind::LBrace),
                '}' => Some(TokKind::RBrace),
                _ => None,
            };
            if let Some(kind) = delim {
                i += ch.len_utf8();
                out.push(Tok {
                    kind,
                    start,
                    end: i,
                });
                continue;
            }

            // 双字符标点
            if i + 1 < len {
                let pair = &bytes[i..i + 2];
                if matches!(
                    pair,
                    b"->" | b"=>" | b"::" | b".." | b"==" | b"!=" | b"<=" | b">=" | b"&&" | b"||"
                        | b"+=" | b"-=" | b"*=" | b"/=" | b"%=" | b"&=" | b"|=" | b"^=" | b"<<"
                        | b">>"
                ) {
                    i += 2;
                    out.push(Tok {
                        kind: TokKind::Punct,
                        start,
                        end: i,
                    });
                    continue;
                }
            }

            i += ch.len_utf8();
            out.push(Tok {
                kind: TokKind::Punct,
                start,
                end: i,
            });
            continue;
        }

        i += 1;
    }
    out
}

fn scan_quoted_string(bytes: &[u8], quote_pos: usize) -> usize {
    let mut i = quote_pos + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'"' {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    if i >= bytes.len() {
        return None;
    }
    if (bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < bytes.len() && bytes[i + 1] == b'r' {
        i += 2;
    } else if bytes[i] == b'r' {
        i += 1;
    } else {
        return None;
    }
    let mut hashes = 0usize;
    while i < bytes.len() && bytes[i] == b'#' {
        hashes += 1;
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'"' {
        return None;
    }
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut k = 0usize;
            while k < hashes && i + 1 + k < bytes.len() && bytes[i + 1 + k] == b'#' {
                k += 1;
            }
            if k == hashes {
                return Some(i + 1 + hashes);
            }
        }
        i += 1;
    }
    Some(bytes.len())
}

fn scan_char_literal(src: &str, quote_pos: usize) -> Option<usize> {
    let rest = src.get(quote_pos + 1..)?;
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;
    if first == '\'' || first == '\n' || first == '\r' {
        return None;
    }
    if first == '\\' {
        // 转义字符：\n, \x7f, \u{...}
        let (_, esc) = chars.next()?;
        if esc == 'u' {
            let mut found_end = false;
            for (offset, ch) in chars {
                if ch == '}' {
                    found_end = true;
                } else if found_end {
                    return (ch == '\'').then_some(quote_pos + 1 + offset + 1);
                } else if ch == '\n' {
                    return None;
                }
            }
            return None;
        }
        for (offset, ch) in chars {
            if ch == '\'' {
                return Some(quote_pos + 1 + offset + 1);
            }
            if ch == '\n' || offset > 8 {
                return None;
            }
        }
        return None;
    }
    let (next_off, next_ch) = chars.next()?;
    (next_ch == '\'').then_some(quote_pos + 1 + next_off + 1)
}

/// 跳过空白与注释，返回下一个非 trivia token 下标。
fn next_sig(tokens: &[Tok], mut idx: usize) -> Option<usize> {
    while idx < tokens.len() {
        if !tokens[idx].is_trivia() {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

/// 从左括号 token 出发，查找匹配的右括号下标。
fn find_matching(tokens: &[Tok], open_idx: usize) -> Option<usize> {
    let open = tokens.get(open_idx)?.kind;
    let close = match open {
        TokKind::LParen => TokKind::RParen,
        TokKind::LBracket => TokKind::RBracket,
        TokKind::LBrace => TokKind::RBrace,
        _ => return None,
    };
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        if tok.kind == open {
            depth += 1;
        } else if tok.kind == close {
            depth -= 1;
            if depth == 0 {
                return Some(idx);
            }
        }
    }
    None
}

/// 文本替换补丁（按源码字节区间操作，互不重叠）。
#[derive(Debug, Clone)]
struct Edit {
    start: usize,
    end: usize,
    replacement: String,
}

/// 函数参数元信息，用于安全判断 `ensures` 契约降级。
#[derive(Debug, Clone)]
struct ParamInfo {
    name: String,
    is_ref: bool,
    is_mut_ref: bool,
    is_copy_primitive: bool,
    is_mut_binding: bool,
}

const CONTRACT_KEYWORDS: &[&str] = &[
    "requires",
    "ensures",
    "always",
    "total_if",
    "panics_only_if",
    "limited_to",
    "decreases",
    "invariant",
];

const RATTLE_CRATE_ATTRS: &[&str] = &[
    "dialect",
    "total",
    "never_panics",
    "targets",
    "unconfined",
];

const RATTLE_ITEM_ATTRS: &[&str] = &["total", "partial", "never_panics", "unconfined"];

/// 将单个 Rattle（`.rt` / `.rs`）源码字符串转译为全后端可编译的标准 Rust（Edition 2024）源码。
pub fn transpile_source(src: &str, options: &TranspileOptions) -> TranspileOutput {
    let tokens = tokenize(src);
    let mut edits: Vec<Edit> = Vec::new();
    let mut contracts: Vec<ExtractedContract> = Vec::new();
    let mut stripped_attributes: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut ghost_items_stripped = 0usize;
    let mut unsafe_count = 0usize;
    let mut has_no_std = options.no_std;
    let mut dialect = match options.source_name.as_deref() {
        Some(name) if name.ends_with(".rs") => RattleDialect::Rust,
        _ => RattleDialect::Rattle,
    };
    let mut wrapped_main_u8 = false;
    let mut needs_io_shim = false;
    let mut needs_model_shim = false;
    // 记录已被整块移除的字节区间，避免嵌套生成冲突 edit。
    let mut covered_until = 0usize;

    let mut i = 0usize;
    while i < tokens.len() {
        let tok = tokens[i];
        if tok.start < covered_until || tok.is_trivia() {
            i += 1;
            continue;
        }
        let text = tok.text(src);

        // 1. 统计 unsafe
        if tok.kind == TokKind::Ident && text == "unsafe" {
            unsafe_count += 1;
            i += 1;
            continue;
        }

        // 2. 属性：#![...] 与 #[...]
        if tok.kind == TokKind::Punct && text == "#" {
            if let Some((end_idx, is_inner, bracket_open, bracket_close)) =
                parse_attribute(&tokens, src, i)
            {
                let attr_body = src
                    .get(tokens[bracket_open].end..tokens[bracket_close].start)
                    .unwrap_or("")
                    .trim();
                let attr_head = attr_body
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .next()
                    .unwrap_or("");
                let full_attr = src
                    .get(tok.start..tokens[end_idx].end)
                    .unwrap_or("")
                    .to_owned();

                if is_inner && attr_head == "no_std" {
                    has_no_std = true;
                }

                if is_inner && RATTLE_CRATE_ATTRS.contains(&attr_head) {
                    if attr_head == "dialect" {
                        if attr_body.contains("Rust") {
                            dialect = RattleDialect::Rust;
                        } else if attr_body.contains("Rattle") {
                            dialect = RattleDialect::Rattle;
                        }
                    }
                    stripped_attributes.push(full_attr.clone());
                    edits.push(Edit {
                        start: tok.start,
                        end: tokens[end_idx].end,
                        replacement: format!("/* [rattle] {full_attr} */"),
                    });
                    covered_until = tokens[end_idx].end;
                    i = end_idx + 1;
                    continue;
                }

                if !is_inner && RATTLE_ITEM_ATTRS.contains(&attr_head) {
                    stripped_attributes.push(full_attr.clone());
                    edits.push(Edit {
                        start: tok.start,
                        end: tokens[end_idx].end,
                        replacement: format!("/* [rattle] {full_attr} */"),
                    });
                    covered_until = tokens[end_idx].end;
                    i = end_idx + 1;
                    continue;
                }

                if !is_inner
                    && attr_head == "derive"
                    && let Some(rewritten) = rewrite_derive_drop(attr_body)
                {
                    stripped_attributes.push(full_attr);
                    let rep = match rewritten {
                        Some(new_list) => format!("#[derive({new_list})]"),
                        None => "/* [rattle] #[derive(Drop)] */".to_owned(),
                    };
                    edits.push(Edit {
                        start: tok.start,
                        end: tokens[end_idx].end,
                        replacement: rep,
                    });
                    covered_until = tokens[end_idx].end;
                    i = end_idx + 1;
                    continue;
                }
            }
            i += 1;
            continue;
        }

        // 3. `use std::io::{..., Errno}` / `use std::marker::Model` 垫片改写
        if tok.kind == TokKind::Ident
            && text == "use"
            && !has_no_std
            && let Some(semi_idx) = find_stmt_end(&tokens, src, i)
        {
            let use_text = src.get(tok.start..tokens[semi_idx].end).unwrap_or("");
            if use_text.contains("std::io") && use_text.contains("Errno") {
                needs_io_shim = true;
                let replaced = use_text.replace("std::io", "crate::__rattle_compat::io");
                edits.push(Edit {
                    start: tok.start,
                    end: tokens[semi_idx].end,
                    replacement: replaced,
                });
                covered_until = tokens[semi_idx].end;
                i = semi_idx + 1;
                continue;
            }
            if use_text.contains("std::marker::Model")
                || (use_text.contains("std::marker") && use_text.contains("Model"))
            {
                needs_model_shim = true;
                let replaced = use_text.replace("std::marker", "crate::__rattle_compat::marker");
                edits.push(Edit {
                    start: tok.start,
                    end: tokens[semi_idx].end,
                    replacement: replaced,
                });
                covered_until = tokens[semi_idx].end;
                i = semi_idx + 1;
                continue;
            }
        }

        // 4. `impl ... Model for ... { ... }` 数学模型块剥离
        if tok.kind == TokKind::Ident
            && text == "impl"
            && let Some((brace_open, brace_close, is_model_impl)) =
                inspect_impl_model(&tokens, src, i)
            && is_model_impl
        {
            let _ = brace_open;
            ghost_items_stripped += 1;
            edits.push(Edit {
                start: tok.start,
                end: tokens[brace_close].end,
                replacement: "/* [rattle] impl Model stripped */".to_owned(),
            });
            covered_until = tokens[brace_close].end;
            i = brace_close + 1;
            continue;
        }

        // 5. `ghost` 项 / 字段 / 语句 / 代码块 剥离（仅在 Rattle 方言或明确语法形式下触发，避免误伤 `.rs` 中的普通变量名）
        if tok.kind == TokKind::Ident
            && text == "ghost"
            && let Some(end_byte) = parse_ghost_construct(&tokens, src, i, dialect)
        {
            // 如果前面紧跟着 `pub` 且位于结构体字段或顶层项位置，一并覆盖
            let start_byte = maybe_include_leading_pub(&tokens, src, i, covered_until);
            ghost_items_stripped += 1;
            edits.push(Edit {
                start: start_byte,
                end: end_byte,
                replacement: "/* [rattle] ghost stripped */".to_owned(),
            });
            covered_until = end_byte;
            while i < tokens.len() && tokens[i].start < covered_until {
                i += 1;
            }
            continue;
        }

        // 6. `proof { ... }` 块剥离
        if tok.kind == TokKind::Ident
            && text == "proof"
            && let Some(next_i) = next_sig(&tokens, i + 1)
            && tokens[next_i].kind == TokKind::LBrace
            && let Some(close_i) = find_matching(&tokens, next_i)
        {
            ghost_items_stripped += 1;
            let mut end_byte = tokens[close_i].end;
            if let Some(after) = next_sig(&tokens, close_i + 1)
                && tokens[after].text(src) == ";"
            {
                end_byte = tokens[after].end;
            }
            edits.push(Edit {
                start: tok.start,
                end: end_byte,
                replacement: "/* [rattle] proof block stripped */".to_owned(),
            });
            covered_until = end_byte;
            i = close_i + 1;
            continue;
        }

        // 7. 函数定义：`fn name(...) [-> Ret] [where ...] [contracts...] { body }` 或 trait 声明 `;`
        if tok.kind == TokKind::Ident
            && text == "fn"
            && let Some(fn_result) = process_fn_item(
                &tokens,
                src,
                i,
                options,
                has_no_std,
                &mut contracts,
                &mut warnings,
            )
        {
            if fn_result.wrapped_main_u8 {
                wrapped_main_u8 = true;
            }
            for edit in fn_result.edits {
                edits.push(edit);
            }
            i = fn_result.resume_idx;
            continue;
        }

        // 8. 闭包上的契约子句：`|args| panics_only_if { ... } { body }` / `requires { ... }`
        if tok.kind == TokKind::Punct
            && text == "|"
            && let Some(closure_end) =
                process_closure_contracts(&tokens, src, i, &mut contracts, &mut edits)
        {
            i = closure_end;
            continue;
        }

        i += 1;
    }

    // 检查是否直接调用了 `io::read(` / `io::write(` 但没有 `Errno`
    if !has_no_std
        && !needs_io_shim
        && (src.contains("io::read(") || src.contains("io::write("))
        && src.contains("use std::io")
    {
        needs_io_shim = true;
        warnings.push(
            "检测到 Rattle 风格 `io::read`/`io::write` 文件描述符调用，已自动注入跨平台兼容垫片。"
                .to_owned(),
        );
    }

    // 应用所有非重叠补丁
    let mut rust_source = apply_edits(src, &mut edits);

    // 若重写了 `fn main() -> u8`，在文件末尾补上标准 Rust `ExitCode` 入口
    if wrapped_main_u8 && !has_no_std {
        rust_source.push_str(
            "\n\nfn main() -> std::process::ExitCode {\n    std::process::ExitCode::from(__rattle_main())\n}\n",
        );
    }

    // 注入零 unsafe 跨平台 `rattle_compat` 垫片（仅在 crate 根模块注入，避免子模块重复定义）
    let injected_compat_shim = !has_no_std && (needs_io_shim || needs_model_shim);
    if injected_compat_shim && options.is_crate_root {
        rust_source.push_str(RATTLE_COMPAT_SHIM);
    }

    TranspileOutput {
        rust_source,
        dialect,
        contracts,
        stripped_attributes,
        ghost_items_stripped,
        unsafe_count,
        has_no_std,
        injected_compat_shim,
        wrapped_main_u8,
        warnings,
    }
}

/// 将单个 `.rt`/`.rs` 文件或整个 Rattle 目录转译到指定输出目录，保持模块层次并自动把 `.rt` 转为 `.rs`。
pub fn transpile_path(
    input: &Path,
    output_dir: &Path,
    options: &TranspileOptions,
) -> Result<ProjectTranspileReport, TranspileError> {
    fs::create_dir_all(output_dir).map_err(|source| TranspileError::Io {
        path: output_dir.to_path_buf(),
        source,
    })?;

    if input.is_file() {
        let src = fs::read_to_string(input).map_err(|source| TranspileError::Io {
            path: input.to_path_buf(),
            source,
        })?;
        let mut opts = options.clone();
        opts.source_name = input
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_owned);
        let out = transpile_source(&src, &opts);
        let stem = input
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("main");
        let entry_file = output_dir.join(format!("{stem}.rs"));
        fs::write(&entry_file, &out.rust_source).map_err(|source| TranspileError::Io {
            path: entry_file.clone(),
            source,
        })?;
        let is_binary = out.wrapped_main_u8 || contains_fn_main(&out.rust_source);
        return Ok(ProjectTranspileReport {
            input_root: input.to_path_buf(),
            output_dir: output_dir.to_path_buf(),
            entry_rust_file: entry_file,
            is_binary,
            files_transpiled: 1,
            total_contracts: out.contracts.len(),
            lowered_contracts: out.lowered_contract_count(),
            ghost_items_stripped: out.ghost_items_stripped,
            warnings: out.warnings,
        });
    }

    if !input.is_dir() {
        return Err(TranspileError::EntryNotFound(input.to_path_buf()));
    }

    let src_dir = if input.join("src").is_dir() {
        input.join("src")
    } else {
        input.to_path_buf()
    };

    let mut files = Vec::new();
    collect_source_files(&src_dir, &mut files)?;
    if files.is_empty() {
        return Err(TranspileError::EntryNotFound(input.to_path_buf()));
    }

    let mut total_contracts = 0usize;
    let mut lowered_contracts = 0usize;
    let mut ghost_items_stripped = 0usize;
    let mut warnings = Vec::new();
    let mut entry_main: Option<PathBuf> = None;
    let mut entry_lib: Option<PathBuf> = None;
    let mut first_file: Option<PathBuf> = None;
    let mut any_submodule_needs_shim = false;
    let mut root_injected_shim = false;

    let out_src_dir = output_dir.join("src");
    fs::create_dir_all(&out_src_dir).map_err(|source| TranspileError::Io {
        path: out_src_dir.clone(),
        source,
    })?;

    for file in &files {
        let rel = file.strip_prefix(&src_dir).unwrap_or(file.as_path());
        let mut dest = out_src_dir.join(rel);
        if dest.extension().and_then(|e| e.to_str()) == Some("rt") {
            dest.set_extension("rs");
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|source| TranspileError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let raw = fs::read_to_string(file).map_err(|source| TranspileError::Io {
            path: file.clone(),
            source,
        })?;
        let is_root = dest == out_src_dir.join("main.rs") || dest == out_src_dir.join("lib.rs");
        let mut opts = options.clone();
        opts.source_name = file.file_name().and_then(|s| s.to_str()).map(str::to_owned);
        opts.is_crate_root = is_root || files.len() == 1;
        let out = transpile_source(&raw, &opts);
        if out.injected_compat_shim {
            if opts.is_crate_root {
                root_injected_shim = true;
            } else {
                any_submodule_needs_shim = true;
            }
        }
        total_contracts += out.contracts.len();
        lowered_contracts += out.lowered_contract_count();
        ghost_items_stripped += out.ghost_items_stripped;
        warnings.extend(out.warnings);

        fs::write(&dest, &out.rust_source).map_err(|source| TranspileError::Io {
            path: dest.clone(),
            source,
        })?;

        if first_file.is_none() {
            first_file = Some(dest.clone());
        }
        if dest == out_src_dir.join("main.rs") {
            entry_main = Some(dest);
        } else if dest == out_src_dir.join("lib.rs") {
            entry_lib = Some(dest);
        }
    }

    let (entry_rust_file, is_binary) = if let Some(m) = entry_main {
        (m, true)
    } else if let Some(l) = entry_lib {
        (l, false)
    } else if let Some(f) = first_file {
        let content = fs::read_to_string(&f).unwrap_or_default();
        let is_bin = contains_fn_main(&content);
        (f, is_bin)
    } else {
        return Err(TranspileError::EntryNotFound(input.to_path_buf()));
    };

    if any_submodule_needs_shim && !root_injected_shim && !options.no_std {
        let mut root_src = fs::read_to_string(&entry_rust_file).unwrap_or_default();
        root_src.push_str(RATTLE_COMPAT_SHIM);
        fs::write(&entry_rust_file, root_src).map_err(|source| TranspileError::Io {
            path: entry_rust_file.clone(),
            source,
        })?;
    }

    Ok(ProjectTranspileReport {
        input_root: input.to_path_buf(),
        output_dir: output_dir.to_path_buf(),
        entry_rust_file,
        is_binary,
        files_transpiled: files.len(),
        total_contracts,
        lowered_contracts,
        ghost_items_stripped,
        warnings,
    })
}

fn collect_source_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), TranspileError> {
    let entries = fs::read_dir(dir).map_err(|source| TranspileError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let mut paths: Vec<PathBuf> = Vec::new();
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
                collect_source_files(&path, out)?;
            }
        } else if matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("rt" | "rs")
        ) {
            out.push(path);
        }
    }
    Ok(())
}

fn contains_fn_main(src: &str) -> bool {
    src.contains("fn main(") || src.contains("fn main (")
}

/// 解析 `#![...]` 或 `#[...]`，返回 `(close_bracket_idx, is_inner, open_bracket_idx, close_bracket_idx)`。
fn parse_attribute(
    tokens: &[Tok],
    src: &str,
    hash_idx: usize,
) -> Option<(usize, bool, usize, usize)> {
    let next = next_sig(tokens, hash_idx + 1)?;
    let (is_inner, bracket_idx) = if tokens[next].text(src) == "!" {
        let b = next_sig(tokens, next + 1)?;
        (true, b)
    } else {
        (false, next)
    };
    if tokens[bracket_idx].kind != TokKind::LBracket {
        return None;
    }
    let close = find_matching(tokens, bracket_idx)?;
    Some((close, is_inner, bracket_idx, close))
}

/// 若 `#[derive(...)]` 中包含 Rattle 专属的 `Drop`，返回 `Some(Some(剩余列表))` 或 `Some(None)`（全部移除）。
fn rewrite_derive_drop(attr_body: &str) -> Option<Option<String>> {
    let open = attr_body.find('(')?;
    let close = attr_body.rfind(')')?;
    if close <= open {
        return None;
    }
    let inner = &attr_body[open + 1..close];
    let mut found_drop = false;
    let mut kept = Vec::new();
    for item in inner.split(',') {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "Drop" {
            found_drop = true;
        } else {
            kept.push(trimmed);
        }
    }
    if !found_drop {
        return None;
    }
    if kept.is_empty() {
        Some(None)
    } else {
        Some(Some(kept.join(", ")))
    }
}

fn find_stmt_end(tokens: &[Tok], src: &str, start_idx: usize) -> Option<usize> {
    let mut idx = start_idx;
    while idx < tokens.len() {
        let t = tokens[idx];
        match t.kind {
            TokKind::LBrace | TokKind::LParen | TokKind::LBracket => {
                idx = find_matching(tokens, idx)? + 1;
                continue;
            }
            TokKind::Punct if t.text(src) == ";" => return Some(idx),
            _ => idx += 1,
        }
    }
    None
}

/// 判断 `impl ... Model for ... { ... }`。
fn inspect_impl_model(tokens: &[Tok], src: &str, impl_idx: usize) -> Option<(usize, usize, bool)> {
    let mut idx = impl_idx + 1;
    let mut saw_model = false;
    let mut saw_for = false;
    while idx < tokens.len() {
        let t = tokens[idx];
        if t.is_trivia() {
            idx += 1;
            continue;
        }
        match t.kind {
            TokKind::LBrace => {
                let close = find_matching(tokens, idx)?;
                return Some((idx, close, saw_model && saw_for));
            }
            TokKind::LParen | TokKind::LBracket => {
                idx = find_matching(tokens, idx)? + 1;
                continue;
            }
            TokKind::Punct if t.text(src) == ";" => return None,
            TokKind::Ident => {
                let word = t.text(src);
                if word == "Model" && !saw_for {
                    saw_model = true;
                } else if word == "for" {
                    saw_for = true;
                }
                idx += 1;
            }
            _ => idx += 1,
        }
    }
    None
}

/// 检查 `ghost` 前面是否紧跟 `pub` 或 `pub(...)`。
fn maybe_include_leading_pub(
    tokens: &[Tok],
    src: &str,
    ghost_idx: usize,
    covered_until: usize,
) -> usize {
    let mut k = ghost_idx;
    while k > 0 {
        k -= 1;
        if tokens[k].is_trivia() {
            continue;
        }
        if tokens[k].start < covered_until {
            return tokens[ghost_idx].start;
        }
        if tokens[k].kind == TokKind::Ident && tokens[k].text(src) == "pub" {
            return tokens[k].start;
        }
        // `pub(crate) ghost`
        if tokens[k].kind == TokKind::RParen {
            let mut depth = 1usize;
            let mut m = k;
            while m > 0 && depth > 0 {
                m -= 1;
                match tokens[m].kind {
                    TokKind::RParen => depth += 1,
                    TokKind::LParen => depth -= 1,
                    _ => {}
                }
            }
            let mut p = m;
            while p > 0 {
                p -= 1;
                if tokens[p].is_trivia() {
                    continue;
                }
                if tokens[p].start >= covered_until
                    && tokens[p].kind == TokKind::Ident
                    && tokens[p].text(src) == "pub"
                {
                    return tokens[p].start;
                }
                break;
            }
        }
        break;
    }
    tokens[ghost_idx].start
}

/// 解析各类 `ghost` 语法构造，返回应剥离到的字节结束位置。
fn parse_ghost_construct(
    tokens: &[Tok],
    src: &str,
    ghost_idx: usize,
    dialect: RattleDialect,
) -> Option<usize> {
    let next = next_sig(tokens, ghost_idx + 1)?;
    let nt = tokens[next];
    let ntext = nt.text(src);

    // 1. `ghost { ... };` 或 `ghost { ... }`
    if nt.kind == TokKind::LBrace {
        let close = find_matching(tokens, next)?;
        let mut end_byte = tokens[close].end;
        if let Some(after) = next_sig(tokens, close + 1)
            && tokens[after].text(src) == ";"
        {
            end_byte = tokens[after].end;
        }
        return Some(end_byte);
    }

    // 在纯 `.rs` 方言中，`ghost` 可作为普通变量名；只有紧跟特定语法关键字/结构时才作为 Rattle ghost 构造处理。
    if dialect == RattleDialect::Rust
        && !matches!(ntext, "fn" | "let" | "type" | "const" | "struct" | "enum")
    {
        // 也支持 `ghost ident: { ... },` 这种在 Rust 中绝不合法的结构体不变式字段
        if nt.kind == TokKind::Ident
            && let Some(colon) = next_sig(tokens, next + 1)
            && tokens[colon].text(src) == ":"
            && let Some(val) = next_sig(tokens, colon + 1)
            && tokens[val].kind == TokKind::LBrace
            && let Some(close) = find_matching(tokens, val)
        {
            let mut end_byte = tokens[close].end;
            if let Some(after) = next_sig(tokens, close + 1)
                && matches!(tokens[after].text(src), "," | ";")
            {
                end_byte = tokens[after].end;
            }
            return Some(end_byte);
        }
        return None;
    }

    // 2. `ghost fn ... { ... }` 或 `ghost fn ...;`
    if nt.kind == TokKind::Ident && ntext == "fn" {
        let mut idx = next + 1;
        while idx < tokens.len() {
            let t = tokens[idx];
            match t.kind {
                TokKind::LParen | TokKind::LBracket => {
                    idx = find_matching(tokens, idx)? + 1;
                }
                TokKind::LBrace => {
                    let close = find_matching(tokens, idx)?;
                    return Some(tokens[close].end);
                }
                TokKind::Punct if t.text(src) == ";" => return Some(t.end),
                _ => idx += 1,
            }
        }
        return None;
    }

    // 3. `ghost let ...;` / `ghost type ...;` / `ghost const ...;`
    if nt.kind == TokKind::Ident && matches!(ntext, "let" | "type" | "const") {
        let semi = find_stmt_end(tokens, src, next + 1)?;
        return Some(tokens[semi].end);
    }

    // 4. `ghost field: { ... },` 或 `ghost field: Type,` 或 `ghost Value = { ... };`
    if nt.kind == TokKind::Ident {
        let sep = next_sig(tokens, next + 1)?;
        let sep_text = tokens[sep].text(src);
        if sep_text == ":" || sep_text == "=" {
            let mut idx = sep + 1;
            while idx < tokens.len() {
                let t = tokens[idx];
                match t.kind {
                    TokKind::LBrace | TokKind::LParen | TokKind::LBracket => {
                        let close = find_matching(tokens, idx)?;
                        if let Some(after) = next_sig(tokens, close + 1)
                            && matches!(tokens[after].text(src), "," | ";")
                        {
                            return Some(tokens[after].end);
                        }
                        return Some(tokens[close].end);
                    }
                    TokKind::Punct if matches!(t.text(src), "," | ";") => return Some(t.end),
                    TokKind::RBrace => return Some(t.start),
                    _ => idx += 1,
                }
            }
        }
    }

    None
}

struct FnProcessResult {
    edits: Vec<Edit>,
    resume_idx: usize,
    wrapped_main_u8: bool,
}

/// 解析函数签名、提取并剥离所有 Rattle 契约子句、按 `ContractMode` 注入前置/后置检查或 Kani 证明义务，
/// 并支持自动改写 `fn main() -> u8`。
fn process_fn_item(
    tokens: &[Tok],
    src: &str,
    fn_idx: usize,
    options: &TranspileOptions,
    has_no_std: bool,
    contracts_out: &mut Vec<ExtractedContract>,
    warnings: &mut Vec<String>,
) -> Option<FnProcessResult> {
    let name_idx = next_sig(tokens, fn_idx + 1)?;
    if tokens[name_idx].kind != TokKind::Ident {
        return None;
    }
    let fn_name = tokens[name_idx].text(src).to_owned();

    // 检测前面的 `const` / `async` 修饰符
    let (is_const, is_async) = detect_fn_modifiers(tokens, src, fn_idx);

    // 跳过可选泛型 `<...>` 找到参数列表 `(...)`
    let mut idx = next_sig(tokens, name_idx + 1)?;
    if tokens[idx].text(src) == "<" {
        idx = skip_angle_generics(tokens, src, idx)?;
        idx = next_sig(tokens, idx)?;
    }
    if tokens[idx].kind != TokKind::LParen {
        return None;
    }
    let params_open = idx;
    let params_close = find_matching(tokens, params_open)?;
    let params_str = src
        .get(tokens[params_open].end..tokens[params_close].start)
        .unwrap_or("");
    let params = parse_params(params_str);

    // 解析可选返回类型 `-> RetType`、可选 `where`、以及任意数量的契约子句，直到 `{` 或 `;`
    let mut cursor = next_sig(tokens, params_close + 1)?;
    let mut ret_type_span: Option<(usize, usize)> = None;
    if tokens[cursor].text(src) == "->" {
        let ret_start_idx = next_sig(tokens, cursor + 1)?;
        let ret_start = tokens[ret_start_idx].start;
        let mut scan = ret_start_idx;
        let mut angle_depth = 0usize;
        let mut last_end = tokens[ret_start_idx].end;
        while scan < tokens.len() {
            let t = tokens[scan];
            if t.is_trivia() {
                scan += 1;
                continue;
            }
            if angle_depth == 0
                && (t.kind == TokKind::LBrace
                    || t.text(src) == ";"
                    || (t.kind == TokKind::Ident
                        && (t.text(src) == "where" || is_contract_clause(tokens, src, scan))))
            {
                break;
            }
            match t.kind {
                TokKind::LParen | TokKind::LBracket => {
                    let close = find_matching(tokens, scan)?;
                    last_end = tokens[close].end;
                    scan = close + 1;
                    continue;
                }
                TokKind::Punct if t.text(src) == "<" => angle_depth += 1,
                TokKind::Punct if t.text(src) == ">" => {
                    angle_depth = angle_depth.saturating_sub(1);
                }
                TokKind::Punct if t.text(src) == ">>" => {
                    angle_depth = angle_depth.saturating_sub(2);
                }
                _ => {}
            }
            last_end = t.end;
            scan += 1;
        }
        ret_type_span = Some((ret_start, last_end));
        cursor = scan;
    }

    // 收集契约子句（支持与 `where` 任意先后顺序）
    let mut clause_spans: Vec<(usize, usize)> = Vec::new();
    let mut fn_contracts: Vec<ExtractedContract> = Vec::new();

    while cursor < tokens.len() {
        let t = tokens[cursor];
        if t.is_trivia() {
            cursor += 1;
            continue;
        }
        if t.kind == TokKind::LBrace || t.text(src) == ";" {
            break;
        }
        if t.kind == TokKind::Ident && is_contract_clause(tokens, src, cursor) {
            let kind = t.text(src).to_owned();
            let start_byte = t.start;
            let after_kw = next_sig(tokens, cursor + 1)?;
            let (binder, brace_idx) = if tokens[after_kw].kind == TokKind::Ident {
                let b_idx = next_sig(tokens, after_kw + 1)?;
                (Some(tokens[after_kw].text(src).to_owned()), b_idx)
            } else {
                (None, after_kw)
            };
            if tokens[brace_idx].kind != TokKind::LBrace {
                break;
            }
            let close_brace = find_matching(tokens, brace_idx)?;
            let raw_expr = src
                .get(tokens[brace_idx].end..tokens[close_brace].start)
                .unwrap_or("")
                .trim()
                .to_owned();

            let ret_ty = ret_type_span
                .and_then(|(s, e)| src.get(s..e))
                .map(str::trim);
            let lowered_expr = if matches!(kind.as_str(), "requires" | "ensures")
                && binder.is_none()
            {
                lower_antt_predicate(&raw_expr, &params, kind == "ensures", ret_ty)
            } else {
                None
            };

            clause_spans.push((start_byte, tokens[close_brace].end));
            fn_contracts.push(ExtractedContract {
                item: fn_name.clone(),
                kind,
                binder,
                antt_expr: raw_expr,
                lowered_expr,
            });
            cursor = close_brace + 1;
            continue;
        }

        // 跳过 `where` 约束中的其他 token（含括号）
        match t.kind {
            TokKind::LParen | TokKind::LBracket => {
                cursor = find_matching(tokens, cursor)? + 1;
            }
            _ => cursor += 1,
        }
    }

    let mut edits = Vec::new();
    let mut wrapped_main_u8 = false;

    // 改写 `fn main() -> u8`
    let ret_type_text = ret_type_span
        .and_then(|(s, e)| src.get(s..e))
        .map(str::trim);
    if fn_name == "main"
        && options.wrap_main_u8
        && !has_no_std
        && ret_type_text == Some("u8")
        && params_str.trim().is_empty()
    {
        wrapped_main_u8 = true;
        edits.push(Edit {
            start: tokens[name_idx].start,
            end: tokens[name_idx].end,
            replacement: "__rattle_main".to_owned(),
        });
    }

    // 剥离契约子句并在原位留结构化注释
    for ((start, end), c) in clause_spans.iter().zip(fn_contracts.iter()) {
        let binder_part = c
            .binder
            .as_deref()
            .map(|b| format!(" {b}"))
            .unwrap_or_default();
        let compact = c
            .antt_expr
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let safe_comment = compact.replace("*/", "* /");
        edits.push(Edit {
            start: *start,
            end: *end,
            replacement: format!("/* @rattle({}{}: {}) */", c.kind, binder_part, safe_comment),
        });
    }

    // 若函数有实现体 `{ ... }`，且配置要求保留运行期检查或 Kani 证明义务，注入检查代码
    if cursor < tokens.len()
        && tokens[cursor].kind == TokKind::LBrace
        && options.contracts != ContractMode::Erase
        && !is_const
        && !is_async
    {
        let body_open = cursor;
        if let Some(body_close) = find_matching(tokens, body_open) {
            let requires_checks: Vec<&ExtractedContract> = fn_contracts
                .iter()
                .filter(|c| c.kind == "requires" && c.lowered_expr.is_some())
                .collect();
            let ensures_checks: Vec<&ExtractedContract> = fn_contracts
                .iter()
                .filter(|c| c.kind == "ensures" && c.lowered_expr.is_some())
                .collect();

            if !requires_checks.is_empty() || !ensures_checks.is_empty() {
                let mut pre_code = String::new();
                for req in &requires_checks {
                    if let Some(expr) = &req.lowered_expr {
                        pre_code.push_str(&format_contract_check(
                            options.contracts,
                            true,
                            &fn_name,
                            &req.antt_expr,
                            expr,
                        ));
                    }
                }

                // 若有 `ensures` 且需要 `.old` 快照，在进入主体前捕获旧值
                let mut old_snapshots = String::new();
                let mut captured_old = BTreeSet::new();
                for ens in &ensures_checks {
                    if let Some(expr) = &ens.lowered_expr {
                        for p in &params {
                            let old_ident = format!("__rattle_old_{}", p.name);
                            if expr.contains(&old_ident) && captured_old.insert(p.name.clone()) {
                                if p.is_ref {
                                    old_snapshots.push_str(&format!(
                                        "\n    let {old_ident} = (*{}).clone();",
                                        p.name
                                    ));
                                } else {
                                    old_snapshots.push_str(&format!(
                                        "\n    let {old_ident} = {}.clone();",
                                        p.name
                                    ));
                                }
                            }
                        }
                    }
                }

                if ensures_checks.is_empty() {
                    edits.push(Edit {
                        start: tokens[body_open].end,
                        end: tokens[body_open].end,
                        replacement: pre_code,
                    });
                } else {
                    let body_src = src
                        .get(tokens[body_open].end..tokens[body_close].start)
                        .unwrap_or("");
                    let ret_has_ref_or_impl = ret_type_text
                        .map(|r| r.contains('&') || r.contains("impl ") || r.contains("Self"))
                        .unwrap_or(false);
                    let body_has_return = body_src.contains("return") || body_src.contains('?');

                    let mut post_code = String::new();
                    for ens in &ensures_checks {
                        if let Some(expr) = &ens.lowered_expr {
                            post_code.push_str(&format_contract_check(
                                options.contracts,
                                false,
                                &fn_name,
                                &ens.antt_expr,
                                expr,
                            ));
                        }
                    }

                    if !ret_has_ref_or_impl {
                        let ret_annot = ret_type_text
                            .map(|r| format!(" -> {r}"))
                            .unwrap_or_default();
                        edits.push(Edit {
                            start: tokens[body_open].end,
                            end: tokens[body_open].end,
                            replacement: format!(
                                "{pre_code}{old_snapshots}\n    let __rattle_result = (move ||{ret_annot} {{"
                            ),
                        });
                        // 注意：不能用 `move` 以免抢走后续 `ensures` 需读取的 `&mut self` 或参数！改用普通借用闭包。
                        if let Some(last) = edits.last_mut() {
                            last.replacement = format!(
                                "{pre_code}{old_snapshots}\n    let __rattle_result = (||{ret_annot} {{"
                            );
                        }
                        edits.push(Edit {
                            start: tokens[body_close].start,
                            end: tokens[body_close].start,
                            replacement: format!(
                                "\n    }})();{post_code}\n    __rattle_result\n"
                            ),
                        });
                    } else if !body_has_return {
                        edits.push(Edit {
                            start: tokens[body_open].end,
                            end: tokens[body_open].end,
                            replacement: format!(
                                "{pre_code}{old_snapshots}\n    let __rattle_result = {{"
                            ),
                        });
                        edits.push(Edit {
                            start: tokens[body_close].start,
                            end: tokens[body_close].start,
                            replacement: format!(
                                "\n    }};{post_code}\n    __rattle_result\n"
                            ),
                        });
                    } else {
                        // 含引用返回与提前 return：只保留前置断言并给出告警
                        if !pre_code.is_empty() {
                            edits.push(Edit {
                                start: tokens[body_open].end,
                                end: tokens[body_open].end,
                                replacement: pre_code,
                            });
                        }
                        warnings.push(format!(
                            "函数 `{fn_name}` 含引用返回类型与提前返回，已保留 requires 检查并保留 ensures 注释。"
                        ));
                    }
                }
            }
        }
    }

    contracts_out.extend(fn_contracts);

    // 继续扫描函数体内部（这样函数内的嵌套 fn / ghost / proof / 闭包也能被处理！）
    Some(FnProcessResult {
        edits,
        resume_idx: if cursor < tokens.len() && tokens[cursor].kind == TokKind::LBrace {
            cursor + 1
        } else {
            cursor
        },
        wrapped_main_u8,
    })
}

fn process_closure_contracts(
    tokens: &[Tok],
    src: &str,
    pipe_idx: usize,
    contracts_out: &mut Vec<ExtractedContract>,
    edits: &mut Vec<Edit>,
) -> Option<usize> {
    // 跳过 `|...|` 参数表（单行/简短范围查找）
    let mut scan = pipe_idx + 1;
    let limit = (pipe_idx + 40).min(tokens.len());
    let mut close_pipe = None;
    while scan < limit {
        let t = tokens[scan];
        if t.kind == TokKind::LBrace || t.text(src) == ";" {
            return None;
        }
        if t.kind == TokKind::Punct && t.text(src) == "|" {
            close_pipe = Some(scan);
            break;
        }
        scan += 1;
    }
    let mut cursor = next_sig(tokens, close_pipe? + 1)?;
    let mut found = false;
    while cursor < tokens.len() {
        let t = tokens[cursor];
        if t.kind == TokKind::Ident && is_contract_clause(tokens, src, cursor) {
            let kind = t.text(src).to_owned();
            let after_kw = next_sig(tokens, cursor + 1)?;
            let (binder, brace_idx) = if tokens[after_kw].kind == TokKind::Ident {
                let b_idx = next_sig(tokens, after_kw + 1)?;
                (Some(tokens[after_kw].text(src).to_owned()), b_idx)
            } else {
                (None, after_kw)
            };
            if tokens[brace_idx].kind != TokKind::LBrace {
                break;
            }
            let close_brace = find_matching(tokens, brace_idx)?;
            let raw_expr = src
                .get(tokens[brace_idx].end..tokens[close_brace].start)
                .unwrap_or("")
                .trim()
                .to_owned();
            let compact = raw_expr.split_whitespace().collect::<Vec<_>>().join(" ");
            edits.push(Edit {
                start: t.start,
                end: tokens[close_brace].end,
                replacement: format!("/* @rattle({kind}: {}) */", compact.replace("*/", "* /")),
            });
            contracts_out.push(ExtractedContract {
                item: "<closure>".to_owned(),
                kind,
                binder,
                antt_expr: raw_expr,
                lowered_expr: None,
            });
            found = true;
            cursor = match next_sig(tokens, close_brace + 1) {
                Some(n) => n,
                None => break,
            };
            continue;
        }
        break;
    }
    found.then_some(cursor)
}

fn detect_fn_modifiers(tokens: &[Tok], src: &str, fn_idx: usize) -> (bool, bool) {
    let mut is_const = false;
    let mut is_async = false;
    let mut k = fn_idx;
    let mut steps = 0usize;
    while k > 0 && steps < 6 {
        k -= 1;
        if tokens[k].is_trivia() {
            continue;
        }
        steps += 1;
        match tokens[k].text(src) {
            "const" => is_const = true,
            "async" => is_async = true,
            "unsafe" | "pub" => {}
            _ => break,
        }
    }
    (is_const, is_async)
}

fn skip_angle_generics(tokens: &[Tok], src: &str, open_idx: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open_idx;
    while i < tokens.len() {
        let txt = tokens[i].text(src);
        if txt == "<" {
            depth += 1;
        } else if txt == ">" {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i + 1);
            }
        } else if txt == ">>" {
            depth = depth.saturating_sub(2);
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

fn is_contract_clause(tokens: &[Tok], src: &str, idx: usize) -> bool {
    let kw = tokens[idx].text(src);
    if !CONTRACT_KEYWORDS.contains(&kw) {
        return false;
    }
    let Some(next) = next_sig(tokens, idx + 1) else {
        return false;
    };
    if tokens[next].kind == TokKind::LBrace {
        return true;
    }
    if tokens[next].kind == TokKind::Ident
        && let Some(after) = next_sig(tokens, next + 1)
        && tokens[after].kind == TokKind::LBrace
    {
        return true;
    }
    false
}

fn parse_params(params_str: &str) -> Vec<ParamInfo> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in params_str.char_indices() {
        match ch {
            '(' | '[' | '<' | '{' => depth += 1,
            ')' | ']' | '>' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                if let Some(p) = parse_one_param(&params_str[start..idx]) {
                    out.push(p);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < params_str.len()
        && let Some(p) = parse_one_param(&params_str[start..])
    {
        out.push(p);
    }
    out
}

fn parse_one_param(raw: &str) -> Option<ParamInfo> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "&self" || trimmed == "self" {
        return Some(ParamInfo {
            name: "self".to_owned(),
            is_ref: trimmed.starts_with('&'),
            is_mut_ref: false,
            is_copy_primitive: false,
            is_mut_binding: false,
        });
    }
    if trimmed == "&mut self" || trimmed == "mut self" {
        return Some(ParamInfo {
            name: "self".to_owned(),
            is_ref: trimmed.starts_with('&'),
            is_mut_ref: trimmed.starts_with("&mut"),
            is_copy_primitive: false,
            is_mut_binding: trimmed.starts_with("mut "),
        });
    }
    let (lhs, rhs) = trimmed.split_once(':')?;
    let lhs = lhs.trim();
    let is_mut_binding = lhs.starts_with("mut ");
    let name = lhs.strip_prefix("mut ").unwrap_or(lhs).trim();
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
        || name.is_empty()
    {
        return None;
    }
    let ty = rhs.trim();
    let is_ref = ty.starts_with('&');
    let is_mut_ref = ty.starts_with("&mut ") || ty.contains(" mut ");
    let is_copy_primitive = matches!(
        ty,
        "bool"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "f32"
            | "f64"
            | "char"
    );
    Some(ParamInfo {
        name: name.to_owned(),
        is_ref,
        is_mut_ref,
        is_copy_primitive,
        is_mut_binding,
    })
}

/// 独立的 AnTT 一阶谓词降级测试入口（用于 CLI/MCP/外部工具快速检验表达式能否降级为 Rust 断言）。
pub fn lower_antt_expr(antt: &str, is_ensures: bool) -> Option<String> {
    let ret = is_ensures.then_some("u64");
    lower_antt_predicate(antt, &[], is_ensures, ret)
}

/// 将可判定的 AnTT 一阶算术/逻辑契约降级为合法 Rust 布尔表达式。
/// 对高阶 AnTT 证明项（`specs.`、`elim`、`∀`、`∃`、`λ`、`↦`、`++` 等）或依赖 `impl Model` 隐式转换的
/// 结构体返回比较保守返回 `None`。
fn lower_antt_predicate(
    antt: &str,
    params_hint: &[ParamInfo],
    is_ensures: bool,
    ret_type_hint: Option<&str>,
) -> Option<String> {
    let trimmed = antt.trim();
    if trimmed.is_empty() {
        return None;
    }
    // 排除无法直接作为 Rust 布尔表达式运行的高阶 AnTT 构造
    for forbidden in [
        "specs.", "types.", "elim ", "∀", "∃", "λ", "↦", "++", "ℕ", "Own", "Behind",
        "IsDone", "HasFailed", "Exits", "→",
    ] {
        if trimmed.contains(forbidden) {
            return None;
        }
    }
    if trimmed == "⊤" {
        return Some("true".to_owned());
    }
    if trimmed == "⊥" {
        return Some("false".to_owned());
    }

    // 1. 替换 AnTT 运算符与 `pos N` / 整数操作符（须在检查残留非 ASCII 字符之前执行）
    let mut expr = trimmed.to_owned();
    for (from, to) in [
        ("≡", "=="),
        ("≠", "!="),
        ("≤", "<="),
        ("≥", ">="),
        ("×", "&&"),
        ("⊎", "||"),
        ("¬", "!"),
        ("+ℤ", "+"),
        ("-ℤ", "-"),
        ("*ℤ", "*"),
        ("<ℤ", "<"),
        ("≤ℤ", "<="),
        (">ℤ", ">"),
        ("≥ℤ", ">="),
        ("⊤", "true"),
        ("⊥", "false"),
    ] {
        expr = expr.replace(from, to);
    }
    if expr.contains('ℤ') {
        return None;
    }

    // `length ident` -> `ident.len()`
    expr = rewrite_prefix_length(&expr);
    // `pos 123` -> `123`
    expr = rewrite_prefix_pos(&expr);

    // 2. 扫描 token，替换 `result`、`x.now`、`x.new`、`x.old` 并校验引用安全性
    let toks = tokenize(&expr);
    let mut out = String::with_capacity(expr.len() + 16);
    let mut idx = 0usize;
    let mut has_comparison_or_bool = false;

    while idx < toks.len() {
        let t = toks[idx];
        let txt = t.text(&expr);

        // 禁止残留非 ASCII 符号或赋值
        if !t.is_trivia() && !txt.is_ascii() {
            return None;
        }
        if t.kind == TokKind::Punct
            && matches!(txt, "==" | "!=" | "<=" | ">=" | "<" | ">" | "&&" | "||" | "!")
        {
            has_comparison_or_bool = true;
        }
        if t.kind == TokKind::Ident && matches!(txt, "true" | "false") {
            has_comparison_or_bool = true;
        }
        if t.kind == TokKind::Punct && txt == "=" {
            return None;
        }

        if t.kind == TokKind::Ident && txt == "result" {
            if !is_ensures {
                return None;
            }
            // 若返回类型不是原生标量，且 `result` 未通过 `.field` / `.method()` 访问，
            // 则可能依赖 Rattle 的 `impl Model` 数学模型（例如 `Even` 直接 `result ≡ 0`），保守跳过降级。
            let ret_is_primitive = ret_type_hint.is_some_and(is_primitive_type);
            let next_is_dot = toks
                .get(idx + 1)
                .is_some_and(|nt| nt.text(&expr) == ".");
            if !ret_is_primitive && !next_is_dot {
                return None;
            }
            out.push_str("__rattle_result");
            idx += 1;
            continue;
        }

        // 检查 `ident.now` / `ident.new` / `ident.old`
        if t.kind == TokKind::Ident
            && idx + 2 < toks.len()
            && toks[idx + 1].text(&expr) == "."
            && toks[idx + 2].kind == TokKind::Ident
        {
            let suffix = toks[idx + 2].text(&expr);
            if matches!(suffix, "now" | "new" | "old") {
                let param = params_hint.iter().find(|p| p.name == txt);
                match suffix {
                    "now" | "new" => {
                        if let Some(p) = param
                            && p.is_ref
                        {
                            out.push_str(&format!("(*{txt})"));
                        } else {
                            out.push_str(txt);
                        }
                        idx += 3;
                        continue;
                    }
                    "old" => {
                        if !is_ensures {
                            return None;
                        }
                        if param.is_some() {
                            out.push_str(&format!("__rattle_old_{txt}"));
                            idx += 3;
                            continue;
                        }
                        return None;
                    }
                    _ => {}
                }
            }
        }

        // 在 `ensures` 中直接引用按值传参的非 Copy 参数会导致所有权移动后借用失败；保守跳过
        if is_ensures && t.kind == TokKind::Ident {
            if let Some(p) = params_hint.iter().find(|p| p.name == txt)
                && !p.is_ref
                && !p.is_copy_primitive
            {
                return None;
            }
            if let Some(p) = params_hint.iter().find(|p| p.name == txt)
                && p.is_mut_binding
                && !p.is_ref
            {
                return None;
            }
        }

        // 若引用了 `&mut` / `&` 引用参数且未带 `.len()` 等方法调用，按需解引用检查留给 Rust 自动比较；
        // 但对于 `x < y` 这种引用与值混用情况保持原样（`&T` 比较在两者同为 `&T` 时合法）。
        let _ = params_hint.iter().any(|p| p.is_mut_ref);

        out.push_str(txt);
        idx += 1;
    }

    if !has_comparison_or_bool {
        return None;
    }

    // 校验括号平衡
    let mut paren = 0i32;
    for ch in out.chars() {
        match ch {
            '(' => paren += 1,
            ')' => {
                paren -= 1;
                if paren < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    if paren != 0 {
        return None;
    }

    Some(out.trim().to_owned())
}

fn is_primitive_type(ty: &str) -> bool {
    matches!(
        ty.trim(),
        "bool"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "f32"
            | "f64"
            | "char"
    )
}

fn rewrite_prefix_length(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("length ") {
        let before_ok = pos == 0
            || !rest[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
        if !before_ok {
            out.push_str(&rest[..pos + 7]);
            rest = &rest[pos + 7..];
            continue;
        }
        out.push_str(&rest[..pos]);
        let after = rest[pos + 7..].trim_start();
        let ident_len = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
            .unwrap_or(after.len());
        let ident = &after[..ident_len];
        if ident.is_empty() {
            out.push_str("length ");
            rest = after;
        } else {
            out.push_str(ident);
            out.push_str(".len()");
            rest = &after[ident_len..];
        }
    }
    out.push_str(rest);
    out
}

fn rewrite_prefix_pos(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("pos ") {
        let before_ok = pos == 0
            || !rest[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
        let after = rest[pos + 4..].trim_start();
        let next_is_digit = after.chars().next().is_some_and(|c| c.is_ascii_digit());
        if before_ok && next_is_digit {
            out.push_str(&rest[..pos]);
            rest = after;
        } else {
            out.push_str(&rest[..pos + 4]);
            rest = &rest[pos + 4..];
        }
    }
    out.push_str(rest);
    out
}

fn format_contract_check(
    mode: ContractMode,
    is_requires: bool,
    fn_name: &str,
    raw_antt: &str,
    rust_expr: &str,
) -> String {
    let kind = if is_requires { "requires" } else { "ensures" };
    let escaped_msg = raw_antt
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', " ");
    match mode {
        ContractMode::Erase => String::new(),
        ContractMode::RuntimeChecks => format!(
            "\n    assert!({rust_expr}, \"rattle {kind} contract violated in `{fn_name}`: {escaped_msg}\");"
        ),
        ContractMode::KaniProof => {
            if is_requires {
                format!(
                    "\n    #[cfg(kani)] kani::assume({rust_expr});\n    #[cfg(not(kani))] assert!({rust_expr}, \"rattle requires contract violated in `{fn_name}`: {escaped_msg}\");"
                )
            } else {
                format!(
                    "\n    #[cfg(kani)] kani::assert({rust_expr}, \"rattle ensures contract violated in `{fn_name}`: {escaped_msg}\");\n    #[cfg(not(kani))] assert!({rust_expr}, \"rattle ensures contract violated in `{fn_name}`: {escaped_msg}\");"
                )
            }
        }
    }
}

fn apply_edits(src: &str, edits: &mut [Edit]) -> String {
    edits.sort_by(|a, b| a.start.cmp(&b.start).then(a.end.cmp(&b.end)));
    let mut out = String::with_capacity(src.len() + 256);
    let mut cursor = 0usize;
    for edit in edits.iter() {
        if edit.start < cursor || edit.end > src.len() || edit.start > edit.end {
            continue;
        }
        if let Some(chunk) = src.get(cursor..edit.start) {
            out.push_str(chunk);
        }
        out.push_str(&edit.replacement);
        cursor = edit.end;
    }
    if let Some(tail) = src.get(cursor..) {
        out.push_str(tail);
    }
    out
}

/// 零 `unsafe` 跨平台 Rattle 垫片：让 Rattle 的 `std::io::{Errno, read, write}` 与
/// `std::marker::Model` 在 macOS / Windows / Linux / ARM64 上无缝工作。
const RATTLE_COMPAT_SHIM: &str = r#"

#[allow(dead_code, unused_imports)]
pub(crate) mod __rattle_compat {
    pub mod marker {
        pub trait Model {}
        impl<T: ?Sized> Model for T {}
    }

    pub mod io {
        pub use std::io::*;
        pub type Errno = std::io::Error;

        pub fn read(fd: u32, buf: &mut [u8]) -> std::result::Result<usize, Errno> {
            use std::io::Read as _;
            match fd {
                0 => std::io::stdin().read(buf),
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    format!("rattle_compat::io::read 仅跨平台映射标准输入 fd=0（收到 fd={fd}）"),
                )),
            }
        }

        pub fn write(fd: u32, buf: &[u8]) -> std::result::Result<usize, Errno> {
            use std::io::Write as _;
            match fd {
                1 => std::io::stdout().write(buf),
                2 => std::io::stderr().write(buf),
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    format!("rattle_compat::io::write 仅跨平台映射标准输出/错误 fd=1/2（收到 fd={fd}）"),
                )),
            }
        }
    }
}
"#;
