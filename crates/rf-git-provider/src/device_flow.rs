//! GitHub 设备授权（浏览器登录）：用于没有 git 命令行的设备。

use serde_json::Value;

use crate::ProviderError;
use crate::http::{agent, net, status_error};

/// 构建时配置的 GitHub OAuth 应用（设备授权流程）。未配置时可使用浏览器预填令牌页一键登录。
pub const GITHUB_CLIENT_ID: Option<&str> = option_env!("RUSTFLOWS_GITHUB_CLIENT_ID");

/// 获取当前生效的 GitHub OAuth Device Flow Client ID（优先运行时环境变量，其次编译期常量）。
pub fn github_client_id() -> Option<String> {
    if let Ok(v) = std::env::var("RUSTFLOWS_GITHUB_CLIENT_ID") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    GITHUB_CLIENT_ID
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// 在系统默认浏览器中非阻塞打开合法的 HTTP/HTTPS 登录网址（不经 shell、Windows 不弹黑窗）。
pub fn open_browser(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://"))
        || trimmed.chars().any(char::is_control)
    {
        return Err("无效的登录网址".to_owned());
    }
    #[cfg(target_os = "macos")]
    let res = std::process::Command::new("open").arg(trimmed).spawn();
    #[cfg(target_os = "linux")]
    let res = std::process::Command::new("xdg-open").arg(trimmed).spawn();
    #[cfg(target_os = "windows")]
    let res = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", trimmed])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let res: std::io::Result<std::process::Child> = Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "请在系统浏览器中打开该网址",
    ));
    res.map(|_| ()).map_err(|e| format!("无法自动打开浏览器：{e}"))
}

/// GitHub 设备授权：用户在浏览器中输入的代码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCode {
    /// 轮询用。
    pub device_code: String,
    /// 显示给用户。
    pub user_code: String,
    /// 用户打开的网址。
    pub verification_uri: String,
    /// 轮询间隔（秒）。
    pub interval: u64,
    /// 有效期（秒）。
    pub expires_in: u64,
}

/// 开始 GitHub 设备授权。
pub fn github_device_start(client_id: &str) -> Result<DeviceCode, ProviderError> {
    let mut resp = agent()
        .post("https://github.com/login/device/code")
        .header("Accept", "application/json")
        .send_form([("client_id", client_id), ("scope", "repo")])
        .map_err(net)?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().map_err(net)?;
    if status != 200 {
        return Err(status_error(status, &text));
    }
    let v: Value =
        serde_json::from_str(&text).map_err(|e| ProviderError::Service(e.to_string()))?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let n = |k: &str, d: u64| v.get(k).and_then(Value::as_u64).unwrap_or(d);
    Ok(DeviceCode {
        device_code: s("device_code")
            .ok_or_else(|| ProviderError::Service("缺少 device_code".to_owned()))?,
        user_code: s("user_code")
            .ok_or_else(|| ProviderError::Service("缺少 user_code".to_owned()))?,
        verification_uri: s("verification_uri")
            .unwrap_or_else(|| "https://github.com/login/device".to_owned()),
        interval: n("interval", 5).clamp(1, 60),
        expires_in: n("expires_in", 900).clamp(60, 3600),
    })
}

/// 设备授权轮询结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevicePoll {
    /// 用户尚未完成授权。
    Pending,
    /// 需要放慢轮询。
    SlowDown,
    /// 得到令牌。
    Token(String),
}

/// 轮询 GitHub 设备授权。
pub fn github_device_poll(client_id: &str, device_code: &str) -> Result<DevicePoll, ProviderError> {
    let mut resp = agent()
        .post("https://github.com/login/oauth/access_token")
        .header("Accept", "application/json")
        .send_form([
            ("client_id", client_id),
            ("device_code", device_code),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ])
        .map_err(net)?;
    let text = resp.body_mut().read_to_string().map_err(net)?;
    let v: Value =
        serde_json::from_str(&text).map_err(|e| ProviderError::Service(e.to_string()))?;
    if let Some(t) = v.get("access_token").and_then(Value::as_str) {
        return Ok(DevicePoll::Token(t.to_owned()));
    }
    match v.get("error").and_then(Value::as_str) {
        Some("authorization_pending") => Ok(DevicePoll::Pending),
        Some("slow_down") => Ok(DevicePoll::SlowDown),
        Some("expired_token") => Err(ProviderError::Service(
            "授权码已过期，请重新开始".to_owned(),
        )),
        Some("access_denied") => Err(ProviderError::Service("已在浏览器中拒绝授权".to_owned())),
        Some(other) => Err(ProviderError::Service(other.to_owned())),
        None => Err(ProviderError::Service("无法识别的回应".to_owned())),
    }
}
