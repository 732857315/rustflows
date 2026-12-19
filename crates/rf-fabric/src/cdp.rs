//! 跨设备浏览器 Chrome DevTools Protocol（CDP）探测与隧道地址重写。
//!
//! 配合 `TunnelHub` 正向转发，把远端任意设备（macOS / Windows / Linux / Android WebView /
//! Meta Quest 浏览器）的 CDP 端口（默认 `9222`）安全映射到控制端本机 `127.0.0.1:<local_port>`，
//! 并自动把返回的 `webSocketDebuggerUrl` 重写为本机隧道端口，方便 AI 助手与人类直接联调 DOM、
//! 控制台与网络请求。

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// 单个浏览器标签页 / 调试目标信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdpTarget {
    /// 目标 ID。
    pub id: String,
    /// 类型（如 `"page"`、`"service_worker"`）。
    pub target_type: String,
    /// 页面标题。
    pub title: String,
    /// 页面 URL。
    pub url: String,
    /// 已重写为本地加密隧道端口的 WebSocket 调试 URL。
    pub ws_url: Option<String>,
}

/// CDP 探测结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdpProbeResult {
    /// 本地加密隧道监听端口。
    pub local_port: u16,
    /// 浏览器版本标识（例如 `Chrome/132.0...`）。
    pub browser: String,
    /// CDP 协议版本。
    pub protocol_version: String,
    /// 已重写为本地隧道端口的浏览器级 WebSocket 调试地址。
    pub browser_ws_url: Option<String>,
    /// 当前打开的调试目标（标签页 / WebView）列表。
    pub targets: Vec<CdpTarget>,
}

/// 将 `ws://127.0.0.1:9222/devtools/...` 重写为 `ws://127.0.0.1:<local_port>/devtools/...`。
pub fn rewrite_ws_url(raw: &str, local_port: u16) -> String {
    if let Some(rest) = raw.strip_prefix("ws://")
        && let Some((_, path)) = rest.split_once('/')
    {
        return format!("ws://127.0.0.1:{local_port}/{path}");
    }
    raw.to_owned()
}

/// 通过本地转发端口查询远端浏览器 `/json/version` 与 `/json/list`。
pub fn probe_cdp(local_port: u16, timeout: Duration) -> Result<CdpProbeResult, String> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .build()
        .new_agent();

    let ver_url = format!("http://127.0.0.1:{local_port}/json/version");
    let mut ver_resp = agent
        .get(&ver_url)
        .call()
        .map_err(|e| format!("无法访问远端 CDP 端点 {ver_url}（请确认目标浏览器已带 --remote-debugging-port 启动）：{e}"))?;
    let ver_text = ver_resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("读取 CDP /json/version 失败：{e}"))?;
    let ver_json: serde_json::Value = serde_json::from_str(&ver_text)
        .map_err(|e| format!("解析 CDP /json/version JSON 失败：{e}"))?;

    let browser = ver_json
        .get("Browser")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_owned();
    let protocol_version = ver_json
        .get("Protocol-Version")
        .and_then(|v| v.as_str())
        .unwrap_or("1.3")
        .to_owned();
    let browser_ws_url = ver_json
        .get("webSocketDebuggerUrl")
        .and_then(|v| v.as_str())
        .map(|u| rewrite_ws_url(u, local_port));

    let list_url = format!("http://127.0.0.1:{local_port}/json/list");
    let mut targets = Vec::new();
    if let Ok(mut list_resp) = agent.get(&list_url).call()
        && let Ok(list_text) = list_resp.body_mut().read_to_string()
        && let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&list_text)
    {
        for item in arr {
            let id = item
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            let target_type = item
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("page")
                .to_owned();
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            let url = item
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            let ws_url = item
                .get("webSocketDebuggerUrl")
                .and_then(|v| v.as_str())
                .map(|u| rewrite_ws_url(u, local_port));
            targets.push(CdpTarget {
                id,
                target_type,
                title,
                url,
                ws_url,
            });
        }
    }

    Ok(CdpProbeResult {
        local_port,
        browser,
        protocol_version,
        browser_ws_url,
        targets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_cdp_websocket_port_to_local_tunnel() {
        assert_eq!(
            rewrite_ws_url("ws://127.0.0.1:9222/devtools/browser/abc", 51234),
            "ws://127.0.0.1:51234/devtools/browser/abc"
        );
        assert_eq!(
            rewrite_ws_url("ws://localhost:9222/devtools/page/1", 40000),
            "ws://127.0.0.1:40000/devtools/page/1"
        );
    }
}
