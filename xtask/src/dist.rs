//! `cargo xtask dist [平台...]`：生成各平台的实际产物到 `dist/`。
//!
//! | 平台 | 产物 | 链接方式 |
//! |---|---|---|
//! | macOS | 通用二进制（arm64 + x86_64） | 系统链接器 + lipo |
//! | Windows | x86_64 可执行文件 | Windows 主机用 MSVC；其他主机用 zig 链接 windows-gnu |
//! | Linux 桌面 | x86_64 可执行文件（glibc ≥ 2.28） | Linux x86_64 主机用系统链接器；其他主机用 zig |
//! | Linux 无图形 | x86_64 静态可执行文件（musl） | Rust 自带的 rust-lld |
//! | Android | APK（arm64-v8a、x86_64），NativeActivity 直接运行统一 UI | NDK clang；aapt2 + zipalign + apksigner |
//! | iOS | XCFramework（真机 arm64、模拟器 arm64 + x86_64）与 App 外壳（main.m + XcodeGen 工程） | 静态库 + lipo |

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use crate::{
    DEFAULT_ANDROID_API, PLATFORMS, Platform, android_linker, cargo, feature_args, find_platform,
    installed_targets, output, run, tools, workspace_root,
};

type Res<T> = Result<T, String>;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const ANDROID_TARGET_SDK: &str = "35";
const ANDROID_ABIS: &[(&str, &str)] = &[
    ("aarch64-linux-android", "arm64-v8a"),
    ("x86_64-linux-android", "x86_64"),
];
/// Meta Quest 系列都是 arm64。
const QUEST_ABIS: &[(&str, &str)] = &[("aarch64-linux-android", "arm64-v8a")];
/// Linux 桌面产物要求的最低 glibc 版本。
const LINUX_GLIBC: &str = "2.28";

const MODULEMAP: &str = "module RustFlowsCore {\n    header \"rustflows.h\"\n    export *\n}\n";

const XCFRAMEWORK_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>AvailableLibraries</key>
	<array>
		<dict>
			<key>HeadersPath</key>
			<string>Headers</string>
			<key>LibraryIdentifier</key>
			<string>ios-arm64</string>
			<key>LibraryPath</key>
			<string>librustflows.a</string>
			<key>SupportedArchitectures</key>
			<array>
				<string>arm64</string>
			</array>
			<key>SupportedPlatform</key>
			<string>ios</string>
		</dict>
		<dict>
			<key>HeadersPath</key>
			<string>Headers</string>
			<key>LibraryIdentifier</key>
			<string>ios-arm64_x86_64-simulator</string>
			<key>LibraryPath</key>
			<string>librustflows.a</string>
			<key>SupportedArchitectures</key>
			<array>
				<string>arm64</string>
				<string>x86_64</string>
			</array>
			<key>SupportedPlatform</key>
			<string>ios</string>
			<key>SupportedPlatformVariant</key>
			<string>simulator</string>
		</dict>
	</array>
	<key>CFBundlePackageType</key>
	<string>XFWK</string>
	<key>XCFrameworkFormatVersion</key>
	<string>1.0</string>
</dict>
</plist>
"#;

fn exec(cmd: &mut Command) -> Res<()> {
    if run(cmd) {
        Ok(())
    } else {
        Err("命令执行失败，见上方输出".to_owned())
    }
}

fn io<T>(what: &str, r: std::io::Result<T>) -> Res<T> {
    r.map_err(|e| format!("{what}：{e}"))
}

fn dist_dir() -> PathBuf {
    workspace_root().join("dist")
}

fn work_dir(name: &str) -> PathBuf {
    workspace_root().join("target").join("dist-work").join(name)
}

fn fresh_dir(p: &Path) -> Res<()> {
    if p.exists() {
        io(&format!("删除 {}", p.display()), fs::remove_dir_all(p))?;
    }
    io(&format!("创建 {}", p.display()), fs::create_dir_all(p))
}

fn copy(from: &Path, to: &Path) -> Res<()> {
    if let Some(parent) = to.parent() {
        io(
            &format!("创建 {}", parent.display()),
            fs::create_dir_all(parent),
        )?;
    }
    io(&format!("复制 {}", from.display()), fs::copy(from, to)).map(|_| ())
}

fn copy_dir_all(from: &Path, to: &Path) -> Res<()> {
    io(&format!("创建 {}", to.display()), fs::create_dir_all(to))?;
    for entry in io(&format!("读取 {}", from.display()), fs::read_dir(from))? {
        let entry = io("遍历目录项", entry)?;
        let src = entry.path();
        let dst = to.join(entry.file_name());
        if src.is_dir() {
            copy_dir_all(&src, &dst)?;
        } else {
            copy(&src, &dst)?;
        }
    }
    Ok(())
}

fn write(path: &Path, content: &str) -> Res<()> {
    if let Some(parent) = path.parent() {
        io(
            &format!("创建 {}", parent.display()),
            fs::create_dir_all(parent),
        )?;
    }
    io(
        &format!("写入 {}", path.display()),
        fs::write(path, content),
    )
}

/// 目标目录：`x86_64-unknown-linux-gnu.2.28` 这类带 glibc 版本的写法输出到不带版本的目录。
fn release_dir(target: &str) -> PathBuf {
    let triple = target.split('.').next().unwrap_or(target);
    workspace_root().join("target").join(triple).join("release")
}

fn ensure_target(target: &str) -> Res<()> {
    let triple = target.split('.').next().unwrap_or(target);
    if installed_targets()
        .unwrap_or_default()
        .iter()
        .any(|t| t == triple)
    {
        return Ok(());
    }
    // 网络偶发中断时重试。
    for _ in 0..3 {
        let mut add = Command::new("rustup");
        add.current_dir(workspace_root())
            .args(["target", "add", triple]);
        if run(&mut add) {
            return Ok(());
        }
    }
    Err(format!("无法安装编译目标 {triple}"))
}

fn cargo_release_bin(p: &Platform, target: &str) -> Command {
    let mut cmd = cargo();
    cmd.args(["build", "--release", "-p", "rustflows", "--target", target])
        .args(feature_args(p));
    cmd
}

fn cargo_release_lib(p: &Platform, target: &str, crate_type: &str) -> Command {
    let mut cmd = cargo();
    cmd.args([
        "rustc",
        "--release",
        "-p",
        "rustflows",
        "--lib",
        "--crate-type",
        crate_type,
        "--target",
        target,
    ])
    .args(feature_args(p));
    cmd
}

fn zigbuild(p: &Platform, target: &str) -> Res<()> {
    if !tools::ensure() {
        return Err("无法安装 zig / cargo-zigbuild".to_owned());
    }
    let mut paths = vec![tools::zig_dir()];
    paths.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
    let path = env::join_paths(paths).map_err(|e| e.to_string())?;
    let mut cmd = Command::new(tools::zigbuild_bin());
    cmd.current_dir(workspace_root())
        .args([
            "zigbuild",
            "--release",
            "-p",
            "rustflows",
            "--target",
            target,
        ])
        .args(feature_args(p))
        .env("PATH", path);
    exec(&mut cmd)
}

/// `cargo xtask dist`。
pub(crate) fn dist(args: &[String]) -> ExitCode {
    let mut selected = Vec::new();
    for a in args {
        match find_platform(a) {
            Some(p) => selected.push(p),
            None => {
                eprintln!("未知平台：{a}");
                return ExitCode::from(2);
            }
        }
    }
    if selected.is_empty() {
        selected = PLATFORMS.iter().collect();
    }
    if let Err(e) = fs::create_dir_all(dist_dir()) {
        eprintln!("无法创建 dist/：{e}");
        return ExitCode::FAILURE;
    }

    let mut produced = Vec::new();
    let mut failures = Vec::new();
    for p in selected {
        eprintln!("\n=== {} ===", p.title);
        let result = match p.name {
            "macos" => dist_macos(p),
            "windows" => dist_windows(p),
            "linux" => dist_linux(p),
            "linux-headless" => dist_linux_headless(p),
            "android" => dist_apk(p, ANDROID_ABIS, "android"),
            "quest" => dist_apk(p, QUEST_ABIS, "quest"),
            "ios" => dist_ios(p),
            other => Err(format!("没有 {other} 的打包规则")),
        };
        match result {
            Ok(mut files) => produced.append(&mut files),
            Err(e) => failures.push((p.title, e)),
        }
    }
    if let Err(e) = write_checksums() {
        failures.push(("SHA256SUMS", e));
    }

    println!("\n产物（{}）：", dist_dir().display());
    for f in &produced {
        let size = fs::metadata(f).map(|m| m.len()).unwrap_or(0);
        let mut file = Command::new("file");
        file.arg("-b").arg(f);
        let kind = output(&mut file).unwrap_or_default();
        let rel = f.strip_prefix(dist_dir()).unwrap_or(f);
        println!(
            "  {:<52} {:>8.1} KiB  {}",
            rel.display(),
            size as f64 / 1024.0,
            kind.lines().next().unwrap_or_default().trim()
        );
    }
    for (title, e) in &failures {
        eprintln!("[失败] {title}：{e}");
    }
    if failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn host_is(os: &str) -> bool {
    env::consts::OS == os
}

fn dist_macos(p: &Platform) -> Res<Vec<PathBuf>> {
    if !host_is("macos") {
        return Err("macOS 产物需要在 macOS 主机上生成（Apple 链接器与 lipo）".to_owned());
    }
    let mut slices = Vec::new();
    for &t in p.targets {
        ensure_target(t)?;
        exec(&mut cargo_release_bin(p, t))?;
        slices.push(release_dir(t).join("rustflows"));
    }
    let out = dist_dir().join(format!("rustflows-{VERSION}-macos-universal"));
    let mut lipo = Command::new("lipo");
    lipo.arg("-create").arg("-output").arg(&out).args(&slices);
    exec(&mut lipo)?;
    Ok(vec![out])
}

fn dist_windows(p: &Platform) -> Res<Vec<PathBuf>> {
    let target = if host_is("windows") {
        let t = "x86_64-pc-windows-msvc";
        ensure_target(t)?;
        exec(&mut cargo_release_bin(p, t))?;
        t
    } else {
        let t = "x86_64-pc-windows-gnu";
        ensure_target(t)?;
        zigbuild(p, t)?;
        t
    };
    let out = dist_dir().join(format!("rustflows-{VERSION}-windows-x86_64.exe"));
    copy(&release_dir(target).join("rustflows.exe"), &out)?;
    Ok(vec![out])
}

fn dist_linux(p: &Platform) -> Res<Vec<PathBuf>> {
    let base = "x86_64-unknown-linux-gnu";
    ensure_target(base)?;
    if host_is("linux") && env::consts::ARCH == "x86_64" {
        exec(&mut cargo_release_bin(p, base))?;
    } else {
        zigbuild(p, &format!("{base}.{LINUX_GLIBC}"))?;
    }
    let out = dist_dir().join(format!("rustflows-{VERSION}-linux-x86_64"));
    copy(&release_dir(base).join("rustflows"), &out)?;
    Ok(vec![out])
}

fn dist_linux_headless(p: &Platform) -> Res<Vec<PathBuf>> {
    let t = "x86_64-unknown-linux-musl";
    ensure_target(t)?;
    // musl 目标自带 C 运行时，用 Rust 自带的 rust-lld 即可静态链接，不需要其他工具。
    let mut cmd = cargo_release_bin(p, t);
    cmd.env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER", "rust-lld")
        .env(
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS",
            "-C link-self-contained=yes",
        );
    exec(&mut cmd)?;
    let out = dist_dir().join(format!("rustflows-headless-{VERSION}-linux-x86_64-musl"));
    copy(&release_dir(t).join("rustflows"), &out)?;
    Ok(vec![out])
}

fn version_numbers(name: &str) -> Option<Vec<u64>> {
    name.split('.').map(|s| s.parse().ok()).collect()
}

fn newest_build_tools(sdk: &Path) -> Res<PathBuf> {
    let dir = sdk.join("build-tools");
    io(&format!("读取 {}", dir.display()), fs::read_dir(&dir))?
        .filter_map(Result::ok)
        .filter_map(|e| {
            Some((
                version_numbers(&e.file_name().into_string().ok()?)?,
                e.path(),
            ))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, p)| p)
        .ok_or_else(|| format!("{} 下没有 build-tools", sdk.display()))
}

fn newest_platform_jar(sdk: &Path) -> Res<PathBuf> {
    let dir = sdk.join("platforms");
    io(&format!("读取 {}", dir.display()), fs::read_dir(&dir))?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let level: u32 = name.strip_prefix("android-")?.parse().ok()?;
            let jar = e.path().join("android.jar");
            jar.is_file().then_some((level, jar))
        })
        .max_by_key(|(level, _)| *level)
        .map(|(_, jar)| jar)
        .ok_or_else(|| format!("{} 下没有 android.jar", sdk.display()))
}

fn sdk_script(build_tools: &Path, name: &str) -> PathBuf {
    if cfg!(windows) {
        build_tools.join(format!("{name}.bat"))
    } else {
        build_tools.join(name)
    }
}

fn sdk_exe(build_tools: &Path, name: &str) -> PathBuf {
    if cfg!(windows) {
        build_tools.join(format!("{name}.exe"))
    } else {
        build_tools.join(name)
    }
}

fn java_tool(name: &str) -> PathBuf {
    match env::var_os("JAVA_HOME") {
        Some(home) => PathBuf::from(home).join("bin").join(name),
        None => PathBuf::from(name),
    }
}

/// `a.b.c` → a·10⁶ + b·10³ + c，至少为 1。
fn android_version_code() -> String {
    let n = version_numbers(VERSION).unwrap_or_default();
    let get = |i: usize| n.get(i).copied().unwrap_or(0);
    (get(0) * 1_000_000 + get(1) * 1_000 + get(2))
        .max(1)
        .to_string()
}

/// 生成 APK。手机与 Meta Quest 使用同一份清单（Horizon OS 所需的声明对手机没有影响），
/// Quest 版只包含 arm64-v8a。
fn dist_apk(p: &Platform, abis: &[(&str, &str)], label: &str) -> Res<Vec<PathBuf>> {
    let sdk = env::var_os("ANDROID_HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("ANDROID_SDK_ROOT").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .ok_or("未设置 ANDROID_HOME")?;
    let build_tools = newest_build_tools(&sdk)?;
    let android_jar = newest_platform_jar(&sdk)?;
    let api = env::var("RUSTFLOWS_ANDROID_API").unwrap_or_else(|_| DEFAULT_ANDROID_API.to_owned());
    eprintln!(
        "build-tools：{}\nandroid.jar：{}\nminSdk {api}，targetSdk {ANDROID_TARGET_SDK}",
        build_tools.display(),
        android_jar.display()
    );

    let work = work_dir(label);
    fresh_dir(&work)?;
    let stage = work.join("stage");

    for &(target, abi) in abis {
        ensure_target(target)?;
        let mut cmd = cargo_release_lib(p, target, "cdylib");
        let var = format!(
            "CARGO_TARGET_{}_LINKER",
            target.to_uppercase().replace('-', "_")
        );
        if env::var_os(&var).is_none() {
            let linker = android_linker(target).ok_or("未找到 Android NDK 链接器")?;
            cmd.env(&var, linker);
        }
        crate::android_c_toolchain(&mut cmd, target);
        exec(&mut cmd)?;
        copy(
            &release_dir(target).join("librustflows.so"),
            &stage.join("lib").join(abi).join("librustflows.so"),
        )?;
    }

    // 通过最小纯 Android SDK Java 胶水支持 MediaProjection 录屏与无障碍手势注入（manifest 声明 hasCode=true）。
    let packaging = workspace_root().join("packaging").join("android");
    let res_dir = packaging.join("res");
    let compiled_res = work.join("res.zip");
    let has_res = res_dir.is_dir();
    if has_res {
        let mut aapt2_compile = Command::new(sdk_exe(&build_tools, "aapt2"));
        aapt2_compile
            .arg("compile")
            .arg("--dir")
            .arg(&res_dir)
            .arg("-o")
            .arg(&compiled_res);
        exec(&mut aapt2_compile)?;
    }

    let base = work.join("base.apk");
    let mut aapt2 = Command::new(sdk_exe(&build_tools, "aapt2"));
    aapt2
        .arg("link")
        .arg("-o")
        .arg(&base)
        .arg("--manifest")
        .arg(packaging.join("AndroidManifest.xml"))
        .arg("-I")
        .arg(&android_jar)
        .args(["--min-sdk-version", &api])
        .args(["--target-sdk-version", ANDROID_TARGET_SDK])
        .args(["--version-code", &android_version_code()])
        .args(["--version-name", VERSION]);
    if has_res {
        aapt2.arg(&compiled_res);
    }
    exec(&mut aapt2)?;

    // 若存在 Java 胶水源码，先用 javac --release 11 编译为字节码，再由 d8 打包为 classes*.dex。
    let java_dir = packaging.join("java");
    let mut java_files: Vec<PathBuf> = if java_dir.is_dir() {
        all_files(&java_dir)
            .into_iter()
            .filter(|f| f.extension().and_then(|e| e.to_str()) == Some("java"))
            .collect()
    } else {
        Vec::new()
    };
    java_files.sort();
    let mut dex_files: Vec<String> = Vec::new();
    if !java_files.is_empty() {
        let classes_dir = work.join("classes");
        fresh_dir(&classes_dir)?;
        let mut javac = Command::new(java_tool("javac"));
        javac
            .args(["--release", "11", "-encoding", "UTF-8", "-classpath"])
            .arg(&android_jar)
            .arg("-d")
            .arg(&classes_dir)
            .args(&java_files);
        exec(&mut javac)?;

        let mut class_files: Vec<PathBuf> = all_files(&classes_dir)
            .into_iter()
            .filter(|f| f.extension().and_then(|e| e.to_str()) == Some("class"))
            .collect();
        class_files.sort();
        if !class_files.is_empty() {
            let mut d8 = Command::new(sdk_script(&build_tools, "d8"));
            d8.args(["--min-api", &api])
                .arg("--lib")
                .arg(&android_jar)
                .arg("--output")
                .arg(&stage)
                .args(&class_files);
            exec(&mut d8)?;

            for entry in
                io(&format!("读取 {}", stage.display()), fs::read_dir(&stage))?.filter_map(Result::ok)
            {
                if entry.path().is_file()
                    && let Ok(name) = entry.file_name().into_string()
                    && name.starts_with("classes")
                    && name.ends_with(".dex")
                {
                    dex_files.push(name);
                }
            }
            dex_files.sort();
        }
    }

    // 原生库不压缩存放，再按 16 KiB 页对齐，可直接从 APK 映射加载。
    let mut zip_libs = Command::new("zip");
    zip_libs
        .current_dir(&stage)
        .args(["-q", "-0", "-r"])
        .arg(&base)
        .arg("lib");
    exec(&mut zip_libs)?;

    if !dex_files.is_empty() {
        let mut zip_dex = Command::new("zip");
        zip_dex
            .current_dir(&stage)
            .args(["-q", "-r"])
            .arg(&base)
            .args(&dex_files);
        exec(&mut zip_dex)?;
    }

    let aligned = work.join("aligned.apk");
    let mut zipalign = Command::new(sdk_exe(&build_tools, "zipalign"));
    zipalign
        .args(["-P", "16", "-f", "4"])
        .arg(&base)
        .arg(&aligned);
    exec(&mut zipalign)?;

    let out = dist_dir().join(format!("rustflows-{VERSION}-{label}.apk"));
    sign_apk(&build_tools, &aligned, &out)?;
    let mut verify = Command::new(sdk_script(&build_tools, "apksigner"));
    verify.arg("verify").arg(&out);
    exec(&mut verify)?;
    Ok(vec![out])
}

/// 签名。设置了 `RUSTFLOWS_ANDROID_KEYSTORE` 时使用该密钥库
/// （另需 `RUSTFLOWS_ANDROID_KEY_ALIAS`、`RUSTFLOWS_ANDROID_KEYSTORE_PASS`，
/// 可选 `RUSTFLOWS_ANDROID_KEY_PASS`）；否则使用 Android SDK 的调试密钥。
/// 口令通过环境变量传给 apksigner，不出现在命令行参数里。
fn sign_apk(build_tools: &Path, input: &Path, out: &Path) -> Res<()> {
    let mut cmd = Command::new(sdk_script(build_tools, "apksigner"));
    cmd.arg("sign");
    match env::var_os("RUSTFLOWS_ANDROID_KEYSTORE") {
        Some(ks) => {
            let alias = env::var("RUSTFLOWS_ANDROID_KEY_ALIAS")
                .map_err(|_| "还需要设置 RUSTFLOWS_ANDROID_KEY_ALIAS")?;
            if env::var_os("RUSTFLOWS_ANDROID_KEYSTORE_PASS").is_none() {
                return Err("还需要设置 RUSTFLOWS_ANDROID_KEYSTORE_PASS".to_owned());
            }
            let key_pass = if env::var_os("RUSTFLOWS_ANDROID_KEY_PASS").is_some() {
                "env:RUSTFLOWS_ANDROID_KEY_PASS"
            } else {
                "env:RUSTFLOWS_ANDROID_KEYSTORE_PASS"
            };
            cmd.arg("--ks")
                .arg(ks)
                .args(["--ks-key-alias", &alias])
                .args(["--ks-pass", "env:RUSTFLOWS_ANDROID_KEYSTORE_PASS"])
                .args(["--key-pass", key_pass]);
        }
        None => {
            let ks = debug_keystore()?;
            eprintln!("使用调试密钥签名：{}", ks.display());
            cmd.arg("--ks")
                .arg(ks)
                .args(["--ks-key-alias", "androiddebugkey"])
                .args(["--ks-pass", "env:RUSTFLOWS_DEBUG_KEY_PASS"])
                .args(["--key-pass", "env:RUSTFLOWS_DEBUG_KEY_PASS"])
                // Android 调试密钥的公开约定口令。
                .env("RUSTFLOWS_DEBUG_KEY_PASS", "android");
        }
    }
    cmd.arg("--out").arg(out).arg(input);
    exec(&mut cmd)
}

/// Android SDK 的调试密钥库；不存在时在 target/ 下生成一个。
fn debug_keystore() -> Res<PathBuf> {
    if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
        let ks = PathBuf::from(home).join(".android").join("debug.keystore");
        if ks.is_file() {
            return Ok(ks);
        }
    }
    let ks = work_dir("android-debug-key").join("debug.keystore");
    if ks.is_file() {
        return Ok(ks);
    }
    io(
        "创建调试密钥目录",
        fs::create_dir_all(work_dir("android-debug-key")),
    )?;
    let mut keytool = Command::new(java_tool("keytool"));
    keytool
        .args(["-genkeypair", "-keystore"])
        .arg(&ks)
        .args([
            "-alias",
            "androiddebugkey",
            "-keyalg",
            "RSA",
            "-keysize",
            "2048",
        ])
        .args([
            "-validity",
            "10000",
            "-dname",
            "CN=Android Debug,O=Android,C=US",
        ])
        .args(["-storepass:env", "RUSTFLOWS_DEBUG_KEY_PASS"])
        .args(["-keypass:env", "RUSTFLOWS_DEBUG_KEY_PASS"])
        .env("RUSTFLOWS_DEBUG_KEY_PASS", "android");
    exec(&mut keytool)?;
    Ok(ks)
}

fn dist_ios(p: &Platform) -> Res<Vec<PathBuf>> {
    if !host_is("macos") {
        return Err("iOS 产物需要在 macOS 主机上生成（lipo）".to_owned());
    }
    // rustc 只在实际编译时输出 native-static-libs，因此写到 target/ 下的固定文件，
    // 构建结果未变时沿用上次的记录。
    let libs_file = workspace_root()
        .join("target")
        .join("dist-native-libs")
        .join("aarch64-apple-ios.txt");
    io(
        "创建 dist-native-libs",
        fs::create_dir_all(libs_file.parent().unwrap_or(&libs_file)),
    )?;
    for &t in p.targets {
        ensure_target(t)?;
        if t == "aarch64-apple-ios" && !libs_file.is_file() {
            // 若 Cargo 缓存命中导致 rustc 未重新执行，清理顶层 crate 以确保生成 native-static-libs。
            let mut clean = cargo();
            clean.args([
                "clean",
                "-p",
                "rustflows",
                "--target",
                t,
                "--release",
            ]);
            let _ = run(&mut clean);
        }
        let mut cmd = cargo_release_lib(p, t, "staticlib");
        if t == "aarch64-apple-ios" {
            cmd.arg("--").arg(format!(
                "--print=native-static-libs={}",
                libs_file.display()
            ));
        }
        exec(&mut cmd)?;
    }
    let ldflags = io(
        "读取 native-static-libs（可执行 cargo clean -p rustflows 后重试）",
        fs::read_to_string(&libs_file),
    )?
    .split_whitespace()
    .collect::<Vec<_>>()
    .join(" ");
    let work = work_dir("ios");
    fresh_dir(&work)?;
    let sim = work.join("librustflows.a");
    let mut lipo = Command::new("lipo");
    lipo.arg("-create")
        .arg("-output")
        .arg(&sim)
        .arg(release_dir("aarch64-apple-ios-sim").join("librustflows.a"))
        .arg(release_dir("x86_64-apple-ios").join("librustflows.a"));
    exec(&mut lipo)?;

    let packaging = workspace_root().join("packaging").join("ios");
    let header = packaging.join("rustflows.h");
    let ios = dist_dir().join("ios");
    fresh_dir(&ios)?;
    let xc = ios.join("RustFlows.xcframework");
    let device = release_dir("aarch64-apple-ios").join("librustflows.a");
    let mut produced = Vec::new();
    for (id, lib) in [("ios-arm64", device), ("ios-arm64_x86_64-simulator", sim)] {
        let slice = xc.join(id);
        copy(&lib, &slice.join("librustflows.a"))?;
        copy(&header, &slice.join("Headers").join("rustflows.h"))?;
        write(&slice.join("Headers").join("module.modulemap"), MODULEMAP)?;
        produced.push(slice.join("librustflows.a"));
    }
    let plist = xc.join("Info.plist");
    write(&plist, XCFRAMEWORK_PLIST)?;
    let mut lint = Command::new("plutil");
    lint.arg("-lint").arg(&plist);
    exec(&mut lint)?;
    for f in ["main.m", "rustflows.h"] {
        copy(&packaging.join(f), &ios.join(f))?;
        produced.push(ios.join(f));
    }
    let xcassets = packaging.join("Assets.xcassets");
    if xcassets.is_dir() {
        let dst = ios.join("Assets.xcassets");
        copy_dir_all(&xcassets, &dst)?;
        produced.extend(all_files(&dst));
    }
    let template = io(
        "读取 project.yml.in",
        fs::read_to_string(packaging.join("project.yml.in")),
    )?;
    let project = template
        .replace("@VERSION@", VERSION)
        .replace("@LDFLAGS@", &ldflags);
    write(&ios.join("project.yml"), &project)?;
    produced.push(ios.join("project.yml"));
    Ok(produced)
}

fn all_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for e in entries.filter_map(Result::ok) {
        let path = e.path();
        if path.is_dir() {
            out.extend(all_files(&path));
        } else {
            out.push(path);
        }
    }
    out
}

fn write_checksums() -> Res<()> {
    let root = dist_dir();
    let sums = root.join("SHA256SUMS");
    let mut files: Vec<PathBuf> = all_files(&root)
        .into_iter()
        .filter(|f| f != &sums && f.file_name().is_some_and(|n| n != ".DS_Store"))
        .collect();
    files.sort();
    let mut text = String::new();
    for f in files {
        let hash = tools::file_sha256(&f).ok_or_else(|| format!("无法读取 {}", f.display()))?;
        let rel = f.strip_prefix(&root).unwrap_or(&f);
        text.push_str(&format!("{hash}  {}\n", rel.display()));
    }
    write(&sums, &text)
}
