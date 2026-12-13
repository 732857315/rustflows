//! GitHub REST v3、Gitee API v5、Gitea/Forgejo API v1 与 GitLab API v4 仓库内容接口。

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
        403 => ProviderError::Forbidden(message_of(body)),
        404 => ProviderError::NotFound,
        409 | 422 if body.contains("sha") || body.contains("already exists") => {
            ProviderError::Conflict
        }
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
pub struct HttpRepo {
    provider: Provider,
    api_base: String,
    token: String,
    agent: ureq::Agent,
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
            let v = match self.call(
                Method::Get,
                &format!("/projects/{project}/repository/tree"),
                &[("path", dir), ("per_page", "100")],
                None,
            ) {
                Err(ProviderError::NotFound) => return Ok(Vec::new()),
                other => other?,
            };
            return Ok(v
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter(|i| i.get("type").and_then(Value::as_str) == Some("blob"))
                        .filter_map(|i| {
                            Some(RepoFile {
                                name: i.get("name")?.as_str()?.to_owned(),
                                sha: i.get("id")?.as_str()?.to_owned(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default());
        }

        let path = format!(
            "/repos/{}/{}/contents/{}",
            safe_path(owner)?,
            safe_path(repo)?,
            safe_path(dir)?
        );
        let v = match self.call(Method::Get, &path, &[], None) {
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
            matches!(status_error(403, r#"{"message":"rate"}"#), ProviderError::Forbidden(m) if m == "rate")
        );
    }
}
