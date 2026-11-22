//! 交叉链接工具：zig 与 cargo-zigbuild。
//!
//! 只在从非 Windows/Linux 主机生成 Windows、Linux glibc 产物时需要。
//! 两者都安装在 `target/tools/` 下，不改动系统环境；`cargo clean` 会一并删除。
//! zig 安装包按固定版本下载，并校验官方发布的 SHA-256。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use sha2::{Digest, Sha256};

use crate::{cargo, run, workspace_root};

/// 固定的 zig 版本。
pub(crate) const ZIG_VERSION: &str = "0.15.2";
/// 固定的 cargo-zigbuild 版本。
const ZIGBUILD_VERSION: &str = "0.24.1";

struct ZigDist {
    /// `{arch}-{os}`，与 `std::env::consts` 一致。
    host: &'static str,
    file: &'static str,
    sha256: &'static str,
}

/// 来自 https://ziglang.org/download/index.json 的 0.15.2 发布信息。
const ZIG_DISTS: &[ZigDist] = &[
    ZigDist {
        host: "x86_64-macos",
        file: "zig-x86_64-macos-0.15.2.tar.xz",
        sha256: "375b6909fc1495d16fc2c7db9538f707456bfc3373b14ee83fdd3e22b3d43f7f",
    },
    ZigDist {
        host: "aarch64-macos",
        file: "zig-aarch64-macos-0.15.2.tar.xz",
        sha256: "3cc2bab367e185cdfb27501c4b30b1b0653c28d9f73df8dc91488e66ece5fa6b",
    },
    ZigDist {
        host: "x86_64-linux",
        file: "zig-x86_64-linux-0.15.2.tar.xz",
        sha256: "02aa270f183da276e5b5920b1dac44a63f1a49e55050ebde3aecc9eb82f93239",
    },
    ZigDist {
        host: "aarch64-linux",
        file: "zig-aarch64-linux-0.15.2.tar.xz",
        sha256: "958ed7d1e00d0ea76590d27666efbf7a932281b3d7ba0c6b01b0ff26498f667f",
    },
    ZigDist {
        host: "x86_64-windows",
        file: "zig-x86_64-windows-0.15.2.zip",
        sha256: "3a0ed1e8799a2f8ce2a6e6290a9ff22e6906f8227865911fb7ddedc3cc14cb0c",
    },
    ZigDist {
        host: "aarch64-windows",
        file: "zig-aarch64-windows-0.15.2.zip",
        sha256: "b926465f8872bf983422257cd9ec248bb2b270996fbe8d57872cca13b56fc370",
    },
];

fn exe(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

fn tools_dir() -> PathBuf {
    workspace_root().join("target").join("tools")
}

/// zig 所在目录（加入 PATH 供 cargo-zigbuild 使用）。
pub(crate) fn zig_dir() -> PathBuf {
    tools_dir().join(format!("zig-{ZIG_VERSION}"))
}

/// cargo-zigbuild 可执行文件。
pub(crate) fn zigbuild_bin() -> PathBuf {
    tools_dir()
        .join("cargo-zigbuild")
        .join("bin")
        .join(exe("cargo-zigbuild"))
}

/// 确保两个工具都已安装。
pub(crate) fn ensure() -> bool {
    ensure_zig() && ensure_zigbuild()
}

/// `cargo xtask tools`。
pub(crate) fn install() -> ExitCode {
    if ensure() {
        println!("zig {ZIG_VERSION}：{}", zig_dir().display());
        println!(
            "cargo-zigbuild {ZIGBUILD_VERSION}：{}",
            zigbuild_bin().display()
        );
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn sha256_hex(path: &Path) -> Option<String> {
    let data = fs::read(path).ok()?;
    Some(
        Sha256::digest(&data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

/// 计算文件 SHA-256（十六进制）。
pub(crate) fn file_sha256(path: &Path) -> Option<String> {
    sha256_hex(path)
}

fn ensure_zig() -> bool {
    if zig_dir().join(exe("zig")).is_file() {
        return true;
    }
    let host = format!("{}-{}", env::consts::ARCH, env::consts::OS);
    let Some(dist) = ZIG_DISTS.iter().find(|d| d.host == host) else {
        eprintln!("没有适用于主机 {host} 的 zig 安装包");
        return false;
    };
    if let Err(e) = fs::create_dir_all(tools_dir()) {
        eprintln!("无法创建 {}：{e}", tools_dir().display());
        return false;
    }
    let archive = tools_dir().join(dist.file);
    if sha256_hex(&archive).as_deref() != Some(dist.sha256) {
        let url = format!("https://ziglang.org/download/{ZIG_VERSION}/{}", dist.file);
        let mut curl = Command::new("curl");
        curl.args([
            "-fL",
            "--retry",
            "3",
            "--proto",
            "=https",
            "--tlsv1.2",
            "-o",
        ])
        .arg(&archive)
        .arg(&url);
        if !run(&mut curl) {
            return false;
        }
        match sha256_hex(&archive) {
            Some(h) if h == dist.sha256 => {}
            other => {
                eprintln!(
                    "zig 安装包校验失败：期望 {}，实际 {}",
                    dist.sha256,
                    other.unwrap_or_default()
                );
                let _ = fs::remove_file(&archive);
                return false;
            }
        }
    }
    println!("zig 安装包 SHA-256 校验通过");
    let mut tar = Command::new("tar");
    tar.arg("-xf").arg(&archive).arg("-C").arg(tools_dir());
    if !run(&mut tar) {
        return false;
    }
    let extracted = tools_dir().join(
        dist.file
            .trim_end_matches(".tar.xz")
            .trim_end_matches(".zip"),
    );
    if let Err(e) = fs::rename(&extracted, zig_dir()) {
        eprintln!("无法整理 zig 目录：{e}");
        return false;
    }
    let _ = fs::remove_file(&archive);
    zig_dir().join(exe("zig")).is_file()
}

fn ensure_zigbuild() -> bool {
    if zigbuild_bin().is_file() {
        return true;
    }
    let mut cmd = cargo();
    cmd.args([
        "install",
        "cargo-zigbuild",
        "--version",
        ZIGBUILD_VERSION,
        "--locked",
        "--root",
    ])
    .arg(tools_dir().join("cargo-zigbuild"));
    run(&mut cmd)
}
