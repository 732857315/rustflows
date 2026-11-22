//! GitHub / Gitee 适配器（README §8.2：提供商 API 差异由独立适配器处理）。
//!
//! - [`discover_token`]：使用本机已经登录的 GitHub/Gitee（`gh` 命令行或 git 凭据管理器），
//!   用户不需要在 RustFlows 里再登录一次。令牌每次现取，本 crate 不保存；
//! - [`HttpRepo`]：通过仓库内容接口读写私有仓库中的文件（带 sha 的乐观并发）；
//! - [`github_device_start`] / [`github_device_poll`]：没有 git 的设备（手机、头显）
//!   通过浏览器授权登录 GitHub，需要构建时配置 OAuth 应用。
//!
//! 只访问一个私有仓库，不读写其他仓库。

mod credential;
mod device_flow;
mod http;

pub use credential::{discover_token, parse_credential_output};
pub use device_flow::{
    DeviceCode, DevicePoll, GITHUB_CLIENT_ID, github_device_poll, github_device_start,
};
pub use http::HttpRepo;

/// 代码托管平台。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Provider {
    /// github.com
    GitHub,
    /// gitee.com
    Gitee,
}

impl Provider {
    /// 全部平台。
    pub const ALL: [Provider; 2] = [Provider::GitHub, Provider::Gitee];

    /// 显示名称。
    pub fn label(self) -> &'static str {
        match self {
            Provider::GitHub => "GitHub",
            Provider::Gitee => "Gitee",
        }
    }

    /// 保存用的标识。
    pub fn key(self) -> &'static str {
        match self {
            Provider::GitHub => "github",
            Provider::Gitee => "gitee",
        }
    }

    /// 由保存的标识解析。
    pub fn from_key(key: &str) -> Option<Self> {
        Provider::ALL.into_iter().find(|p| p.key() == key)
    }

    /// git 使用的主机名。
    pub fn host(self) -> &'static str {
        match self {
            Provider::GitHub => "github.com",
            Provider::Gitee => "gitee.com",
        }
    }

    /// 手动创建令牌的说明。
    pub fn token_hint(self) -> &'static str {
        match self {
            Provider::GitHub => {
                "GitHub → Settings → Developer settings → Personal access tokens，勾选 repo 权限"
            }
            Provider::Gitee => "Gitee → 设置 → 私人令牌，勾选 projects 权限",
        }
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
    /// 权限不足或请求过于频繁。
    #[error("没有权限：{0}")]
    Forbidden(String),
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
}
