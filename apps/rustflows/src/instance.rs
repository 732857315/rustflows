//! 桌面端单实例守护（零 unsafe、零新增依赖）：
//!
//! - 在 `data_dir/ui.lock` 上持有标准库独占文件锁（进程异常退出时由操作系统内核自动释放）；
//! - 自动更新重启期间（`RUSTFLOWS_UPDATE_RESTART=1`）短暂重试等待旧进程退出释放锁；
//! - 若已有实例在运行，读取同目录 `ui.wake` 中的回环端口与随机令牌唤醒已有窗口置前，并立即退出，
//!   避免重复打开两个 RustFlows 导致端口漂移到随机端口（如 64704）或键鼠钩子冲突。

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rf_plugin::AppBus;
use sha2::{Digest, Sha256};

const LOCK_FILE: &str = "ui.lock";
const WAKE_FILE: &str = "ui.wake";

/// 持锁期间的守护对象；必须在自动更新拉起新进程前 `drop`，确保新实例立即获得锁。
pub(crate) struct InstanceGuard {
    _lock: Option<File>,
    wake_path: PathBuf,
    wake_addr: Option<SocketAddr>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// 尝试获取单实例锁的结果。
pub(crate) enum Acquire {
    Primary(InstanceGuard),
    AlreadyRunning,
}

impl InstanceGuard {
    fn open_without_lock(data_dir: &Path) -> Self {
        Self {
            _lock: None,
            wake_path: data_dir.join(WAKE_FILE),
            wake_addr: None,
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
        }
    }

    /// 宿主构建完成后挂载回环唤醒监听：后续重复启动的进程只需发来匹配令牌即可把本窗口置前。
    pub(crate) fn attach_wake(&mut self, bus: AppBus) {
        if self._lock.is_none() || self.thread.is_some() {
            return;
        }
        let Ok(listener) = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))) else {
            return;
        };
        let Ok(addr) = listener.local_addr() else {
            return;
        };
        let token = make_wake_token(addr.port());
        let line = format!("{} {token}\n", addr.port());
        let _ = write_wake_file(&self.wake_path, &line);

        let stop = self.stop.clone();
        self.wake_addr = Some(addr);
        self.thread = thread::Builder::new()
            .name("rf-instance-wake".to_owned())
            .spawn(move || {
                for stream in listener.incoming().flatten() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let mut stream = stream;
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut buf = [0u8; 128];
                    if let Ok(n) = stream.read(&mut buf)
                        && let Ok(text) = std::str::from_utf8(&buf[..n])
                        && text.trim() == token
                    {
                        bus.request_window_focus();
                    }
                }
            })
            .ok();
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(addr) = self.wake_addr.take() {
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(100));
        }
        if let Some(handle) = self.thread.take() {
            let deadline = std::time::Instant::now() + Duration::from_millis(250);
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        if let Some(lock) = self._lock.take() {
            let _ = lock.unlock();
            let _ = std::fs::remove_file(&self.wake_path);
        }
    }
}

/// 在初始化插件与监听端口之前尝试获取单实例锁。
pub(crate) fn acquire(data_dir: &Path, wait_for_restart: bool) -> Acquire {
    if std::fs::create_dir_all(data_dir).is_err() {
        return Acquire::Primary(InstanceGuard::open_without_lock(data_dir));
    }
    let lock_path = data_dir.join(LOCK_FILE);
    let Ok(file) = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
    else {
        return Acquire::Primary(InstanceGuard::open_without_lock(data_dir));
    };

    let attempts = if wait_for_restart { 24 } else { 1 };
    for attempt in 0..attempts {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(150));
        }
        match file.try_lock() {
            Ok(()) => {
                return Acquire::Primary(InstanceGuard {
                    _lock: Some(file),
                    wake_path: data_dir.join(WAKE_FILE),
                    wake_addr: None,
                    stop: Arc::new(AtomicBool::new(false)),
                    thread: None,
                });
            }
            Err(std::fs::TryLockError::WouldBlock) => continue,
            Err(_) => return Acquire::Primary(InstanceGuard::open_without_lock(data_dir)),
        }
    }

    poke_existing(&data_dir.join(WAKE_FILE));
    Acquire::AlreadyRunning
}

/// 非侵入检测同数据目录的桌面 GUI 主实例是否正在运行（不唤醒已有窗口，也不创建锁文件）。
#[cfg(feature = "agent")]
pub(crate) fn is_ui_running(data_dir: &Path) -> bool {
    let lock_path = data_dir.join(LOCK_FILE);
    let Ok(file) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(_) => false,
    }
}

fn poke_existing(wake_path: &Path) {
    let Ok(text) = std::fs::read_to_string(wake_path) else {
        return;
    };
    let mut parts = text.split_whitespace();
    let (Some(port_s), Some(token)) = (parts.next(), parts.next()) else {
        return;
    };
    let Ok(port) = port_s.parse::<u16>() else {
        return;
    };
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = writeln!(stream, "{token}");
    }
}

fn make_wake_token(port: u16) -> String {
    let mut hasher = Sha256::new();
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(port.to_le_bytes());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.update(now.to_le_bytes());
    let inst = format!("{:?}", Instant::now());
    hasher.update(inst.as_bytes());
    hasher.finalize()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn write_wake_file(path: &Path, content: &str) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(content.as_bytes())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn second_instance_detects_lock_and_wakes_primary() {
        let dir = std::env::temp_dir().join(format!(
            "rf-instance-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let bus = AppBus::new();
        let Acquire::Primary(mut guard) = acquire(&dir, false) else {
            unreachable!("first acquire should succeed");
        };
        guard.attach_wake(bus.clone());
        assert!(matches!(acquire(&dir, false), Acquire::AlreadyRunning));

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut woken = false;
        while Instant::now() < deadline {
            if bus.take_window_focus() {
                woken = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(woken, "重复启动的第二个实例应唤醒主窗口置前");
        drop(guard);
        assert!(matches!(acquire(&dir, false), Acquire::Primary(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
