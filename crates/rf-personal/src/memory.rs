//! 内存中的代码托管平台，供测试和演示使用：令牌 `"alice"` 属于账号 alice，其他令牌无效。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use rf_git_provider::{ProviderError, RepoApi, RepoFile};

/// 路径 → (内容, sha)。
pub type Files = Arc<Mutex<BTreeMap<String, (Vec<u8>, String)>>>;

/// 内存中的仓库。令牌 "alice" 属于账号 alice。
#[derive(Debug, Clone, Default)]
pub struct MemoryHub {
    /// 全部文件。
    pub files: Files,
    /// 已创建的仓库。
    pub repos: Arc<Mutex<Vec<String>>>,
    /// 写入次数。
    pub writes: Arc<AtomicU32>,
    counter: Arc<AtomicU32>,
}

impl MemoryHub {
    /// 用令牌访问这个平台。
    pub fn repo(&self, token: String) -> Box<dyn RepoApi> {
        Box::new(MemoryRepo {
            hub: self.clone(),
            token,
        })
    }
}

/// 用某个令牌访问 [`MemoryHub`]。
#[derive(Debug)]
pub struct MemoryRepo {
    /// 平台。
    pub hub: MemoryHub,
    /// 令牌。
    pub token: String,
}

impl MemoryRepo {
    fn key(owner: &str, repo: &str, path: &str) -> String {
        format!("{owner}/{repo}/{path}")
    }
}

impl RepoApi for MemoryRepo {
    fn login(&self) -> Result<String, ProviderError> {
        match self.token.as_str() {
            "alice" => Ok("alice".to_owned()),
            _ => Err(ProviderError::Unauthorized),
        }
    }

    fn ensure_private_repo(
        &self,
        owner: &str,
        repo: &str,
        _d: &str,
    ) -> Result<bool, ProviderError> {
        self.login()?;
        let mut repos = self
            .hub
            .repos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let name = format!("{owner}/{repo}");
        if repos.contains(&name) {
            Ok(false)
        } else {
            repos.push(name);
            Ok(true)
        }
    }

    fn list(&self, owner: &str, repo: &str, dir: &str) -> Result<Vec<RepoFile>, ProviderError> {
        self.login()?;
        let prefix = Self::key(owner, repo, &format!("{dir}/"));
        Ok(self
            .hub
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|(k, (_, sha))| {
                k.strip_prefix(&prefix).map(|name| RepoFile {
                    name: name.to_owned(),
                    sha: sha.clone(),
                })
            })
            .collect())
    }

    fn read(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
    ) -> Result<(Vec<u8>, String), ProviderError> {
        self.login()?;
        self.hub
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&Self::key(owner, repo, path))
            .cloned()
            .ok_or(ProviderError::NotFound)
    }

    fn write(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        content: &[u8],
        sha: Option<&str>,
        _m: &str,
    ) -> Result<(), ProviderError> {
        self.login()?;
        let mut files = self
            .hub
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = Self::key(owner, repo, path);
        if files.get(&key).map(|(_, s)| s.as_str()) != sha {
            return Err(ProviderError::Conflict);
        }
        let n = self.hub.counter.fetch_add(1, Ordering::SeqCst);
        files.insert(key, (content.to_vec(), format!("sha{n}")));
        self.hub.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn delete(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        sha: &str,
        _m: &str,
    ) -> Result<(), ProviderError> {
        self.login()?;
        let mut files = self
            .hub
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = Self::key(owner, repo, path);
        if files.get(&key).map(|(_, s)| s.as_str()) != Some(sha) {
            return Err(ProviderError::Conflict);
        }
        files.remove(&key);
        Ok(())
    }
}
