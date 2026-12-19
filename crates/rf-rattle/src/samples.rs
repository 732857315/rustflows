//! 内置 Rattle `.rt` 强兼容基准样例与自检语料。
//!
//! 覆盖 Anthropic Rattle 文档与仓库中的 5 类核心语法形态：
//! 1. `bank_dialect`: `#![dialect(Rust)]` 标准 Rust 方言；
//! 2. `even_model`: `#[derive(Drop)]` + `ghost` 不变式字段 + `impl Model` + `#[total]` + `ensures`；
//! 3. `cat_io`: `#![never_panics]` + `requires io` / `always io` / `ensures io` + `std::io::{Errno, read, write}` + `fn main() -> u8`；
//! 4. `contracts_arith`: 算术/比较 AnTT 契约（`≡`、`≠`、`≤`、`≥`、`×`）正例与反例触发校验；
//! 5. `bare_cobs_nostd`: `#![no_std]` 无操作系统裸机 COBS 帧编码器（带 `requires`/`ensures`，可直编 Cortex-M / RISC-V / WASM）。

/// 样例 1：Rattle Rust 方言（`#![dialect(Rust)]`）银行转账逻辑。
pub const SAMPLE_BANK_DIALECT: &str = r#"#![dialect(Rust)]

use std::fmt;

#[derive(Debug)]
enum BankError {
    NoSuchAccount(u32),
    InsufficientFunds { needed: u64, available: u64 },
}

impl fmt::Display for BankError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BankError::NoSuchAccount(id) => write!(f, "no account {id}"),
            BankError::InsufficientFunds { needed, available } => {
                write!(f, "needed {needed} had {available}")
            }
        }
    }
}

struct Account {
    id: u32,
    cents: u64,
}

#[derive(Default)]
struct Bank {
    accounts: Vec<Account>,
}

impl Bank {
    fn open(&mut self, cents: u64) -> u32 {
        let id = self.accounts.len() as u32 + 1;
        self.accounts.push(Account { id, cents });
        id
    }

    fn account_mut(&mut self, id: u32) -> Result<&mut Account, BankError> {
        self.accounts
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or(BankError::NoSuchAccount(id))
    }

    fn transfer(&mut self, from: u32, to: u32, cents: u64) -> Result<(), BankError> {
        self.account_mut(to)?;
        let src = self.account_mut(from)?;
        if src.cents < cents {
            return Err(BankError::InsufficientFunds {
                needed: cents,
                available: src.cents,
            });
        }
        src.cents -= cents;
        self.account_mut(to)?.cents += cents;
        Ok(())
    }
}

fn main() {
    let mut bank = Bank::default();
    let a = bank.open(12_050);
    let b = bank.open(3_000);
    assert!(bank.transfer(a, b, 2_525).is_ok());
    let total: u64 = bank.accounts.iter().map(|acc| acc.cents).sum();
    println!("bank_total={total}");
}
"#;

/// 样例 2：纯 Rattle `ghost` 不变式字段 + `impl Model` + `#[derive(Drop)]` + `#[total]` + `ensures`。
pub const SAMPLE_EVEN_MODEL: &str = r#"#![total]

use std::marker::Model;

#[derive(Debug, Drop)]
pub struct Even {
    n: u8,
    ghost even: { n % 2 ≡ 0 },
}

impl Model for Even {
    ghost Value = { ℕ };
    ghost Even = { λ n. n };
}

impl Even {
    #[total]
    pub fn new() -> Even
        ensures { result ≡ 0 }
    {
        Even { n: 0 }
    }

    #[total]
    pub fn add_two(self) -> Even
        requires { self.n ≤ 252 }
        ensures { result.n ≡ self.n + 2 }
    {
        Even { n: self.n + 2 }
    }

    #[total]
    pub fn value(&self) -> u8
        ensures { result % 2 ≡ 0 }
    {
        self.n
    }
}

#[unconfined]
fn main() {
    let e = Even::new().add_two().add_two();
    println!("even={}", e.value());
}
"#;

/// 样例 3：Anthropic Rattle `cat` 风格（`#![never_panics]` + IO 契约 + `std::io::{Errno, read, write}` + `fn main() -> u8`）。
pub const SAMPLE_CAT_IO: &str = r#"#![never_panics]

use std::io::{self, Errno};

const INPUT: u32 = 0;
const OUTPUT: u32 = 1;

fn write_all(mut bytes: &[u8]) -> Result<(), Errno>
    requires io { specs.Behind io.old bytes.now × (length bytes.now ≤ 4096) }
    always io { specs.Own specs.Copying io.log }
    ensures io { elim result [ Ok _ ↦ specs.Behind io.new [] | Err _ ↦ specs.HasFailed io.new ] }
{
    while !bytes.is_empty() {
        let written = io::write(OUTPUT, bytes)?;
        bytes = bytes.split_at(written).1;
    }
    Ok(())
}

fn copy() -> Result<(), Errno>
    requires io { specs.Behind io.old [] }
    always io { specs.Own specs.Copying io.log }
    ensures io { elim result [ Ok _ ↦ specs.IsDone io.new | Err _ ↦ specs.HasFailed io.new ] }
{
    let mut buffer = [0u8; 4096];
    loop {
        let count = io::read(INPUT, &mut buffer)?;
        if count == 0 {
            return Ok(());
        }
        write_all(buffer.split_at(count).0)?;
    }
}

#[never_panics]
fn main() -> u8
    always io { specs.Own specs.Copying io.log }
    ensures io { specs.Exits result (specs.all_calls io.log) }
{
    match copy() {
        Ok(()) => 0,
        Err(_) => 1,
    }
}
"#;

/// 样例 4：可判定 AnTT 算术/比较契约（包含合法调用和可选违约触发参数，用于检验运行期断言防线）。
pub const SAMPLE_CONTRACTS_ARITH: &str = r#"#![dialect(Rust)]

#[total]
fn safe_div(a: u64, b: u64) -> u64
    requires { b ≠ 0 }
    ensures { result * b ≤ a × result ≤ a }
{
    a / b
}

#[total]
fn max_u64(x: u64, y: u64) -> u64
    ensures { result ≥ x × result ≥ y }
{
    if x < y { y } else { x }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--violate") {
        let _ = safe_div(10, 0);
        return;
    }
    let q = safe_div(42, 6);
    let m = max_u64(q, 11);
    println!("div={q},max={m}");
}
"#;

/// 样例 5：无操作系统 `#![no_std]` 裸机 COBS 帧编码器（带 Rattle 契约，可直接交叉编译到 Cortex-M / RISC-V / WASM）。
pub const SAMPLE_BARE_COBS_NOSTD: &str = r#"#![no_std]
#![total]

/// Rattle 契约版 COBS 编码：在无 OS 裸机上零堆分配编码一帧数据。
#[total]
pub fn cobs_encode(input: &[u8], out: &mut [u8]) -> usize
    requires { length out ≥ length input + 2 }
    ensures { result ≥ 1 × result ≤ length out }
{
    let mut code_idx = 0usize;
    let mut write_idx = 1usize;
    let mut code = 1u8;

    let mut i = 0usize;
    while i < input.len() {
        let byte = input[i];
        if byte == 0 {
            out[code_idx] = code;
            code_idx = write_idx;
            write_idx += 1;
            code = 1;
        } else {
            out[write_idx] = byte;
            write_idx += 1;
            code = code.wrapping_add(1);
            if code == 0xFF {
                out[code_idx] = code;
                code_idx = write_idx;
                write_idx += 1;
                code = 1;
            }
        }
        i += 1;
    }
    out[code_idx] = code;
    write_idx
}
"#;
