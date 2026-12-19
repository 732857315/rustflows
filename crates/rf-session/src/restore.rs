//! 自动更新重启后的无感现场恢复与端口重绑辅助。
//!
//! - 每次自动更新原地替换后，旧进程在优雅停机时通过 [`save_lines`] 落盘当前连接与页面现场；
//! - 新进程启动后通过 [`take_lines`] 一次性读取并清理恢复快照（超时自动过期，防止误恢复）；
//! - [`start_agent_resilient`] 在更新重启后短时重试绑定默认端口，彻底消除端口抢占退化到随机端口导致失联的问题；
//! - [`should_auto_reconnect`] 判断远端意外断连（如对方自动更新重启）是否应自动重连。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rf_link::{Identity, Waker};

use crate::Agent;

/// 标记当前进程由自动更新重启拉起。
pub const UPDATE_RESTART_ENV: &str = "RUSTFLOWS_UPDATE_RESTART";
/// 更新重启恢复快照的有效期（秒）。超过该时长视为过期并丢弃。
pub const RESTORE_TTL_SECS: u64 = 180;

/// 当前进程是否由原地自动更新重启拉起。
pub fn is_update_restart() -> bool {
    std::env::var_os(UPDATE_RESTART_ENV).is_some()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn restore_path(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join("system").join(format!("restore-{name}.txt"))
}

/// 原子写入一份一次性恢复快照（自动附加时间戳，Unix 上设为 `0600`）。
pub fn save_lines(data_dir: &Path, name: &str, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    let path = restore_path(data_dir, name);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut text = format!("saved_unix={}\n", unix_now());
    for line in lines {
        let clean = line.replace(['\r', '\n'], "");
        if !clean.is_empty() {
            text.push_str(&clean);
            text.push('\n');
        }
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let write_ok = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })()
    .is_ok();
    if write_ok {
        #[cfg(target_os = "windows")]
        let _ = std::fs::remove_file(&path);
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// 一次性读取并立即删除恢复快照；若不存在或已超过 [`RESTORE_TTL_SECS`] 返回 `None`。
pub fn take_lines(data_dir: &Path, name: &str) -> Option<Vec<String>> {
    let path = restore_path(data_dir, name);
    let text = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    let mut it = text.lines();
    let header = it.next()?;
    let saved_unix: u64 = header.strip_prefix("saved_unix=")?.trim().parse().ok()?;
    if unix_now().saturating_sub(saved_unix) > RESTORE_TTL_SECS {
        return None;
    }
    let lines: Vec<String> = it
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    (!lines.is_empty()).then_some(lines)
}

/// 健壮启动被控端监听：
/// - 若为自动更新重启，短时重试绑定默认端口（最多 ~3 秒），防止旧进程内核套接字尚未完全回收时误退化到随机端口；
/// - 返回是否应向 Git 账号目录发布本机端口并注册 Git Issue 跨网监听（更新重启场景始终发布，绝不失联）。
pub fn start_agent_resilient(
    agent: &mut Agent,
    id: &Arc<Identity>,
    waker: Option<Waker>,
    default_port: u16,
) -> bool {
    let restart = is_update_restart();
    let max_attempts = if restart { 6 } else { 1 };
    for attempt in 0..max_attempts {
        if attempt > 0 {
            agent.message = None;
            std::thread::sleep(Duration::from_millis(250));
        }
        agent.start(id, waker.clone(), default_port);
        if agent.listening().is_some() {
            return true;
        }
    }
    agent.message = None;
    agent.start(id, waker, 0);
    restart || std::env::var_os("RUSTFLOWS_DATA_DIR").is_some()
}

/// 判断一次远端断连原因是否属于“意外断开 / 对端可能正在更新重启”，适合自动重连。
///
/// 对端显式拒绝、身份指纹不符或安全拒绝不自动重连。
pub fn should_auto_reconnect(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    let blocked = [
        "拒绝",
        "不允许",
        "不同意",
        "指纹",
        "冒充",
        "不是同一台",
        "权限",
        "denied",
        "rejected",
        "mismatch",
    ];
    !blocked.iter().any(|kw| lower.contains(kw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_and_take_restore_lines_is_one_shot() {
        let dir = std::env::temp_dir().join(format!("rf-restore-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        save_lines(&dir, "desktop", &["grid=1".into(), "fp=abcd".into()]);
        let got = take_lines(&dir, "desktop").expect("首次读取应成功");
        assert_eq!(got, vec!["grid=1".to_owned(), "fp=abcd".to_owned()]);
        assert!(take_lines(&dir, "desktop").is_none(), "二次读取应已清理");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expired_restore_snapshot_is_ignored() {
        let dir = std::env::temp_dir().join(format!("rf-restore-exp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = restore_path(&dir, "kvm");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "saved_unix=100\nfp=abcd\n").unwrap();
        assert!(take_lines(&dir, "kvm").is_none(), "过期恢复快照必须丢弃");
        assert!(!path.exists(), "过期文件应已清理");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_lines_overwrites_existing_snapshot() {
        let dir = std::env::temp_dir().join(format!("rf-restore-ow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        save_lines(&dir, "kvm", &["peer=old".into()]);
        save_lines(&dir, "kvm", &["peer=new".into()]);
        let got = take_lines(&dir, "kvm").expect("覆写后应可读");
        assert_eq!(got, vec!["peer=new".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_reconnect_filter_skips_rejections_and_mismatches() {
        assert!(should_auto_reconnect("对方已断开连接"));
        assert!(should_auto_reconnect("连接已关闭"));
        assert!(should_auto_reconnect("心跳超时"));
        assert!(!should_auto_reconnect("对方拒绝了控制请求"));
        assert!(!should_auto_reconnect("设备指纹不匹配"));
    }
}
