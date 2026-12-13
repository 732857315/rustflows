//! 内存中的代码托管平台，供测试和演示使用：
//! 令牌 `"alice"` 属于账号 alice，`"bob"` 属于账号 bob（可用于测试跨账号共享仓库互联），其他令牌无效。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use rf_git_provider::{ProviderError, RepoApi, RepoComment, RepoFile, RepoIssue};

/// 路径 → (内容, sha)。
pub type Files = Arc<Mutex<BTreeMap<String, (Vec<u8>, String)>>>;

#[derive(Debug, Clone)]
struct StoredIssue {
    number: String,
    title: String,
    body: String,
    open: bool,
    comments: Vec<RepoComment>,
}

/// 内存中的仓库（含文件、Issue 与评论）。
#[derive(Debug, Clone, Default)]
pub struct MemoryHub {
    /// 全部文件。
    pub files: Files,
    /// 已创建的仓库。
    pub repos: Arc<Mutex<Vec<String>>>,
    /// 仓库 → Issue 列表。
    issues: Arc<Mutex<BTreeMap<String, Vec<StoredIssue>>>>,
    /// 写入次数。
    pub writes: Arc<AtomicU32>,
    /// 模拟平台整体宕机或被阻断（为 true 时所有接口返回网络错误）。
    pub down: Arc<AtomicBool>,
    counter: Arc<AtomicU32>,
}

impl MemoryHub {
    /// 切换平台宕机状态（测试多账号/多平台故障自动切换用）。
    pub fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    /// 用令牌访问这个平台。
    pub fn repo(&self, token: String) -> Box<dyn RepoApi> {
        Box::new(MemoryRepo {
            hub: self.clone(),
            token,
        })
    }

    /// 统计某个仓库当前仍处于开启状态的 Issue 数（用于测试验证会话结束后自动关闭）。
    pub fn open_issue_count(&self, owner: &str, repo: &str) -> usize {
        let key = format!("{owner}/{repo}");
        self.issues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .map(|list| list.iter().filter(|i| i.open).count())
            .unwrap_or(0)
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

    fn repo_key(owner: &str, repo: &str) -> String {
        format!("{owner}/{repo}")
    }
}

impl RepoApi for MemoryRepo {
    fn login(&self) -> Result<String, ProviderError> {
        if self.hub.down.load(Ordering::SeqCst) {
            return Err(ProviderError::Network("模拟平台不可达".to_owned()));
        }
        match self.token.as_str() {
            "alice" | "bob" | "alice2" | "backup" | "charlie" => Ok(self.token.clone()),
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
        let name = Self::repo_key(owner, repo);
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

    fn list_open_issues(&self, owner: &str, repo: &str) -> Result<Vec<RepoIssue>, ProviderError> {
        self.login()?;
        let key = Self::repo_key(owner, repo);
        Ok(self
            .hub
            .issues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .map(|list| {
                list.iter()
                    .filter(|i| i.open)
                    .map(|i| RepoIssue {
                        number: i.number.clone(),
                        title: i.title.clone(),
                        body: i.body.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    fn create_issue(
        &self,
        owner: &str,
        repo: &str,
        title: &str,
        body: &str,
    ) -> Result<RepoIssue, ProviderError> {
        self.login()?;
        let key = Self::repo_key(owner, repo);
        let num = self.hub.counter.fetch_add(1, Ordering::SeqCst) + 1;
        let issue = StoredIssue {
            number: num.to_string(),
            title: title.to_owned(),
            body: body.to_owned(),
            open: true,
            comments: Vec::new(),
        };
        let out = RepoIssue {
            number: issue.number.clone(),
            title: issue.title.clone(),
            body: issue.body.clone(),
        };
        self.hub
            .issues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key)
            .or_default()
            .push(issue);
        Ok(out)
    }

    fn close_issue(&self, owner: &str, repo: &str, number: &str) -> Result<(), ProviderError> {
        self.login()?;
        let key = Self::repo_key(owner, repo);
        let mut issues = self
            .hub
            .issues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let list = issues.get_mut(&key).ok_or(ProviderError::NotFound)?;
        let item = list
            .iter_mut()
            .find(|i| i.number == number)
            .ok_or(ProviderError::NotFound)?;
        item.open = false;
        Ok(())
    }

    fn list_issue_comments(
        &self,
        owner: &str,
        repo: &str,
        number: &str,
        page: usize,
    ) -> Result<Vec<RepoComment>, ProviderError> {
        self.login()?;
        let key = Self::repo_key(owner, repo);
        let issues = self
            .hub
            .issues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let list = issues.get(&key).ok_or(ProviderError::NotFound)?;
        let item = list
            .iter()
            .find(|i| i.number == number)
            .ok_or(ProviderError::NotFound)?;
        let start = page.saturating_sub(1) * 100;
        if start >= item.comments.len() {
            return Ok(Vec::new());
        }
        let end = (start + 100).min(item.comments.len());
        Ok(item.comments[start..end].to_vec())
    }

    fn create_issue_comment(
        &self,
        owner: &str,
        repo: &str,
        number: &str,
        body: &str,
    ) -> Result<RepoComment, ProviderError> {
        self.login()?;
        let key = Self::repo_key(owner, repo);
        let id = self.hub.counter.fetch_add(1, Ordering::SeqCst) + 1;
        let comment = RepoComment {
            id: id.to_string(),
            body: body.to_owned(),
        };
        let mut issues = self
            .hub
            .issues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let list = issues.get_mut(&key).ok_or(ProviderError::NotFound)?;
        let item = list
            .iter_mut()
            .find(|i| i.number == number)
            .ok_or(ProviderError::NotFound)?;
        item.comments.push(comment.clone());
        Ok(comment)
    }
}
