//! RustFlows 构建工具。
//!
//! 所有平台共用同一个 `rustflows` 程序，平台之间只有编译选项不同：
//! 目标三元组、cargo feature 和产物类型。这些组合统一维护在 [`PLATFORMS`]。
//!
//! ```text
//! cargo xtask matrix                                   列出各平台的编译预设
//! cargo xtask check [平台...] [--all-arch] [--install] 按预设对各平台做编译检查
//! cargo xtask build <平台> [--target <三元组>] [--release]
//! cargo xtask dist [平台...]                           生成各平台的实际产物到 dist/
//! cargo xtask tools                                    安装交叉链接工具（zig、cargo-zigbuild）
//! cargo xtask invariants                               检查架构不变量
//! cargo xtask bench                                    运行无 criterion 的 release 性能基准
//! ```
//!
//! 所有外部命令都以参数数组启动，不经过 shell（README §11.5）。

mod dist;
mod tools;

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Artifact {
    /// 可执行文件。
    Bin,
    /// 动态库，供 Android App 外壳加载。
    Cdylib,
    /// 静态库，供 iOS App 外壳链接。
    Staticlib,
}

impl Artifact {
    fn describe(self) -> &'static str {
        match self {
            Artifact::Bin => "可执行文件 rustflows",
            Artifact::Cdylib => "动态库 librustflows.so",
            Artifact::Staticlib => "静态库 librustflows.a",
        }
    }
}

#[derive(Debug)]
struct Platform {
    name: &'static str,
    title: &'static str,
    /// 第一个是默认检查目标。
    targets: &'static [&'static str],
    features: &'static [&'static str],
    artifact: Artifact,
}

const DESKTOP: &[&str] = &[
    "controller",
    "agent",
    "server",
    "cli",
    "plugin-diagnostics",
    "plugin-desktop",
    "plugin-kvm",
    "plugin-rattle",
    "plugin-terminal",
    "plugin-transfer",
];

/// 各平台的编译预设。
const PLATFORMS: &[Platform] = &[
    Platform {
        name: "macos",
        title: "macOS",
        targets: &["aarch64-apple-darwin", "x86_64-apple-darwin"],
        features: DESKTOP,
        artifact: Artifact::Bin,
    },
    Platform {
        name: "windows",
        title: "Windows",
        // msvc 用于 Windows 主机；windows-gnu 用于从其他主机交叉构建（zig 链接）。
        targets: &[
            "x86_64-pc-windows-msvc",
            "aarch64-pc-windows-msvc",
            "x86_64-pc-windows-gnu",
        ],
        features: DESKTOP,
        artifact: Artifact::Bin,
    },
    Platform {
        name: "linux",
        title: "Linux 桌面",
        targets: &["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"],
        features: &[
            "controller",
            "agent",
            "server",
            "cli",
            "plugin-diagnostics",
            "plugin-desktop",
            "plugin-kvm",
            "plugin-rattle",
            "plugin-terminal",
            "plugin-transfer",
        ],
        artifact: Artifact::Bin,
    },
    Platform {
        name: "linux-headless",
        title: "Linux 无图形（被控端 + 服务器）",
        // musl 静态链接，可在任意发行版和容器中运行。
        targets: &[
            "x86_64-unknown-linux-musl",
            "aarch64-unknown-linux-musl",
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
        ],
        features: &[
            "agent",
            "server",
            "cli",
            "plugin-diagnostics",
            "plugin-desktop",
            "plugin-kvm",
            "plugin-rattle",
            "plugin-terminal",
            "plugin-transfer",
        ],
        artifact: Artifact::Bin,
    },
    Platform {
        name: "android",
        title: "Android",
        targets: &[
            "aarch64-linux-android",
            "x86_64-linux-android",
            "armv7-linux-androideabi",
        ],
        features: &[
            "controller",
            "agent",
            "plugin-diagnostics",
            "plugin-desktop",
            "plugin-kvm",
            "plugin-rattle",
            "plugin-terminal",
            "plugin-transfer",
        ],
        artifact: Artifact::Cdylib,
    },
    Platform {
        name: "quest",
        title: "Meta Quest（Horizon OS）",
        targets: &["aarch64-linux-android"],
        features: &[
            "controller",
            "agent",
            "plugin-diagnostics",
            "plugin-desktop",
            "plugin-kvm",
            "plugin-rattle",
            "plugin-terminal",
            "plugin-transfer",
        ],
        artifact: Artifact::Cdylib,
    },
    Platform {
        name: "ios",
        title: "iOS / iPadOS",
        targets: &[
            "aarch64-apple-ios",
            "aarch64-apple-ios-sim",
            "x86_64-apple-ios",
        ],
        features: &[
            "controller",
            "agent",
            "plugin-diagnostics",
            "plugin-desktop",
            "plugin-kvm",
            "plugin-rattle",
            "plugin-terminal",
            "plugin-transfer",
        ],
        artifact: Artifact::Staticlib,
    },
];

const USAGE: &str = "\
用法：
  cargo xtask matrix
  cargo xtask plugin-matrix
  cargo xtask check [平台...] [--all-arch] [--install]
  cargo xtask build <平台> [--target <三元组>] [--release]
  cargo xtask dist [平台...]
  cargo xtask tools
  cargo xtask invariants
  cargo xtask bench

平台：macos windows linux linux-headless android quest ios（check 不指定时检查全部）
  --all-arch   检查该平台的全部架构，默认只检查第一个
  --install    自动用 rustup 安装缺少的编译目标";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("matrix") => matrix(),
        Some("plugin-matrix") => plugin_matrix(),
        Some("check") => check(rest),
        Some("build") => build(rest),
        Some("dist") => dist::dist(rest),
        Some("tools") => tools::install(),
        Some("invariants") => invariants(),
        Some("bench") => bench(),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn find_platform(name: &str) -> Option<&'static Platform> {
    PLATFORMS.iter().find(|p| p.name == name)
}

fn workspace_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().map(PathBuf::from).unwrap_or(manifest)
}

fn cargo() -> Command {
    let program = env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let mut cmd = Command::new(program);
    cmd.current_dir(workspace_root());
    cmd
}

fn feature_args(p: &Platform) -> [String; 3] {
    [
        "--no-default-features".to_owned(),
        "--features".to_owned(),
        p.features.join(","),
    ]
}

/// 打印并执行命令，返回是否成功。
fn run(cmd: &mut Command) -> bool {
    let shown: Vec<String> = std::iter::once(cmd.get_program())
        .chain(cmd.get_args())
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    eprintln!("$ {}", shown.join(" "));
    match cmd.status() {
        Ok(status) => status.success(),
        Err(e) => {
            eprintln!("无法启动命令：{e}");
            false
        }
    }
}

/// 执行命令并取得标准输出；失败时返回 None。
fn output(cmd: &mut Command) -> Option<String> {
    let out = cmd.output().ok()?;
    if !out.status.success() {
        eprintln!("{}", String::from_utf8_lossy(&out.stderr));
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn installed_targets() -> Option<Vec<String>> {
    let mut cmd = Command::new("rustup");
    cmd.current_dir(workspace_root())
        .args(["target", "list", "--installed"]);
    output(&mut cmd).map(|s| s.lines().map(|l| l.trim().to_owned()).collect())
}

fn host_triple() -> Option<String> {
    let mut cmd = Command::new("rustc");
    cmd.current_dir(workspace_root()).arg("-vV");
    output(&mut cmd)?
        .lines()
        .find_map(|l| l.strip_prefix("host: ").map(str::to_owned))
}

/// 按终端显示宽度补齐（中日韩字符和全角符号按 2 列计）。
fn pad(s: &str, width: usize) -> String {
    let shown: usize = s
        .chars()
        .map(|c| if (c as u32) >= 0x1100 { 2 } else { 1 })
        .sum();
    format!("{s}{}", " ".repeat(width.saturating_sub(shown)))
}

fn matrix() -> ExitCode {
    for p in PLATFORMS {
        println!("{} ({})", p.title, p.name);
        println!("  目标      {}", p.targets.join(", "));
        println!("  feature   {}", p.features.join(", "));
        println!("  产物      {}", p.artifact.describe());
    }
    ExitCode::SUCCESS
}

/// 静态插件独立裁剪组合验证矩阵（验证各插件无隐式耦合，尤其是无桌面插件时 KVM 独立可用）。
const PLUGIN_MATRIX: &[(&str, &str)] = &[
    ("无功能插件底座（controller+agent）", "controller,agent"),
    ("纯 KVM 控制端（无 agent/无 desktop）", "controller,plugin-kvm"),
    ("纯终端控制端（无 agent/无 desktop）", "controller,plugin-terminal"),
    ("KVM 独立裁剪（无 desktop）", "controller,agent,plugin-kvm"),
    ("远程桌面独立裁剪（无 kvm）", "controller,agent,plugin-desktop"),
    ("终端独立裁剪", "controller,agent,plugin-terminal"),
    ("传输独立裁剪", "controller,agent,plugin-transfer"),
    ("诊断独立裁剪", "controller,agent,plugin-diagnostics"),
    ("Rattle 独立裁剪", "controller,agent,plugin-rattle"),
    ("KVM + 终端组合（无 desktop）", "controller,agent,plugin-kvm,plugin-terminal"),
    ("无图形极简服务端（agent+server+cli）", "agent,server,cli"),
    ("无图形 KVM+诊断服务端", "agent,server,cli,plugin-kvm,plugin-diagnostics"),
];

fn plugin_matrix() -> ExitCode {
    let mut failed = Vec::new();
    for (label, features) in PLUGIN_MATRIX {
        println!("\n=== [plugin-matrix] {label}: {features} ===");
        let mut check_cmd = cargo();
        check_cmd.args([
            "check",
            "-p",
            "rustflows",
            "--no-default-features",
            "--features",
            features,
        ]);
        if !run(&mut check_cmd) {
            failed.push((*label, *features, "check"));
            continue;
        }
        let mut test_cmd = cargo();
        test_cmd.args([
            "test",
            "-p",
            "rustflows",
            "--lib",
            "--no-default-features",
            "--features",
            features,
            "host_",
        ]);
        if !run(&mut test_cmd) {
            failed.push((*label, *features, "test"));
        }
    }
    println!("\n=== plugin-matrix 汇总 ({} 组) ===", PLUGIN_MATRIX.len());
    if failed.is_empty() {
        println!("全部 {} 组插件裁剪组合编译与宿主生命周期回归通过。", PLUGIN_MATRIX.len());
        ExitCode::SUCCESS
    } else {
        for (label, features, stage) in &failed {
            eprintln!("失败 [{stage}] {label} ({features})");
        }
        ExitCode::FAILURE
    }
}

enum Outcome {
    Ok,
    Failed,
    Skipped(&'static str),
}

/// 检查某个目标的命令。依赖中有 C 代码（ring），交叉检查需要该目标的 C 编译器：
/// - Linux 与（非 Windows 主机上的）Windows 用 zig（cargo-zigbuild），Windows 改查 windows-gnu，
///   与 `dist` 一致；
/// - Android 用 NDK 的 clang 与 llvm-ar。
fn check_command(target: &'static str) -> (Command, &'static str) {
    let native = target.contains(env::consts::OS)
        || (env::consts::OS == "macos" && target.contains("apple"))
        || (env::consts::OS == "linux"
            && target.contains("linux-gnu")
            && target.starts_with(env::consts::ARCH));
    if target.contains("android") {
        let mut cmd = cargo();
        android_c_toolchain(&mut cmd, target);
        return (cmd, target);
    }
    if target.contains("apple-ios") && !ios_sdk_available() {
        // 依赖中的 C 代码（ring）需要 iOS SDK 的头文件。没有安装 Xcode 时借用 macOS SDK 的
        // C 头文件做编译检查（只检查，不用于发布：`dist ios` 仍需要 Xcode）。
        let mut cmd = cargo();
        if let Some(sdk) = command_output("xcrun", &["--show-sdk-path"]) {
            eprintln!("提示：没有找到 iOS SDK，借用 macOS SDK 的头文件做 iOS 编译检查");
            cmd.env("SDKROOT", sdk);
        }
        return (cmd, target);
    }
    let zig_target = if target == "x86_64-pc-windows-msvc" && env::consts::OS != "windows" {
        "x86_64-pc-windows-gnu"
    } else {
        target
    };
    if (target.contains("linux") || target.contains("windows")) && !native && tools::ensure() {
        let mut paths = vec![tools::zig_dir()];
        paths.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
        let mut cmd = Command::new(tools::zigbuild_bin());
        cmd.current_dir(workspace_root());
        if let Ok(path) = env::join_paths(paths) {
            cmd.env("PATH", path);
        }
        // cargo-zigbuild 的 check 子命令与 cargo check 参数相同。
        return (cmd, zig_target);
    }
    (cargo(), target)
}

fn check(args: &[String]) -> ExitCode {
    let mut install = false;
    let mut all_arch = false;
    let mut selected = Vec::new();
    for a in args {
        match a.as_str() {
            "--install" => install = true,
            "--all-arch" => all_arch = true,
            name => match find_platform(name) {
                Some(p) => selected.push(p),
                None => {
                    eprintln!("未知平台：{name}\n\n{USAGE}");
                    return ExitCode::from(2);
                }
            },
        }
    }
    if selected.is_empty() {
        selected = PLATFORMS.iter().collect();
    }

    let mut installed = installed_targets().unwrap_or_default();
    let mut results: Vec<(&Platform, &str, Outcome)> = Vec::new();
    for p in selected {
        let targets = if all_arch { p.targets } else { &p.targets[..1] };
        for &target in targets {
            if !installed.iter().any(|t| t == target) {
                if !install {
                    results.push((
                        p,
                        target,
                        Outcome::Skipped("未安装编译目标，加 --install 自动安装"),
                    ));
                    continue;
                }
                let mut add = Command::new("rustup");
                add.current_dir(workspace_root())
                    .args(["target", "add", target]);
                if !run(&mut add) {
                    results.push((p, target, Outcome::Failed));
                    continue;
                }
                installed.push(target.to_owned());
            }
            let (mut cmd, target) = check_command(target);
            cmd.args(["check", "-p", "rustflows", "--target", target])
                .args(feature_args(p));
            match p.artifact {
                Artifact::Bin => cmd.args(["--lib", "--bins"]),
                Artifact::Cdylib | Artifact::Staticlib => cmd.arg("--lib"),
            };
            let outcome = if run(&mut cmd) {
                Outcome::Ok
            } else {
                Outcome::Failed
            };
            results.push((p, target, outcome));
        }
    }

    println!("\n{}  {}  结果", pad("平台", 34), pad("目标", 28));
    let mut not_ok = 0;
    for (p, target, outcome) in &results {
        let text = match outcome {
            Outcome::Ok => "通过".to_owned(),
            Outcome::Failed => {
                not_ok += 1;
                "失败".to_owned()
            }
            Outcome::Skipped(why) => {
                not_ok += 1;
                format!("跳过：{why}")
            }
        };
        println!("{}  {}  {text}", pad(p.title, 34), pad(target, 28));
    }
    if not_ok == 0 {
        ExitCode::SUCCESS
    } else {
        eprintln!("\n{not_ok} 个目标未通过检查");
        ExitCode::FAILURE
    }
}

fn build(args: &[String]) -> ExitCode {
    let mut platform = None;
    let mut target: Option<String> = None;
    let mut release = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--release" => release = true,
            "--target" => match it.next() {
                Some(t) => target = Some(t.clone()),
                None => {
                    eprintln!("--target 需要一个三元组");
                    return ExitCode::from(2);
                }
            },
            name => match find_platform(name) {
                Some(p) if platform.is_none() => platform = Some(p),
                _ => {
                    eprintln!("无法识别的参数：{name}\n\n{USAGE}");
                    return ExitCode::from(2);
                }
            },
        }
    }
    let Some(p) = platform else {
        eprintln!("需要指定平台\n\n{USAGE}");
        return ExitCode::from(2);
    };
    let target = match target {
        Some(t) if p.targets.contains(&t.as_str()) => t,
        Some(t) => {
            eprintln!("{t} 不属于平台 {}，可选：{}", p.name, p.targets.join(", "));
            return ExitCode::from(2);
        }
        // 默认优先用本机三元组（如果它属于该平台）。
        None => host_triple()
            .filter(|h| p.targets.contains(&h.as_str()))
            .unwrap_or_else(|| p.targets[0].to_owned()),
    };

    let mut cmd = cargo();
    match p.artifact {
        Artifact::Bin => cmd.args(["build", "-p", "rustflows"]),
        Artifact::Cdylib => cmd.args([
            "rustc",
            "-p",
            "rustflows",
            "--lib",
            "--crate-type",
            "cdylib",
        ]),
        Artifact::Staticlib => cmd.args([
            "rustc",
            "-p",
            "rustflows",
            "--lib",
            "--crate-type",
            "staticlib",
        ]),
    };
    cmd.args(["--target", &target]).args(feature_args(p));
    if release {
        cmd.arg("--release");
    }
    let linker_var = format!(
        "CARGO_TARGET_{}_LINKER",
        target.to_uppercase().replace('-', "_")
    );
    if target.contains("android") {
        android_c_toolchain(&mut cmd, &target);
    }
    if p.artifact == Artifact::Cdylib && env::var_os(&linker_var).is_none() {
        match android_linker(&target) {
            Some(linker) => {
                eprintln!("使用 NDK 链接器：{}", linker.display());
                cmd.env(&linker_var, linker);
            }
            None => eprintln!(
                "未找到 Android NDK（ANDROID_NDK_HOME 或 ANDROID_HOME/ndk/），将使用默认链接器"
            ),
        }
    }
    if !run(&mut cmd) {
        if p.artifact == Artifact::Cdylib {
            eprintln!(
                "提示：Android 动态库需要 NDK 链接器，可设置 {linker_var} 或 ANDROID_NDK_HOME"
            );
        }
        return ExitCode::FAILURE;
    }
    let profile = if release { "release" } else { "debug" };
    println!(
        "{}：target/{target}/{profile}/ 下的{}",
        p.title,
        p.artifact.describe()
    );
    ExitCode::SUCCESS
}

/// 默认最低 Android API 级别（Android 8.0），可用 `RUSTFLOWS_ANDROID_API` 覆盖。
const DEFAULT_ANDROID_API: &str = "26";

/// 在 NDK 中查找目标对应的 clang 链接器。
/// 是否安装了 iOS SDK（Xcode）。
fn ios_sdk_available() -> bool {
    command_output("xcrun", &["--sdk", "iphoneos", "--show-sdk-path"]).is_some()
}

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !text.is_empty()).then_some(text)
}

/// 依赖中的 C 代码（ring）用 NDK 的 clang 与 llvm-ar 编译。
pub(crate) fn android_c_toolchain(cmd: &mut Command, target: &str) {
    let Some(clang) = android_linker(target) else {
        return;
    };
    let key = target.replace('-', "_");
    if let Some(dir) = clang.parent() {
        let ar = if cfg!(windows) {
            "llvm-ar.exe"
        } else {
            "llvm-ar"
        };
        cmd.env(format!("AR_{key}"), dir.join(ar));
    }
    cmd.env(format!("CC_{key}"), clang);
}

fn android_linker(target: &str) -> Option<PathBuf> {
    let ndk = [
        "ANDROID_NDK_HOME",
        "ANDROID_NDK_LATEST_HOME",
        "ANDROID_NDK_ROOT",
    ]
    .into_iter()
    .filter_map(env::var_os)
    .filter(|v| !v.is_empty())
    .map(PathBuf::from)
    .find(|p| p.is_dir())
    .or_else(|| {
        let sdk = env::var_os("ANDROID_HOME")
            .filter(|v| !v.is_empty())
            .or_else(|| env::var_os("ANDROID_SDK_ROOT").filter(|v| !v.is_empty()))?;
        newest_ndk(&PathBuf::from(sdk).join("ndk"))
    })?;
    let host = match env::consts::OS {
        "macos" => "darwin-x86_64",
        "linux" => "linux-x86_64",
        "windows" => "windows-x86_64",
        _ => return None,
    };
    let api = env::var("RUSTFLOWS_ANDROID_API").unwrap_or_else(|_| DEFAULT_ANDROID_API.to_owned());
    // armv7 目标的 clang 前缀与 Rust 三元组不同。
    let prefix = match target {
        "armv7-linux-androideabi" => "armv7a-linux-androideabi",
        other => other,
    };
    let suffix = if env::consts::OS == "windows" {
        ".cmd"
    } else {
        ""
    };
    let linker = ndk
        .join("toolchains/llvm/prebuilt")
        .join(host)
        .join("bin")
        .join(format!("{prefix}{api}-clang{suffix}"));
    linker.is_file().then_some(linker)
}

/// `ndk/` 下版本号最大的子目录。
fn newest_ndk(dir: &PathBuf) -> Option<PathBuf> {
    let version = |name: &str| -> Option<Vec<u64>> {
        name.split('.').map(|part| part.parse().ok()).collect()
    };
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            Some((version(&name)?, e.path()))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, path)| path)
}

/// 依赖树中出现的 crate 名（去重前）。
fn tree_crates(args: &[&str]) -> Option<Vec<String>> {
    let mut cmd = cargo();
    cmd.arg("tree")
        .args(args)
        .args(["-e", "normal", "--prefix", "none", "--target", "all"]);
    let out = output(&mut cmd)?;
    Some(
        out.lines()
            .filter_map(|l| l.split_whitespace().next())
            .map(str::to_owned)
            .collect(),
    )
}

fn forbid(label: &str, args: &[&str], forbidden: &[&str]) -> bool {
    let Some(crates) = tree_crates(args) else {
        eprintln!("[失败] {label}：无法获取依赖树");
        return false;
    };
    let mut hits: Vec<&String> = crates
        .iter()
        .filter(|c| {
            forbidden
                .iter()
                .any(|f| c.as_str() == *f || (f.ends_with('-') && c.starts_with(f)))
        })
        .collect();
    hits.sort();
    hits.dedup();
    if hits.is_empty() {
        println!("[通过] {label}");
        true
    } else {
        let names: Vec<&str> = hits.iter().map(|s| s.as_str()).collect();
        eprintln!("[失败] {label}：出现了 {}", names.join(", "));
        false
    }
}

fn bench() -> ExitCode {
    let mut cmd = cargo();
    cmd.args([
        "test",
        "--release",
        "-p",
        "rf-codec",
        "-p",
        "rf-link",
        "--test",
        "bench",
        "--",
        "--ignored",
        "--nocapture",
    ]);
    if run(&mut cmd) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn invariants() -> ExitCode {
    let mut ok = true;

    // 不变量 3：协议核心 sans-IO，不依赖 Tokio、QUIC、UI 或平台层。
    let io_and_ui = [
        "tokio",
        "quinn",
        "async-std",
        "rf-ui",
        "winit",
        "wgpu",
        "rf-link",
        "rf-platform",
        "rf-sys-",
    ];
    for core in [
        "rf-bare",
        "rf-proto",
        "rf-input",
        "rf-core",
        "rf-platform-api",
        "rf-kvm",
        "rf-codec",
        "rf-terminal",
        "rf-ssh",
        "rf-transfer",
        "rf-route",
        "rf-account",
        "rf-crypto-policy",
        "rf-git-control",
    ] {
        ok &= forbid(
            &format!("{core} 不依赖 IO 运行时、UI 和平台层"),
            &["-p", core],
            &io_and_ui,
        );
    }

    ok &= forbid(
        "rf-fabric 不依赖 UI 与 Tokio",
        &["-p", "rf-fabric"],
        &["rf-ui", "winit", "wgpu", "glyphon", "tokio", "async-std"],
    );

    ok &= forbid(
        "rf-rattle 不依赖 UI、平台层与 Tokio",
        &["-p", "rf-rattle"],
        &["rf-ui", "winit", "wgpu", "glyphon", "tokio", "async-std", "rf-platform", "rf-sys-"],
    );

    ok &= forbid("rf-terminal 不反向依赖 rf-ssh", &["-p", "rf-terminal"], &["rf-ssh"]);

    // 不变量 2：不含控制端的编译配置不链接任何 UI。
    for p in PLATFORMS
        .iter()
        .filter(|p| !p.features.contains(&"controller"))
    {
        let features = p.features.join(",");
        ok &= forbid(
            &format!("{} 预设不链接 UI", p.name),
            &[
                "-p",
                "rustflows",
                "--no-default-features",
                "--features",
                &features,
            ],
            &["rf-ui", "winit", "wgpu", "glyphon"],
        );
    }

    // 移动平台预设不得包含操作系统不允许的角色（编译期也会报错，这里提前发现）。
    for p in PLATFORMS.iter().filter(|p| p.artifact != Artifact::Bin) {
        let bad: Vec<&str> = p
            .features
            .iter()
            .copied()
            .filter(|f| matches!(*f, "server" | "cli"))
            .collect();
        if bad.is_empty() {
            println!("[通过] {} 预设不含 server / cli", p.name);
        } else {
            eprintln!("[失败] {} 预设包含 {}", p.name, bad.join(", "));
            ok = false;
        }
    }

    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_include_intended_plugins() {
        for platform in PLATFORMS {
            for feature in [
                "plugin-diagnostics",
                "plugin-desktop",
                "plugin-kvm",
                "plugin-rattle",
                "plugin-terminal",
                "plugin-transfer",
            ] {
                assert!(
                    platform.features.contains(&feature),
                    "{} lacks {feature}",
                    platform.name
                );
            }
        }
    }

    #[test]
    fn mobile_presets_exclude_desktop_only_roles() {
        for platform in PLATFORMS.iter().filter(|p| p.artifact != Artifact::Bin) {
            assert!(!platform.features.contains(&"server"));
            assert!(!platform.features.contains(&"cli"));
        }
    }

    #[test]
    fn feature_arguments_disable_defaults() {
        let platform = PLATFORMS.first().unwrap();
        let args = feature_args(platform);
        assert_eq!(args[0], "--no-default-features");
        assert!(args[2].contains("plugin-diagnostics"));
    }
}
