//! 控制端发起连接：补全默认端口，在后台线程中依次尝试地址。

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;

use rf_link::{Fingerprint, Identity, Link, LinkError, Waker};

/// 补全默认端口；空地址返回 None。支持 IPv4、主机名和 IPv6（带或不带方括号）。
pub fn normalize_addr(input: &str, default_port: u16) -> Option<String> {
    let addr = input.trim();
    if addr.is_empty() {
        return None;
    }
    // 不带端口的 IPv4/主机名，或带方括号的 IPv6。
    if !addr.contains(':') || addr.ends_with(']') {
        return Some(format!("{addr}:{default_port}"));
    }
    // 不带方括号的 IPv6。
    if addr.matches(':').count() > 1 && !addr.starts_with('[') {
        return Some(format!("[{addr}]:{default_port}"));
    }
    Some(addr.to_owned())
}

/// 正在建立的连接。
#[derive(Debug)]
pub struct Connecting {
    /// 结果。
    pub rx: Receiver<Result<Link, LinkError>>,
    /// 连接的地址（按 IP 连接时用于记住设备；连接账号中的设备时为空）。
    pub addr: String,
}

/// 在后台线程中依次尝试 `targets`，第一个成功的即为结果。`expected` 为对方的公钥指纹
/// （已知设备）；为 None 时首次连接，双方核对验证码。
pub fn connect_in_background(
    targets: Vec<String>,
    identity: Arc<Identity>,
    expected: Option<Fingerprint>,
    waker: Option<Waker>,
    remember_as: String,
) -> std::io::Result<Connecting> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("rf-session-connect".to_owned())
        .spawn(move || {
            let mut result = Err(LinkError::Closed);
            for t in &targets {
                result = rf_link::connect(t, &identity, expected, waker.clone());
                if result.is_ok() {
                    break;
                }
            }
            let _ = tx.send(result);
            if let Some(w) = waker {
                w();
            }
        })?;
    Ok(Connecting {
        rx,
        addr: remember_as,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_gets_default_port() {
        let n = |s| normalize_addr(s, 47801);
        assert_eq!(n(" 192.168.1.20 ").as_deref(), Some("192.168.1.20:47801"));
        assert_eq!(n("192.168.1.20:9000").as_deref(), Some("192.168.1.20:9000"));
        assert_eq!(n("mac-mini.local").as_deref(), Some("mac-mini.local:47801"));
        assert_eq!(n("fe80::1").as_deref(), Some("[fe80::1]:47801"));
        assert_eq!(n("[fe80::1]").as_deref(), Some("[fe80::1]:47801"));
        assert_eq!(n("[fe80::1]:9000").as_deref(), Some("[fe80::1]:9000"));
        assert_eq!(n("  "), None);
    }
}
