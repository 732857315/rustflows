//! 零信任密文中继与会合服务器（`rustflows server`）。
//!
//! 只按设备公钥指纹与服务类型撮合两端并盲转发密文，不接触明文画面、键鼠、剪贴板或文件。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use rf_link::{DEFAULT_RELAY_PORT, RelayConfig, RelayServer};

use crate::RunError;

/// 中继服务器命令行选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerOptions {
    /// 监听地址。
    pub listen: SocketAddr,
    /// 可选访问口令（也支持通过环境变量 `RUSTFLOWS_RELAY_TOKEN` 提供）。
    pub token: Option<String>,
    /// 最大待命设备槽位数。
    pub max_waiting: usize,
    /// 最大并发转发会话数。
    pub max_sessions: usize,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DEFAULT_RELAY_PORT),
            token: std::env::var("RUSTFLOWS_RELAY_TOKEN")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            max_waiting: 1024,
            max_sessions: 256,
        }
    }
}

impl ServerOptions {
    /// 解析 `rustflows server [...]` 参数。
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut opts = Self::default();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--listen" | "-l" => {
                    let raw = it
                        .next()
                        .ok_or_else(|| "--listen 需要监听地址，例如 0.0.0.0:47800".to_owned())?;
                    opts.listen = parse_listen(raw)?;
                }
                "--token" => {
                    let tok = it.next().ok_or_else(|| "--token 需要访问口令".to_owned())?;
                    let t = tok.trim();
                    opts.token = (!t.is_empty()).then(|| t.to_owned());
                }
                "--max-waiting" => {
                    let raw = it
                        .next()
                        .ok_or_else(|| "--max-waiting 需要正整数".to_owned())?;
                    opts.max_waiting = raw
                        .parse::<usize>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| format!("无效的 --max-waiting：{raw}"))?;
                }
                "--max-sessions" => {
                    let raw = it
                        .next()
                        .ok_or_else(|| "--max-sessions 需要正整数".to_owned())?;
                    opts.max_sessions = raw
                        .parse::<usize>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| format!("无效的 --max-sessions：{raw}"))?;
                }
                other => return Err(format!("无法识别的 server 参数：{other}")),
            }
        }
        Ok(opts)
    }
}

fn parse_listen(raw: &str) -> Result<SocketAddr, String> {
    if let Ok(addr) = raw.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Ok(port) = raw.parse::<u16>() {
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port));
    }
    if let Ok(ip) = raw.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, DEFAULT_RELAY_PORT));
    }
    Err(format!(
        "无效的监听地址：{raw}（示例：0.0.0.0:47800 或 47800）"
    ))
}

/// 启动中继服务器并保持运行，直到进程收到终止信号。
pub fn run_server(opts: ServerOptions) -> Result<(), RunError> {
    let has_token = opts.token.is_some();
    let server = RelayServer::start(RelayConfig {
        listen: opts.listen,
        token: opts.token,
        max_waiting: opts.max_waiting,
        max_sessions: opts.max_sessions,
    })
    .map_err(|e| RunError::Server(e.to_string()))?;

    eprintln!(
        "RustFlows 中继服务器已启动：{}",
        server.local_addr()
    );
    eprintln!(
        "访问口令：{} · 容量：{} 待命 / {} 并发会话 · 仅转发端到端 TLS 1.3 密文",
        if has_token { "已启用" } else { "未启用（公网部署建议设置 --token 或 RUSTFLOWS_RELAY_TOKEN）" },
        opts.max_waiting,
        opts.max_sessions,
    );

    let mut last_stats = server.stats();
    loop {
        std::thread::sleep(Duration::from_secs(10));
        let stats = server.stats();
        if stats != last_stats {
            eprintln!(
                "[relay] 待命 {} · 活跃会话 {} · 累计配对 {}",
                stats.waiting, stats.active_sessions, stats.total_paired
            );
            last_stats = stats;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_server_cli_options() {
        let args: Vec<String> = [
            "--listen",
            "127.0.0.1:49000",
            "--token",
            "abc",
            "--max-waiting",
            "64",
            "--max-sessions",
            "16",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let opts = ServerOptions::parse(&args).unwrap();
        assert_eq!(opts.listen, SocketAddr::from(([127, 0, 0, 1], 49000)));
        assert_eq!(opts.token.as_deref(), Some("abc"));
        assert_eq!(opts.max_waiting, 64);
        assert_eq!(opts.max_sessions, 16);

        assert_eq!(
            parse_listen("47800").unwrap(),
            SocketAddr::from(([0, 0, 0, 0], 47800))
        );
        assert!(ServerOptions::parse(&["--unknown".to_owned()]).is_err());
    }
}
