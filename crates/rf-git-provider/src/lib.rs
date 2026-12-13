//! 代码托管平台适配器（GitHub / Gitee / GitLab / 自建 Gitea & Forgejo）。
//!
//! - [`discover_token`] / [`discover_token_for_host`]：复用本机已有的 `gh`、`glab` 或
//!   `git credential fill` 登录，用户不需要重复登录；
//! - [`HttpRepo`]：通过仓库内容 REST 接口读写私有仓库 `rustflows-account` 中的文件；
//! - [`github_device_start`] / [`github_device_poll`]：无 git 设备通过浏览器授权登录 GitHub。
//!
//! 只访问账号下的单个私有设备目录仓库，不读写其他仓库。

mod credential;
mod device_flow;
mod http;

pub use credential::{discover_token, discover_token_for_host, parse_credential_output};
pub use device_flow::{
    DeviceCode, DevicePoll, GITHUB_CLIENT_ID, github_client_id, github_device_poll,
    github_device_start, open_browser,
};
pub use http::HttpRepo;

/// 代码托管平台类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Provider {
    /// GitHub（含 GitHub Enterprise）。
    GitHub,
    /// Gitee（码云）。
    Gitee,
    /// GitLab（gitlab.com 或自建 GitLab）。
    GitLab,
    /// Gitea / Forgejo（含 Codeberg 与自建实例）。
    Gitea,
}

impl Provider {
    /// 支持自动发现本机 git 登录的公共平台。
    pub const ALL: [Provider; 3] = [Provider::GitHub, Provider::Gitee, Provider::GitLab];

    /// 全部平台类型（含自建 Gitea/Forgejo）。
    pub const ALL_KINDS: [Provider; 4] = [
        Provider::GitHub,
        Provider::Gitee,
        Provider::GitLab,
        Provider::Gitea,
    ];

    /// 显示名称。
    pub fn label(self) -> &'static str {
        match self {
            Provider::GitHub => "GitHub",
            Provider::Gitee => "Gitee",
            Provider::GitLab => "GitLab",
            Provider::Gitea => "Gitea / Forgejo",
        }
    }

    /// 保存用的标识。
    pub fn key(self) -> &'static str {
        match self {
            Provider::GitHub => "github",
            Provider::Gitee => "gitee",
            Provider::GitLab => "gitlab",
            Provider::Gitea => "gitea",
        }
    }

    /// 由保存的标识解析。
    pub fn from_key(key: &str) -> Option<Self> {
        Provider::ALL_KINDS.into_iter().find(|p| p.key() == key)
    }

    /// 默认主机名。
    pub fn host(self) -> &'static str {
        match self {
            Provider::GitHub => "github.com",
            Provider::Gitee => "gitee.com",
            Provider::GitLab => "gitlab.com",
            Provider::Gitea => "codeberg.org",
        }
    }

    /// 手动创建令牌的说明。
    pub fn token_hint(self) -> &'static str {
        match self {
            Provider::GitHub => {
                "GitHub → Settings → Developer settings → Personal access tokens，勾选 repo 权限"
            }
            Provider::Gitee => "Gitee → 设置 → 私人令牌，勾选 projects 与 issues 权限",
            Provider::GitLab => "GitLab → Preferences → Access Tokens，勾选 api 权限",
            Provider::Gitea => "Gitea/Forgejo → 设置 → 应用 → 生成新令牌，勾选 repository 读写权限",
        }
    }

    /// 打开浏览器一键直达该平台的令牌生成页面（支持预填名称与权限的平台会自动预填）。
    pub fn token_create_url(self, custom_base: Option<&str>) -> String {
        let origin = custom_base
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|raw| {
                let t = raw.trim_end_matches('/');
                if t.starts_with("https://") || t.starts_with("http://") {
                    t.to_owned()
                } else {
                    format!("https://{t}")
                }
            });
        match self {
            Provider::GitHub => {
                let base = origin.unwrap_or_else(|| "https://github.com".to_owned());
                format!("{base}/settings/tokens/new?description=RustFlows&scopes=repo")
            }
            Provider::Gitee => {
                let base = origin.unwrap_or_else(|| "https://gitee.com".to_owned());
                format!("{base}/profile/personal_access_tokens/new")
            }
            Provider::GitLab => {
                let base = origin.unwrap_or_else(|| "https://gitlab.com".to_owned());
                format!("{base}/-/user_settings/personal_access_tokens?name=RustFlows&scopes=api")
            }
            Provider::Gitea => {
                let base = origin.unwrap_or_else(|| "https://codeberg.org".to_owned());
                format!("{base}/user/settings/applications")
            }
        }
    }

    /// 浏览器引导登录时的简洁一步操作指引。
    pub fn token_scope_guide(self) -> &'static str {
        match self {
            Provider::GitHub => {
                "网页已自动预填名称和 repo 权限：拉到底部点「Generate token」并复制，然后点下方「从剪贴板一键登录」"
            }
            Provider::Gitee => {
                "在网页勾选 projects 与 issues 权限、输入密码提交并复制私人令牌，然后点下方「从剪贴板一键登录」"
            }
            Provider::GitLab => {
                "网页已自动预填名称和 api 权限：点击「Create personal access token」并复制，然后点下方「从剪贴板一键登录」"
            }
            Provider::Gitea => {
                "在网页输入令牌名称、勾选 repository 读写权限并生成复制，然后点下方「从剪贴板一键登录」"
            }
        }
    }
}

/// 根据个人访问令牌前缀自动识别所属 Git 平台（无法唯一识别时返回 `None`）。
pub fn detect_provider_from_token(token: &str) -> Option<Provider> {
    let t = token.trim();
    if t.starts_with("ghp_")
        || t.starts_with("github_pat_")
        || t.starts_with("gho_")
        || t.starts_with("ghu_")
        || t.starts_with("ghs_")
    {
        Some(Provider::GitHub)
    } else if t.starts_with("glpat-") {
        Some(Provider::GitLab)
    } else {
        None
    }
}

/// 访问失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderError {
    /// 网络不可达。
    #[error("网络错误：{0}")]
    Network(String),
    /// 令牌无效或已过期。
    #[error("登录已失效")]
    Unauthorized,
    /// 权限不足或请求被拒绝。
    #[error("没有权限：{0}")]
    Forbidden(String),
    /// 触发平台接口限流，需要稍后重试。
    #[error("请求过于频繁：{0}")]
    RateLimited(String),
    /// 不存在。
    #[error("不存在")]
    NotFound,
    /// 文件已被其他设备修改（sha 不符）。
    #[error("内容已被修改")]
    Conflict,
    /// 服务返回了其他错误。
    #[error("{0}")]
    Service(String),
}

/// 目录中的一个文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoFile {
    /// 文件名。
    pub name: String,
    /// 内容的版本标识。
    pub sha: String,
}

/// 仓库中的一个 Issue（用于 P2P 打洞信令与 Git 密文通道兜底）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoIssue {
    /// Issue 编号（GitHub / Gitea / GitLab 为数字字符串，Gitee 为字符串编号）。
    pub number: String,
    /// 标题。
    pub title: String,
    /// 正文。
    pub body: String,
}

/// Issue 下的一条评论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoComment {
    /// 评论唯一标识。
    pub id: String,
    /// 评论正文。
    pub body: String,
}

/// 仓库读写接口（便于测试替换）。所有路径相对仓库根目录，使用 `/` 分隔。
pub trait RepoApi: Send {
    /// 令牌所属账号的登录名。
    fn login(&self) -> Result<String, ProviderError>;
    /// 确保 `owner/repo` 存在；不存在时创建为私有仓库。返回是否新建。
    fn ensure_private_repo(
        &self,
        owner: &str,
        repo: &str,
        description: &str,
    ) -> Result<bool, ProviderError>;
    /// 列出目录中的文件；目录不存在时返回空列表。
    fn list(&self, owner: &str, repo: &str, dir: &str) -> Result<Vec<RepoFile>, ProviderError>;
    /// 读取文件内容与版本标识。
    fn read(&self, owner: &str, repo: &str, path: &str)
    -> Result<(Vec<u8>, String), ProviderError>;
    /// 写入文件。`sha` 为当前版本（新建时为 None）；版本不符时返回 [`ProviderError::Conflict`]。
    fn write(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        content: &[u8],
        sha: Option<&str>,
        message: &str,
    ) -> Result<(), ProviderError>;
    /// 删除文件。
    fn delete(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        sha: &str,
        message: &str,
    ) -> Result<(), ProviderError>;
    /// 列出仓库中处于开启状态的 Issue（按时间返回最近一批）。
    fn list_open_issues(&self, owner: &str, repo: &str) -> Result<Vec<RepoIssue>, ProviderError>;
    /// 创建一个新 Issue。
    fn create_issue(
        &self,
        owner: &str,
        repo: &str,
        title: &str,
        body: &str,
    ) -> Result<RepoIssue, ProviderError>;
    /// 关闭指定 Issue。
    fn close_issue(&self, owner: &str, repo: &str, number: &str) -> Result<(), ProviderError>;
    /// 按页（1-based，每页最多 100 条，按时间正序）列出 Issue 评论。
    fn list_issue_comments(
        &self,
        owner: &str,
        repo: &str,
        number: &str,
        page: usize,
    ) -> Result<Vec<RepoComment>, ProviderError>;
    /// 在指定 Issue 下发表一条评论。
    fn create_issue_comment(
        &self,
        owner: &str,
        repo: &str,
        number: &str,
        body: &str,
    ) -> Result<RepoComment, ProviderError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_urls_and_token_prefix_detection() {
        assert_eq!(
            Provider::GitHub.token_create_url(None),
            "https://github.com/settings/tokens/new?description=RustFlows&scopes=repo"
        );
        assert_eq!(
            Provider::Gitee.token_create_url(None),
            "https://gitee.com/profile/personal_access_tokens/new"
        );
        assert_eq!(
            Provider::GitLab.token_create_url(None),
            "https://gitlab.com/-/user_settings/personal_access_tokens?name=RustFlows&scopes=api"
        );
        assert_eq!(
            Provider::Gitea.token_create_url(None),
            "https://codeberg.org/user/settings/applications"
        );
        assert_eq!(
            Provider::Gitea.token_create_url(Some("git.corp.local/")),
            "https://git.corp.local/user/settings/applications"
        );
        assert_eq!(
            Provider::GitLab.token_create_url(Some("https://gl.corp.local/")),
            "https://gl.corp.local/-/user_settings/personal_access_tokens?name=RustFlows&scopes=api"
        );
        assert_eq!(
            detect_provider_from_token("ghp_1234567890"),
            Some(Provider::GitHub)
        );
        assert_eq!(
            detect_provider_from_token("github_pat_abcdef"),
            Some(Provider::GitHub)
        );
        assert_eq!(
            detect_provider_from_token("glpat-xyz123"),
            Some(Provider::GitLab)
        );
        assert_eq!(detect_provider_from_token("generic_token"), None);
    }
}
