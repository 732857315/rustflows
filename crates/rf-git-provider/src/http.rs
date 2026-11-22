//! GitHub REST v3 与 Gitee API v5 的仓库内容接口。

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use crate::{Provider, ProviderError, RepoApi, RepoFile};

/// 只发送通用的客户端名称。
const USER_AGENT: &str = "RustFlows";

pub(crate) fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .proxy(ureq::Proxy::try_from_env())
        .http_status_as_error(false)
        .user_agent(USER_AGENT)
        .build()
        .into()
}

pub(crate) fn net(e: ureq::Error) -> ProviderError {
    ProviderError::Network(e.to_string())
}

fn message_of(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| body.to_owned())
        .chars()
        .take(160)
        .collect()
}

pub(crate) fn status_error(status: u16, body: &str) -> ProviderError {
    match status {
        401 => ProviderError::Unauthorized,
        403 => ProviderError::Forbidden(message_of(body)),
        404 => ProviderError::NotFound,
        409 | 422 if body.contains("sha") => ProviderError::Conflict,
        409 => ProviderError::Conflict,
        _ => ProviderError::Service(format!("HTTP {status}：{}", message_of(body))),
    }
}

/// 路径片段只允许常见文件名字符，防止拼出意外的接口地址。
fn safe_path(path: &str) -> Result<&str, ProviderError> {
    let ok = !path.is_empty()
        && path.split('/').all(|seg| {
            !seg.is_empty()
                && seg != "."
                && seg != ".."
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        });
    if ok {
        Ok(path)
    } else {
        Err(ProviderError::Service(format!("不允许的路径：{path}")))
    }
}

/// 通过 HTTPS 访问 GitHub / Gitee 的仓库。
pub struct HttpRepo {
    provider: Provider,
    token: String,
    agent: ureq::Agent,
}

impl std::fmt::Debug for HttpRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRepo")
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

enum Method {
    Get,
    Post,
    Put,
    Delete,
}

impl HttpRepo {
    /// 使用令牌访问。
    pub fn new(provider: Provider, token: String) -> Self {
        Self {
            provider,
            token,
            agent: agent(),
        }
    }

    fn github(&self) -> bool {
        self.provider == Provider::GitHub
    }

    /// GitHub 用请求头携带令牌；Gitee 放在查询串或正文中（见 [`HttpRepo::url`]）。
    fn auth<B>(&self, req: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        if self.github() {
            req.header("Authorization", format!("Bearer {}", self.token))
                .header("Accept", "application/vnd.github+json")
        } else {
            req
        }
    }

    fn url(&self, path: &str, query: &[(&str, &str)]) -> String {
        let base = match self.provider {
            Provider::GitHub => "https://api.github.com",
            Provider::Gitee => "https://gitee.com/api/v5",
        };
        let mut pairs: Vec<(String, String)> = query
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        if !self.github() {
            pairs.push(("access_token".to_owned(), self.token.clone()));
        }
        if pairs.is_empty() {
            return format!("{base}{path}");
        }
        let q: Vec<String> = pairs
            .iter()
            .map(|(k, v)| format!("{k}={}", encode(v)))
            .collect();
        format!("{base}{path}?{}", q.join("&"))
    }

    fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, ProviderError> {
        // Gitee 的 DELETE 参数放在查询串中。
        let (path_q, body) = match (&method, body, self.github()) {
            (Method::Delete, Some(b), false) => {
                let pairs: Vec<(String, String)> = b
                    .as_object()
                    .map(|o| {
                        o.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                            .collect()
                    })
                    .unwrap_or_default();
                let refs: Vec<(&str, &str)> = pairs
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                (self.url(path, &refs), None)
            }
            (_, b, _) => (self.url(path, &[]), b),
        };
        let url = path_q;
        let mut body = body;
        if !self.github()
            && let Some(obj) = body.as_mut().and_then(Value::as_object_mut)
        {
            obj.insert("access_token".to_owned(), Value::String(self.token.clone()));
        }
        let json = "application/json";
        let result = match (method, body) {
            (Method::Get, _) => self.auth(self.agent.get(&url)).call(),
            (Method::Delete, None) => self.auth(self.agent.delete(&url)).call(),
            (Method::Delete, Some(b)) => self
                .auth(self.agent.delete(&url).force_send_body())
                .header("Content-Type", json)
                .send(b.to_string()),
            (Method::Post, Some(b)) => self
                .auth(self.agent.post(&url))
                .header("Content-Type", json)
                .send(b.to_string()),
            (Method::Put, Some(b)) => self
                .auth(self.agent.put(&url))
                .header("Content-Type", json)
                .send(b.to_string()),
            (Method::Post | Method::Put, None) => {
                return Err(ProviderError::Service("缺少请求内容".to_owned()));
            }
        };
        let mut resp = result.map_err(net)?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .with_config()
            .limit(4 * 1024 * 1024)
            .read_to_string()
            .map_err(net)?;
        if !(200..300).contains(&status) {
            return Err(status_error(status, &text));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text)
            .map_err(|e| ProviderError::Service(format!("无法解析回应：{e}")))
    }
}

fn encode(v: &str) -> String {
    v.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

impl RepoApi for HttpRepo {
    fn login(&self) -> Result<String, ProviderError> {
        self.call(Method::Get, "/user", None)?
            .get("login")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| ProviderError::Service("回应中没有登录名".to_owned()))
    }

    fn ensure_private_repo(
        &self,
        owner: &str,
        repo: &str,
        description: &str,
    ) -> Result<bool, ProviderError> {
        let (owner, repo) = (safe_path(owner)?, safe_path(repo)?);
        match self.call(Method::Get, &format!("/repos/{owner}/{repo}"), None) {
            Ok(_) => Ok(false),
            Err(ProviderError::NotFound) => {
                self.call(
                    Method::Post,
                    "/user/repos",
                    Some(json!({
                        "name": repo,
                        "description": description,
                        "private": true,
                        "auto_init": true,
                    })),
                )?;
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }

    fn list(&self, owner: &str, repo: &str, dir: &str) -> Result<Vec<RepoFile>, ProviderError> {
        let path = format!(
            "/repos/{}/{}/contents/{}",
            safe_path(owner)?,
            safe_path(repo)?,
            safe_path(dir)?
        );
        let v = match self.call(Method::Get, &path, None) {
            Err(ProviderError::NotFound) => return Ok(Vec::new()),
            other => other?,
        };
        Ok(v.as_array()
            .map(|items| {
                items
                    .iter()
                    .filter(|i| i.get("type").and_then(Value::as_str) == Some("file"))
                    .filter_map(|i| {
                        Some(RepoFile {
                            name: i.get("name")?.as_str()?.to_owned(),
                            sha: i.get("sha")?.as_str()?.to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    fn read(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
    ) -> Result<(Vec<u8>, String), ProviderError> {
        let url = format!(
            "/repos/{}/{}/contents/{}",
            safe_path(owner)?,
            safe_path(repo)?,
            safe_path(path)?
        );
        let v = self.call(Method::Get, &url, None)?;
        let sha = v
            .get("sha")
            .and_then(Value::as_str)
            .ok_or_else(|| ProviderError::Service("回应中没有 sha".to_owned()))?
            .to_owned();
        let b64: String = v
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let bytes = STANDARD
            .decode(b64)
            .map_err(|e| ProviderError::Service(format!("内容编码错误：{e}")))?;
        Ok((bytes, sha))
    }

    fn write(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        content: &[u8],
        sha: Option<&str>,
        message: &str,
    ) -> Result<(), ProviderError> {
        let url = format!(
            "/repos/{}/{}/contents/{}",
            safe_path(owner)?,
            safe_path(repo)?,
            safe_path(path)?
        );
        let mut body = json!({ "message": message, "content": STANDARD.encode(content) });
        if let Some(sha) = sha {
            body["sha"] = Value::String(sha.to_owned());
        }
        // GitHub 新建与更新都用 PUT；Gitee 新建用 POST、更新用 PUT。
        let method = if self.github() || sha.is_some() {
            Method::Put
        } else {
            Method::Post
        };
        self.call(method, &url, Some(body)).map(|_| ())
    }

    fn delete(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        sha: &str,
        message: &str,
    ) -> Result<(), ProviderError> {
        let url = format!(
            "/repos/{}/{}/contents/{}",
            safe_path(owner)?,
            safe_path(repo)?,
            safe_path(path)?
        );
        self.call(
            Method::Delete,
            &url,
            Some(json!({ "message": message, "sha": sha })),
        )
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_restricted() {
        assert!(safe_path("devices/abc.json").is_ok());
        assert!(safe_path("../x").is_err());
        assert!(safe_path("a//b").is_err());
        assert!(safe_path("a?b").is_err());
        assert!(safe_path("").is_err());
    }

    #[test]
    fn gitee_token_goes_into_query_and_is_encoded() {
        let r = HttpRepo::new(Provider::Gitee, "t+k/1".to_owned());
        assert_eq!(
            r.url("/user", &[]),
            "https://gitee.com/api/v5/user?access_token=t%2Bk%2F1"
        );
        let g = HttpRepo::new(Provider::GitHub, "secret".to_owned());
        assert_eq!(g.url("/user", &[]), "https://api.github.com/user");
        assert!(!format!("{g:?}").contains("secret"), "调试输出不应包含令牌");
    }

    #[test]
    fn status_mapping() {
        assert_eq!(status_error(401, "{}"), ProviderError::Unauthorized);
        assert_eq!(status_error(404, "{}"), ProviderError::NotFound);
        assert_eq!(status_error(409, "{}"), ProviderError::Conflict);
        assert!(
            matches!(status_error(403, r#"{"message":"rate"}"#), ProviderError::Forbidden(m) if m == "rate")
        );
    }
}
