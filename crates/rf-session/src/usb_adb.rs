//! 桌面端 USB（ADB）直连自动桥接：
//!
//! 当 Android 手机或 Meta Quest 头显通过 USB 数据线插在电脑上时：
//! - 即使对端开启了 Clash / Mihomo / v2rayNG 等全局 TUN VPN（拦截入站 Wi-Fi TCP/UDP），
//!   或处于不同局域网 / 飞行模式，本模块也能自动发现 USB 设备并通过 `adb forward` 映射本机回环端口；
//! - 随后以 1-RTT TLS 1.3 公钥指纹探测确认对端身份，并把 `Fingerprint → 127.0.0.1:<port>` 注入
//!   设备在线探测与智能建连的最高优先级直连路径，实现 <1ms 低延迟、USB 3.0 高带宽即插即用。

/// 解析 `adb devices` 输出中处于 `device` 在线状态的序列号列表。
#[cfg(any(
    target_os = "macos",
    target_os = "windows",
    target_os = "linux",
    test
))]
pub(crate) fn parse_adb_devices(output: &str) -> Vec<String> {
    let mut serials = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("List of devices") || trimmed.starts_with('*')
        {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(serial) = parts.next() else {
            continue;
        };
        let Some(state) = parts.next() else {
            continue;
        };
        if state == "device" && !serials.iter().any(|s| s == serial) {
            serials.push(serial.to_owned());
        }
    }
    serials
}

/// 解析 `adb forward --list` 输出，提取已转发到远端 `tcp:47802` 的 `(serial, local_port)`。
#[cfg(any(
    target_os = "macos",
    target_os = "windows",
    target_os = "linux",
    test
))]
pub(crate) fn parse_adb_forwards(output: &str, remote_port: u16) -> Vec<(String, u16)> {
    let expected_remote = format!("tcp:{remote_port}");
    let mut out = Vec::new();
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let (Some(serial), Some(local), Some(remote)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if remote != expected_remote {
            continue;
        }
        if let Some(p_str) = local.strip_prefix("tcp:")
            && let Ok(port) = p_str.parse::<u16>()
            && port >= 1024
        {
            out.push((serial.to_owned(), port));
        }
    }
    out
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
mod desktop {
    use std::collections::{HashMap, HashSet};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::{Mutex, OnceLock, PoisonError, RwLock};
    use std::thread;
    use std::time::{Duration, Instant};

    use rf_link::Fingerprint;

    use super::{parse_adb_devices, parse_adb_forwards};

    const REMOTE_DESKTOP_PORT: u16 = 47802;
    const PORT_BASE: u16 = 47920;
    const PORT_SPAN: u16 = 16;
    const POLL_INTERVAL: Duration = Duration::from_secs(4);
    const PROBE_TIMEOUT: Duration = Duration::from_millis(650);

    #[derive(Default)]
    struct BridgeState {
        by_fp: HashMap<Fingerprint, SocketAddr>,
        serial_port: HashMap<String, u16>,
        last_sync: Option<Instant>,
    }

    fn state() -> &'static RwLock<BridgeState> {
        static STATE: OnceLock<RwLock<BridgeState>> = OnceLock::new();
        STATE.get_or_init(|| RwLock::new(BridgeState::default()))
    }

    fn sync_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn find_adb() -> Option<PathBuf> {
        if let Some(raw) = std::env::var_os("ADB_PATH") {
            let p = PathBuf::from(raw);
            if p.is_file() {
                return Some(p);
            }
        }
        let bin = if cfg!(target_os = "windows") {
            "adb.exe"
        } else {
            "adb"
        };
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let cand = dir.join(bin);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
        // macOS Finder / Dock 启动的应用不含 Homebrew 与 Android SDK PATH，显式探测常见安装位置。
        let mut extras: Vec<PathBuf> = Vec::new();
        #[cfg(target_os = "macos")]
        {
            extras.push(PathBuf::from("/opt/homebrew/bin/adb"));
            extras.push(PathBuf::from("/usr/local/bin/adb"));
            if let Some(home) = std::env::var_os("HOME") {
                extras.push(PathBuf::from(home).join("Library/Android/sdk/platform-tools/adb"));
            }
        }
        #[cfg(target_os = "linux")]
        {
            extras.push(PathBuf::from("/usr/bin/adb"));
            extras.push(PathBuf::from("/usr/local/bin/adb"));
            if let Some(home) = std::env::var_os("HOME") {
                extras.push(PathBuf::from(home).join("Android/Sdk/platform-tools/adb"));
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(local) = std::env::var_os("LOCALAPPDATA") {
                extras.push(PathBuf::from(local).join(r"Android\Sdk\platform-tools\adb.exe"));
            }
        }
        if let Some(sdk) = std::env::var_os("ANDROID_HOME")
            .or_else(|| std::env::var_os("ANDROID_SDK_ROOT"))
        {
            extras.push(PathBuf::from(sdk).join("platform-tools").join(bin));
        }
        extras.into_iter().find(|p| p.is_file())
    }

    fn run_adb(adb: &Path, args: &[&str]) -> Option<String> {
        let mut cmd = Command::new(adb);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let out = cmd.output().ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn alloc_port(
        serial: &str,
        existing: &[(String, u16)],
        prev: &HashMap<String, u16>,
        used: &HashSet<u16>,
    ) -> Option<u16> {
        if let Some((_, p)) = existing.iter().find(|(s, _)| s == serial) {
            return Some(*p);
        }
        if let Some(&p) = prev.get(serial)
            && !used.contains(&p)
        {
            return Some(p);
        }
        for offset in 0..PORT_SPAN {
            let p = PORT_BASE + offset;
            if !used.contains(&p) {
                return Some(p);
            }
        }
        None
    }

    /// 立即同步一次本机已插线 USB Android / Quest 设备及其 `adb forward` 回环端口映射。
    pub fn sync_once() {
        let Ok(_guard) = sync_lock().try_lock() else {
            return;
        };
        let Some(adb) = find_adb() else {
            return;
        };
        let Some(dev_out) = run_adb(&adb, &["devices"]) else {
            return;
        };
        let serials = parse_adb_devices(&dev_out);
        if serials.is_empty() {
            let mut st = state().write().unwrap_or_else(PoisonError::into_inner);
            st.by_fp.clear();
            st.serial_port.clear();
            st.last_sync = Some(Instant::now());
            return;
        }
        let existing_fwd = run_adb(&adb, &["forward", "--list"])
            .map(|o| parse_adb_forwards(&o, REMOTE_DESKTOP_PORT))
            .unwrap_or_default();
        let prev_ports = state()
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .serial_port
            .clone();

        let mut used: HashSet<u16> = existing_fwd.iter().map(|(_, p)| *p).collect();
        let mut next_by_fp = HashMap::new();
        let mut next_serial_port = HashMap::new();

        for serial in serials {
            let Some(local_port) = alloc_port(&serial, &existing_fwd, &prev_ports, &used) else {
                continue;
            };
            used.insert(local_port);
            let already = existing_fwd
                .iter()
                .any(|(s, p)| s == &serial && *p == local_port);
            if !already {
                let l_arg = format!("tcp:{local_port}");
                let r_arg = format!("tcp:{REMOTE_DESKTOP_PORT}");
                if run_adb(&adb, &["-s", &serial, "forward", &l_arg, &r_arg]).is_none() {
                    continue;
                }
            }
            next_serial_port.insert(serial, local_port);
            let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local_port);
            if let Some(fp) = rf_link::probe_peer_fingerprint(addr, PROBE_TIMEOUT) {
                next_by_fp.insert(fp, addr);
            }
        }

        let mut st = state().write().unwrap_or_else(PoisonError::into_inner);
        st.by_fp = next_by_fp;
        st.serial_port = next_serial_port;
        st.last_sync = Some(Instant::now());
    }

    /// 幂等启动后台 USB ADB 发现线程（每 4 秒刷新一次，无 `adb` 或无 USB 设备时近零开销）。
    pub fn ensure_started() {
        static STARTED: OnceLock<()> = OnceLock::new();
        STARTED.get_or_init(|| {
            let _ = thread::Builder::new()
                .name("rf-usb-adb".to_owned())
                .spawn(|| loop {
                    sync_once();
                    thread::sleep(POLL_INTERVAL);
                });
        });
    }

    /// 查询指定设备指纹当前是否已有可用的 USB ADB 本机直连回环地址（`127.0.0.1:<port>`）。
    pub fn local_addr_for(fp: Fingerprint) -> Option<SocketAddr> {
        state()
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .by_fp
            .get(&fp)
            .copied()
    }

    /// 返回当前已发现的全部 USB 直连设备 `(Fingerprint, 127.0.0.1:<port>)`。
    pub fn all_usb_devices() -> Vec<(Fingerprint, SocketAddr)> {
        state()
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .by_fp
            .iter()
            .map(|(fp, addr)| (*fp, *addr))
            .collect()
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
mod desktop {
    use std::net::SocketAddr;
    use rf_link::Fingerprint;

    pub fn sync_once() {}
    pub fn ensure_started() {}
    pub fn local_addr_for(_fp: Fingerprint) -> Option<SocketAddr> {
        None
    }
    pub fn all_usb_devices() -> Vec<(Fingerprint, SocketAddr)> {
        Vec::new()
    }
}

pub use desktop::{all_usb_devices, ensure_started, local_addr_for, sync_once};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adb_devices_and_forwards() {
        let devs = "\
List of devices attached
2G0YC1ZG4507YF\tdevice
offline_dev\toffline
unauth_dev\tunauthorized
emulator-5554\tdevice
";
        assert_eq!(
            parse_adb_devices(devs),
            vec!["2G0YC1ZG4507YF".to_owned(), "emulator-5554".to_owned()]
        );

        let fwds = "\
2G0YC1ZG4507YF tcp:47920 tcp:47802
2G0YC1ZG4507YF tcp:8080 tcp:8080
emulator-5554 tcp:47921 tcp:47802
";
        assert_eq!(
            parse_adb_forwards(fwds, 47802),
            vec![
                ("2G0YC1ZG4507YF".to_owned(), 47920),
                ("emulator-5554".to_owned(), 47921),
            ]
        );
    }
}
