//! GitHub REST v3、Gitee API v5、Gitea/Forgejo API v1 与 GitLab API v4 仓库内容接口。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use crate::{Provider, ProviderError, RepoApi, RepoComment, RepoFile, RepoIssue};

/// 只发送通用的客户端名称。
const USER_AGENT: &str = "RustFlows";
/// 单个 `HttpRepo` 实例最多缓存的 ETag 条目数，防止长时间运行内存增长。
const MAX_ETAG_ENTRIES: usize = 64;

pub(crate) fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(8)))
        .timeout_global(Some(Duration::from_secs(20)))
        .proxy(ureq::Proxy::try_from_env())
        .http_status_as_error(false)
        .user_agent(USER_AGENT)
        .build()
        .into()
}

fn fresh_retry_agent(api_base: &str) -> ureq::Agent {
    let is_loopback = api_base.starts_with("http://127.0.0.1")
        || api_base.starts_with("http://localhost")
        || api_base.starts_with("http://[::1]");
    let mut cfg = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(8)))
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .user_agent(USER_AGENT);
    if !is_loopback {
        cfg = cfg.proxy(ureq::Proxy::try_from_env());
    }
    cfg.build().into()
}

/// 判断是否属于代理空闲断链 / TLS EOF / 连接重置等可安全重试的瞬态传输错误。
fn is_transient_transport_error(err: &ureq::Error) -> bool {
    use std::io::ErrorKind;
    match err {
        ureq::Error::Io(io_err) => matches!(
            io_err.kind(),
            ErrorKind::UnexpectedEof
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::TimedOut
                | ErrorKind::Interrupted
                | ErrorKind::WouldBlock
        ),
        ureq::Error::ConnectionFailed | ureq::Error::Timeout(_) | ureq::Error::Tls(_) => true,
        other => {
            let msg = other.to_string().to_ascii_lowercase();
            msg.contains("unexpected end of file")
                || msg.contains("connection reset")
                || msg.contains("broken pipe")
        }
    }
}

/// 执行带瞬态传输错误自动重试的 HTTP 请求：首轮复用长连接池，
/// 若遇到代理/NAT 静默断开导致的 EOF 或连接重置，立即用全新连接重试最多 2 次。
fn run_with_retry<F>(api_base: &str, primary: &ureq::Agent, mut f: F) -> Result<ureq::http::Response<ureq::Body>, ureq::Error>
where
    F: FnMut(&ureq::Agent) -> Result<ureq::http::Response<ureq::Body>, ureq::Error>,
{
    let delays_ms = [150u64, 350u64];
    let mut last_err = match f(primary) {
        Ok(resp) => return Ok(resp),
        Err(e) if is_transient_transport_error(&e) => e,
        Err(e) => return Err(e),
    };
    for delay in delays_ms {
        std::thread::sleep(Duration::from_millis(delay));
        let fresh = fresh_retry_agent(api_base);
        match f(&fresh) {
            Ok(resp) => return Ok(resp),
            Err(e) if is_transient_transport_error(&e) => last_err = e,
            Err(e) => return Err(e),
        }
    }
    Err(last_err)
}

pub(crate) fn net(e: ureq::Error) -> ProviderError {
    ProviderError::Network(e.to_string())
}

fn message_of(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("message")
                .or_else(|| v.get("error"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| body.to_owned())
        .chars()
        .take(160)
        .collect()
}

pub(crate) fn status_error(status: u16, body: &str) -> ProviderError {
    match status {
        401 => ProviderError::Unauthorized,
        403 if body.to_ascii_lowercase().contains("rate limit") => {
            ProviderError::RateLimited(message_of(body))
        }
        403 => ProviderError::Forbidden(message_of(body)),
        404 => ProviderError::NotFound,
        409 | 422 if body.contains("sha") || body.contains("already exists") => {
            ProviderError::Conflict
        }
        409 => ProviderError::Conflict,
        429 => ProviderError::RateLimited(message_of(body)),
        _ => ProviderError::Service(format!("HTTP {status}：{}", message_of(body))),
    }
}

/// Issue 编号片段只允许字母数字、连字符和下划线，防止拼接非法路径。
fn safe_issue_number(number: &str) -> Result<&str, ProviderError> {
    let ok = !number.is_empty()
        && number.len() <= 32
        && number
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if ok {
        Ok(number)
    } else {
        Err(ProviderError::Service(format!("无效的 Issue 编号：{number}")))
    }
}

fn id_to_string(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::to_owned)
        .or_else(|| v.as_u64().map(|n| n.to_string()))
        .or_else(|| v.as_i64().map(|n| n.to_string()))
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

/// 规范化自建实例根地址（例如 `git.example.com` → `https://git.example.com`），只允许 http/https。
fn normalize_base(provider: Provider, custom_base: Option<&str>) -> String {
    if let Some(raw) = custom_base.map(str::trim).filter(|s| !s.is_empty()) {
        let trimmed = raw.trim_end_matches('/');
        let origin = if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            trimmed.to_owned()
        } else {
            format!("https://{trimmed}")
        };
        return match provider {
            Provider::GitHub => {
                if origin.ends_with("/api/v3") || origin.contains("api.github.com") {
                    origin
                } else {
                    format!("{origin}/api/v3")
                }
            }
            Provider::Gitee => {
                if origin.ends_with("/api/v5") {
                    origin
                } else {
                    format!("{origin}/api/v5")
                }
            }
            Provider::Gitea => {
                if origin.ends_with("/api/v1") {
                    origin
                } else {
                    format!("{origin}/api/v1")
                }
            }
            Provider::GitLab => {
                if origin.ends_with("/api/v4") {
                    origin
                } else {
                    format!("{origin}/api/v4")
                }
            }
        };
    }
    match provider {
        Provider::GitHub => "https://api.github.com".to_owned(),
        Provider::Gitee => "https://gitee.com/api/v5".to_owned(),
        Provider::Gitea => "https://codeberg.org/api/v1".to_owned(),
        Provider::GitLab => "https://gitlab.com/api/v4".to_owned(),
    }
}

/// 通过 HTTPS 访问 GitHub / Gitee / Gitea(Forgejo) / GitLab 仓库。
#[derive(Clone)]
pub struct HttpRepo {
    provider: Provider,
    api_base: String,
    token: String,
    agent: ureq::Agent,
    /// 按请求 URL 缓存 `(ETag, 上次响应 JSON)`：轮询无变更时返回 `304 Not Modified` 零正文、免限流。
    etag_cache: Arc<Mutex<HashMap<String, (String, Value)>>>,
}

impl std::fmt::Debug for HttpRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRepo")
            .field("provider", &self.provider)
            .field("api_base", &self.api_base)
            .finish_non_exhaustive()
    }
}

enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl HttpRepo {
    /// 使用平台默认地址访问。
    pub fn new(provider: Provider, token: String) -> Self {
        Self::with_base(provider, None, token)
    }

    /// 访问指定实例（支持自建 Gitea / Forgejo / GitLab / GitHub Enterprise）。
    pub fn with_base(provider: Provider, base_url: Option<&str>, token: String) -> Self {
        Self {
            provider,
            api_base: normalize_base(provider, base_url),
            token,
            agent: agent(),
            etag_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn auth<B>(&self, req: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match self.provider {
            Provider::GitHub => req
                .header("Authorization", format!("Bearer {}", self.token))
                .header("Accept", "application/vnd.github+json"),
            Provider::Gitea => req
                .header("Authorization", format!("token {}", self.token))
                .header("Accept", "application/json"),
            Provider::GitLab => req
                .header("PRIVATE-TOKEN", &self.token)
                .header("Accept", "application/json"),
            Provider::Gitee => req,
        }
    }

    fn url(&self, path: &str, query: &[(&str, &str)]) -> String {
        let mut pairs: Vec<(String, String)> = query
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        if self.provider == Provider::Gitee {
            pairs.push(("access_token".to_owned(), self.token.clone()));
        }
        if pairs.is_empty() {
            return format!("{}{path}", self.api_base);
        }
        let q: Vec<String> = pairs
            .iter()
            .map(|(k, v)| format!("{k}={}", encode(v)))
            .collect();
        format!("{}{path}?{}", self.api_base, q.join("&"))
    }

    fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value, ProviderError> {
        let (url, mut body) = match (&method, body, self.provider) {
            (Method::Delete, Some(b), Provider::Gitee) => {
                let mut pairs: Vec<(String, String)> = query
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect();
                if let Some(obj) = b.as_object() {
                    for (k, v) in obj {
                        if let Some(s) = v.as_str() {
                            pairs.push((k.clone(), s.to_owned()));
                        }
                    }
                }
                let refs: Vec<(&str, &str)> = pairs
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                (self.url(path, &refs), None)
            }
            (_, b, _) => (self.url(path, query), b),
        };
        if self.provider == Provider::Gitee
            && let Some(obj) = body.as_mut().and_then(Value::as_object_mut)
        {
            obj.insert("access_token".to_owned(), Value::String(self.token.clone()));
        }
        let json = "application/json";
        let body_str = body.as_ref().map(ToString::to_string);
        let result = run_with_retry(&self.api_base, &self.agent, |agent| match (&method, &body_str) {
            (Method::Get, _) => self.auth(agent.get(&url)).call(),
            (Method::Delete, None) => self.auth(agent.delete(&url)).call(),
            (Method::Delete, Some(b)) => self
                .auth(agent.delete(&url).force_send_body())
                .header("Content-Type", json)
                .send(b.as_str()),
            (Method::Post, Some(b)) => self
                .auth(agent.post(&url))
                .header("Content-Type", json)
                .send(b.as_str()),
            (Method::Put, Some(b)) => self
                .auth(agent.put(&url))
                .header("Content-Type", json)
                .send(b.as_str()),
            (Method::Patch, Some(b)) => self
                .auth(agent.patch(&url))
                .header("Content-Type", json)
                .send(b.as_str()),
            (Method::Post | Method::Put | Method::Patch, None) => {
                Err(ureq::Error::Other("缺少请求内容".to_owned().into()))
            }
        });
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

    /// 带 `If-None-Match` 条件缓存的只读 GET：命中 `304 Not Modified` 时零流量返回缓存且不消耗 GitHub 限流配额。
    fn call_get_cached(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, ProviderError> {
        let url = self.url(path, query);
        let cached = self
            .etag_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&url)
            .cloned();
        let mut resp = run_with_retry(&self.api_base, &self.agent, |agent| {
            let mut req = self.auth(agent.get(&url));
            if let Some((etag, _)) = &cached {
                req = req.header("If-None-Match", etag);
            }
            req.call()
        })
        .map_err(net)?;
        let status = resp.status().as_u16();
        if status == 304
            && let Some((_, value)) = cached
        {
            return Ok(value);
        }
        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let text = resp
            .body_mut()
            .with_config()
            .limit(4 * 1024 * 1024)
            .read_to_string()
            .map_err(net)?;
        if !(200..300).contains(&status) {
            self.etag_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&url);
            return Err(status_error(status, &text));
        }
        let value = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text)
                .map_err(|e| ProviderError::Service(format!("无法解析回应：{e}")))?
        };
        if let Some(tag) = etag {
            let mut cache = self
                .etag_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if cache.len() >= MAX_ETAG_ENTRIES && !cache.contains_key(&url) {
                cache.clear();
            }
            cache.insert(url, (tag, value.clone()));
        }
        Ok(value)
    }

    fn gitlab_project(&self, owner: &str, repo: &str) -> Result<String, ProviderError> {
        let (owner, repo) = (safe_path(owner)?, safe_path(repo)?);
        Ok(encode(&format!("{owner}/{repo}")))
    }

    fn gitlab_default_branch(&self, project: &str) -> Result<String, ProviderError> {
        let v = self.call(Method::Get, &format!("/projects/{project}"), &[], None)?;
        Ok(v.get("default_branch")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("main")
            .to_owned())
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

fn decode_base64_field(v: &Value) -> Result<Vec<u8>, ProviderError> {
    let b64: String = v
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    STANDARD
        .decode(b64)
        .map_err(|e| ProviderError::Service(format!("内容编码错误：{e}")))
}

impl RepoApi for HttpRepo {
    fn login(&self) -> Result<String, ProviderError> {
        let v = self.call(Method::Get, "/user", &[], None)?;
        let field = match self.provider {
            Provider::GitLab => v.get("username"),
            Provider::Gitea => v.get("login").or_else(|| v.get("username")),
            Provider::GitHub | Provider::Gitee => v.get("login"),
        };
        field
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| ProviderError::Service("回应中没有登录名".to_owned()))
    }

    fn ensure_private_repo(
        &self,
        owner: &str,
        repo: &str,
        description: &str,
    ) -> Result<bool, ProviderError> {
        if self.provider == Provider::GitLab {
            let project = self.gitlab_project(owner, repo)?;
            return match self.call(Method::Get, &format!("/projects/{project}"), &[], None) {
                Ok(_) => Ok(false),
                Err(ProviderError::NotFound) => {
                    self.call(
                        Method::Post,
                        "/projects",
                        &[],
                        Some(json!({
                            "name": safe_path(repo)?,
                            "description": description,
                            "visibility": "private",
                            "initialize_with_readme": true,
                            "issues_enabled": true,
                        })),
                    )?;
                    Ok(true)
                }
                Err(e) => Err(e),
            };
        }

        let (owner, repo) = (safe_path(owner)?, safe_path(repo)?);
        match self.call(Method::Get, &format!("/repos/{owner}/{repo}"), &[], None) {
            Ok(_) => Ok(false),
            Err(ProviderError::NotFound) => {
                self.call(
                    Method::Post,
                    "/user/repos",
                    &[],
                    Some(json!({
                        "name": repo,
                        "description": description,
                        "private": true,
                        "auto_init": true,
                        "has_issues": true,
                    })),
                )?;
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }

    fn list(&self, owner: &str, repo: &str, dir: &str) -> Result<Vec<RepoFile>, ProviderError> {
        if self.provider == Provider::GitLab {
            let project = self.gitlab_project(owner, repo)?;
            let dir = safe_path(dir)?;
            let mut out = Vec::new();
            for page in 1..=3u32 {
                let page_str = page.to_string();
                let v = match self.call_get_cached(
                    &format!("/projects/{project}/repository/tree"),
                    &[("path", dir), ("per_page", "100"), ("page", &page_str)],
                ) {
                    Err(ProviderError::NotFound) => return Ok(out),
                    other => other?,
                };
                let Some(items) = v.as_array() else {
                    break;
                };
                for i in items {
                    if i.get("type").and_then(Value::as_str) == Some("blob")
                        && let (Some(name), Some(sha)) = (
                            i.get("name").and_then(Value::as_str),
                            i.get("id").and_then(Value::as_str),
                        )
                    {
                        out.push(RepoFile {
                            name: name.to_owned(),
                            sha: sha.to_owned(),
                        });
                    }
                }
                if items.len() < 100 {
                    break;
                }
            }
            return Ok(out);
        }

        let path = format!(
            "/repos/{}/{}/contents/{}",
            safe_path(owner)?,
            safe_path(repo)?,
            safe_path(dir)?
        );
        let v = match self.call_get_cached(&path, &[]) {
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
        if self.provider == Provider::GitLab {
            let project = self.gitlab_project(owner, repo)?;
            let branch = self.gitlab_default_branch(&project)?;
            let encoded = encode(safe_path(path)?);
            let v = self.call(
                Method::Get,
                &format!("/projects/{project}/repository/files/{encoded}"),
                &[("ref", &branch)],
                None,
            )?;
            let sha = v
                .get("blob_id")
                .or_else(|| v.get("commit_id"))
                .and_then(Value::as_str)
                .ok_or_else(|| ProviderError::Service("回应中没有 blob_id".to_owned()))?
                .to_owned();
            return Ok((decode_base64_field(&v)?, sha));
        }

        let url = format!(
            "/repos/{}/{}/contents/{}",
            safe_path(owner)?,
            safe_path(repo)?,
            safe_path(path)?
        );
        let v = self.call(Method::Get, &url, &[], None)?;
        let sha = v
            .get("sha")
            .and_then(Value::as_str)
            .ok_or_else(|| ProviderError::Service("回应中没有 sha".to_owned()))?
            .to_owned();
        Ok((decode_base64_field(&v)?, sha))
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
        if self.provider == Provider::GitLab {
            let project = self.gitlab_project(owner, repo)?;
            let branch = self.gitlab_default_branch(&project)?;
            let encoded = encode(safe_path(path)?);
            let url = format!("/projects/{project}/repository/files/{encoded}");
            let body = json!({
                "branch": branch,
                "commit_message": message,
                "content": STANDARD.encode(content),
                "encoding": "base64",
            });
            let method = if sha.is_some() {
                Method::Put
            } else {
                Method::Post
            };
            return self.call(method, &url, &[], Some(body)).map(|_| ());
        }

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
        // GitHub 新建与更新都用 PUT；Gitee / Gitea 新建用 POST、更新用 PUT。
        let method = if self.provider == Provider::GitHub || sha.is_some() {
            Method::Put
        } else {
            Method::Post
        };
        self.call(method, &url, &[], Some(body)).map(|_| ())
    }

    fn delete(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        sha: &str,
        message: &str,
    ) -> Result<(), ProviderError> {
        if self.provider == Provider::GitLab {
            let project = self.gitlab_project(owner, repo)?;
            let branch = self.gitlab_default_branch(&project)?;
            let encoded = encode(safe_path(path)?);
            let url = format!("/projects/{project}/repository/files/{encoded}");
            return self
                .call(
                    Method::Delete,
                    &url,
                    &[],
                    Some(json!({ "branch": branch, "commit_message": message })),
                )
                .map(|_| ());
        }

        let url = format!(
            "/repos/{}/{}/contents/{}",
            safe_path(owner)?,
            safe_path(repo)?,
            safe_path(path)?
        );
        self.call(
            Method::Delete,
            &url,
            &[],
            Some(json!({ "message": message, "sha": sha })),
        )
        .map(|_| ())
    }

    fn list_open_issues(&self, owner: &str, repo: &str) -> Result<Vec<RepoIssue>, ProviderError> {
        if self.provider == Provider::GitLab {
            let project = self.gitlab_project(owner, repo)?;
            let v = match self.call_get_cached(
                &format!("/projects/{project}/issues"),
                &[("state", "opened"), ("per_page", "30")],
            ) {
                Err(ProviderError::NotFound) => return Ok(Vec::new()),
                other => other?,
            };
            return Ok(parse_issues(&v, true));
        }
        let path = format!("/repos/{}/{}/issues", safe_path(owner)?, safe_path(repo)?);
        let query: &[(&str, &str)] = match self.provider {
            Provider::Gitea => &[("state", "open"), ("type", "issues"), ("limit", "30")],
            _ => &[("state", "open"), ("per_page", "30")],
        };
        let v = match self.call_get_cached(&path, query) {
            Err(ProviderError::NotFound) => return Ok(Vec::new()),
            other => other?,
        };
        Ok(parse_issues(&v, false))
    }

    fn create_issue(
        &self,
        owner: &str,
        repo: &str,
        title: &str,
        body: &str,
    ) -> Result<RepoIssue, ProviderError> {
        let (v, is_gitlab) = match self.provider {
            Provider::GitLab => {
                let project = self.gitlab_project(owner, repo)?;
                let v = self.call(
                    Method::Post,
                    &format!("/projects/{project}/issues"),
                    &[],
                    Some(json!({ "title": title, "description": body })),
                )?;
                (v, true)
            }
            Provider::Gitee => {
                // Gitee API v5 创建 Issue 路径不包含 {repo}，仓库名放在请求体 repo 字段中。
                let v = self.call(
                    Method::Post,
                    &format!("/repos/{}/issues", safe_path(owner)?),
                    &[],
                    Some(json!({
                        "repo": safe_path(repo)?,
                        "title": title,
                        "body": body,
                    })),
                )?;
                (v, false)
            }
            Provider::GitHub | Provider::Gitea => {
                let v = self.call(
                    Method::Post,
                    &format!("/repos/{}/{}/issues", safe_path(owner)?, safe_path(repo)?),
                    &[],
                    Some(json!({ "title": title, "body": body })),
                )?;
                (v, false)
            }
        };
        parse_single_issue(&v, is_gitlab)
            .ok_or_else(|| ProviderError::Service("创建 Issue 的回应中缺少编号".to_owned()))
    }

    fn close_issue(&self, owner: &str, repo: &str, number: &str) -> Result<(), ProviderError> {
        let number = safe_issue_number(number)?;
        match self.provider {
            Provider::GitLab => {
                let project = self.gitlab_project(owner, repo)?;
                self.call(
                    Method::Put,
                    &format!("/projects/{project}/issues/{number}"),
                    &[],
                    Some(json!({ "state_event": "close" })),
                )
                .map(|_| ())
            }
            Provider::Gitee => self
                .call(
                    Method::Patch,
                    &format!("/repos/{}/issues/{number}", safe_path(owner)?),
                    &[],
                    Some(json!({ "repo": safe_path(repo)?, "state": "closed" })),
                )
                .map(|_| ()),
            Provider::GitHub | Provider::Gitea => self
                .call(
                    Method::Patch,
                    &format!(
                        "/repos/{}/{}/issues/{number}",
                        safe_path(owner)?,
                        safe_path(repo)?
                    ),
                    &[],
                    Some(json!({ "state": "closed" })),
                )
                .map(|_| ()),
        }
    }

    fn list_issue_comments(
        &self,
        owner: &str,
        repo: &str,
        number: &str,
        page: usize,
    ) -> Result<Vec<RepoComment>, ProviderError> {
        let number = safe_issue_number(number)?;
        let page_str = page.max(1).to_string();
        let (v, is_gitlab) = match self.provider {
            Provider::GitLab => {
                let project = self.gitlab_project(owner, repo)?;
                let v = self.call_get_cached(
                    &format!("/projects/{project}/issues/{number}/notes"),
                    &[
                        ("sort", "asc"),
                        ("order_by", "created_at"),
                        ("per_page", "100"),
                        ("page", &page_str),
                    ],
                )?;
                (v, true)
            }
            Provider::Gitea => {
                let v = self.call_get_cached(
                    &format!(
                        "/repos/{}/{}/issues/{number}/comments",
                        safe_path(owner)?,
                        safe_path(repo)?
                    ),
                    &[("limit", "100"), ("page", &page_str)],
                )?;
                (v, false)
            }
            Provider::GitHub | Provider::Gitee => {
                let v = self.call_get_cached(
                    &format!(
                        "/repos/{}/{}/issues/{number}/comments",
                        safe_path(owner)?,
                        safe_path(repo)?
                    ),
                    &[("per_page", "100"), ("page", &page_str)],
                )?;
                (v, false)
            }
        };
        Ok(parse_comments(&v, is_gitlab))
    }

    fn create_issue_comment(
        &self,
        owner: &str,
        repo: &str,
        number: &str,
        body: &str,
    ) -> Result<RepoComment, ProviderError> {
        let number = safe_issue_number(number)?;
        let v = match self.provider {
            Provider::GitLab => {
                let project = self.gitlab_project(owner, repo)?;
                self.call(
                    Method::Post,
                    &format!("/projects/{project}/issues/{number}/notes"),
                    &[],
                    Some(json!({ "body": body })),
                )?
            }
            Provider::GitHub | Provider::Gitee | Provider::Gitea => self.call(
                Method::Post,
                &format!(
                    "/repos/{}/{}/issues/{number}/comments",
                    safe_path(owner)?,
                    safe_path(repo)?
                ),
                &[],
                Some(json!({ "body": body })),
            )?,
        };
        Ok(RepoComment {
            id: v.get("id").and_then(id_to_string).unwrap_or_default(),
            body: v
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or(body)
                .to_owned(),
        })
    }
}

fn parse_single_issue(v: &Value, is_gitlab: bool) -> Option<RepoIssue> {
    if !is_gitlab && v.get("pull_request").is_some_and(|p| !p.is_null()) {
        return None;
    }
    let number = if is_gitlab {
        v.get("iid").and_then(id_to_string)?
    } else {
        v.get("number").and_then(id_to_string)?
    };
    let title = v
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let body = if is_gitlab {
        v.get("description")
    } else {
        v.get("body")
    }
    .and_then(Value::as_str)
    .unwrap_or("")
    .to_owned();
    Some(RepoIssue {
        number,
        title,
        body,
    })
}

fn parse_issues(v: &Value, is_gitlab: bool) -> Vec<RepoIssue> {
    v.as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|i| parse_single_issue(i, is_gitlab))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_comments(v: &Value, is_gitlab: bool) -> Vec<RepoComment> {
    v.as_array()
        .map(|items| {
            items
                .iter()
                .filter(|i| !(is_gitlab && i.get("system").and_then(Value::as_bool) == Some(true)))
                .filter_map(|i| {
                    Some(RepoComment {
                        id: i.get("id").and_then(id_to_string)?,
                        body: i.get("body")?.as_str()?.to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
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
    fn provider_urls_and_custom_bases() {
        let r = HttpRepo::new(Provider::Gitee, "t+k/1".to_owned());
        assert_eq!(
            r.url("/user", &[]),
            "https://gitee.com/api/v5/user?access_token=t%2Bk%2F1"
        );
        let g = HttpRepo::new(Provider::GitHub, "secret".to_owned());
        assert_eq!(g.url("/user", &[]), "https://api.github.com/user");
        assert!(!format!("{g:?}").contains("secret"), "调试输出不应包含令牌");

        let gitea = HttpRepo::with_base(
            Provider::Gitea,
            Some("git.corp.internal/"),
            "gitea-secret".to_owned(),
        );
        assert_eq!(gitea.url("/user", &[]), "https://git.corp.internal/api/v1/user");
        assert!(!format!("{gitea:?}").contains("gitea-secret"));

        let gl = HttpRepo::with_base(
            Provider::GitLab,
            Some("https://gitlab.corp.local"),
            "gl-secret".to_owned(),
        );
        assert_eq!(
            gl.url("/projects/alice%2Frustflows-account/repository/tree", &[("path", "devices")]),
            "https://gitlab.corp.local/api/v4/projects/alice%2Frustflows-account/repository/tree?path=devices"
        );
        assert_eq!(
            gl.gitlab_project("alice", "rustflows-account").unwrap(),
            "alice%2Frustflows-account"
        );
    }

    #[test]
    fn status_mapping() {
        assert_eq!(status_error(401, "{}"), ProviderError::Unauthorized);
        assert_eq!(status_error(404, "{}"), ProviderError::NotFound);
        assert_eq!(status_error(409, "{}"), ProviderError::Conflict);
        assert!(
            matches!(status_error(403, r#"{"message":"forbidden"}"#), ProviderError::Forbidden(m) if m == "forbidden")
        );
        assert!(matches!(
            status_error(429, r#"{"message":"too many"}"#),
            ProviderError::RateLimited(_)
        ));
        assert!(matches!(
            status_error(403, r#"{"message":"API rate limit exceeded"}"#),
            ProviderError::RateLimited(_)
        ));
    }

    #[test]
    fn issue_and_comment_parsing_across_providers() {
        let gh = json!([
            { "number": 42, "title": "rf-i1:desktop:a:b:c", "body": "RFI1 OFFER" },
            { "number": 43, "title": "PR", "body": "skip", "pull_request": { "url": "..." } }
        ]);
        let issues = parse_issues(&gh, false);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].number, "42");

        // Gitee 使用字母数字字符串编号。
        let gitee = json!([{ "number": "I9ABC1", "title": "t", "body": "b" }]);
        assert_eq!(parse_issues(&gitee, false)[0].number, "I9ABC1");

        // GitLab 使用 iid / description，并过滤 system 备注。
        let gl = json!([{ "iid": 7, "title": "t", "description": "desc" }]);
        let gl_issues = parse_issues(&gl, true);
        assert_eq!(gl_issues[0].number, "7");
        assert_eq!(gl_issues[0].body, "desc");

        let gl_notes = json!([
            { "id": 1, "body": "closed", "system": true },
            { "id": 2, "body": "RFI1 C 0 AAAA", "system": false }
        ]);
        let notes = parse_comments(&gl_notes, true);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].id, "2");
        assert!(safe_issue_number("I9ABC1").is_ok());
        assert!(safe_issue_number("../1").is_err());
    }

    #[test]
    fn etag_304_reuses_cached_issues_without_body() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock http");
        let addr = listener.local_addr().expect("local addr");
        let server = std::thread::spawn(move || {
            for round in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).expect("read req");
                let req = String::from_utf8_lossy(&buf[..n]);
                if round == 0 {
                    let body = r#"[{"number":7,"title":"rf-i1:kvm:a:b:c","body":"RFI1 OFFER"}]"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v1-tag\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(resp.as_bytes()).expect("write 200");
                } else {
                    assert!(
                        req.to_ascii_lowercase().contains("if-none-match: \"v1-tag\""),
                        "二次轮询应携带 If-None-Match：{req}"
                    );
                    let resp = "HTTP/1.1 304 Not Modified\r\nETag: \"v1-tag\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    stream.write_all(resp.as_bytes()).expect("write 304");
                }
            }
        });

        let mut repo = HttpRepo::with_base(
            Provider::Gitea,
            Some(&format!("http://{addr}")),
            "tok".to_owned(),
        );
        // 测试环境可能配置了系统代理，对本机回环 mock 禁用代理避免误走外部代理。
        repo.agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();

        let first = repo.list_open_issues("alice", "rustflows-account").expect("first");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].number, "7");

        let second = repo.list_open_issues("alice", "rustflows-account").expect("second 304");
        assert_eq!(second, first);
        server.join().expect("join server");
    }

    #[test]
    fn transient_eof_from_proxy_is_retried_transparently() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            // 第一次连接直接关闭（模拟代理空闲断链导致的 UnexpectedEof），第二次正常响应 200。
            let (first, _) = listener.accept().expect("accept 1");
            drop(first);

            let (mut second, _) = listener.accept().expect("accept 2");
            let mut buf = [0u8; 4096];
            let _ = second.read(&mut buf);
            let body = r#"[{"number":9,"title":"ok","body":"recovered"}]"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            second.write_all(resp.as_bytes()).expect("write 200");
        });

        let mut repo = HttpRepo::with_base(
            Provider::Gitea,
            Some(&format!("http://{addr}")),
            "tok".to_owned(),
        );
        repo.agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();

        let issues = repo
            .list_open_issues("alice", "rustflows-account")
            .expect("遇到首次 EOF 后应自动重试并成功");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].number, "9");
        server.join().expect("join server");
    }
}
