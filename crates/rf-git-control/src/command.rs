use std::fmt;

use crate::repository::{BranchName, HostName, RepositoryRefError};
use crate::sensitive::contains_sensitive_marker;

const MAX_PATH_BYTES: usize = 1024;
const MAX_COMMIT_MESSAGE_BYTES: usize = 2000;
const MAX_REMOTE_NAME_BYTES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SafeRemoteUrlError {
    #[error("remote URL must use https")]
    InvalidScheme,
    #[error("remote URL must not contain credentials, queries, fragments, or escapes")]
    ForbiddenContent,
    #[error("remote URL authority is invalid")]
    InvalidAuthority,
    #[error("remote URL port is invalid")]
    InvalidPort,
    #[error("remote URL host is invalid: {0}")]
    InvalidHost(#[from] RepositoryRefError),
    #[error("remote URL contains a sensitive credential marker")]
    Sensitive,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SafeRemoteUrl(String);

impl SafeRemoteUrl {
    pub fn parse(text: &str) -> Result<Self, SafeRemoteUrlError> {
        if contains_sensitive_marker(text) {
            return Err(SafeRemoteUrlError::Sensitive);
        }
        if !text.starts_with("https://") {
            return Err(SafeRemoteUrlError::InvalidScheme);
        }
        if text
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control() || byte == b'\\')
        {
            return Err(SafeRemoteUrlError::ForbiddenContent);
        }
        if text.contains('@') || text.contains('?') || text.contains('#') {
            return Err(SafeRemoteUrlError::ForbiddenContent);
        }
        let rest = &text["https://".len()..];
        let (authority, _path) = rest.split_once('/').unwrap_or((rest, ""));
        if authority.is_empty() || authority.starts_with('[') {
            return Err(SafeRemoteUrlError::InvalidAuthority);
        }
        let (host, _port) = match authority.split_once(':') {
            Some((host, port)) => {
                if host.is_empty() || port.is_empty() || port.contains(':') {
                    return Err(SafeRemoteUrlError::InvalidAuthority);
                }
                if !port.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(SafeRemoteUrlError::InvalidPort);
                }
                let port: u32 = port.parse().map_err(|_| SafeRemoteUrlError::InvalidPort)?;
                if !(1..=65535).contains(&port) {
                    return Err(SafeRemoteUrlError::InvalidPort);
                }
                (host, Some(port))
            }
            None => (authority, None),
        };
        HostName::parse(host)?;
        Ok(SafeRemoteUrl(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SafeRemoteUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidCommitMessage {
    #[error("commit message must not be empty")]
    Empty,
    #[error("commit message exceeds {MAX_COMMIT_MESSAGE_BYTES} bytes")]
    TooLong,
    #[error("commit message contains a disallowed control character")]
    ControlCharacter,
    #[error("commit message contains a sensitive credential marker")]
    Sensitive,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommitMessage(String);

impl CommitMessage {
    pub fn new(message: impl Into<String>) -> Result<Self, InvalidCommitMessage> {
        let message = message.into();
        if message.trim().is_empty() {
            return Err(InvalidCommitMessage::Empty);
        }
        if message.len() > MAX_COMMIT_MESSAGE_BYTES {
            return Err(InvalidCommitMessage::TooLong);
        }
        if message
            .chars()
            .any(|character| character.is_control() && character != '\n')
        {
            return Err(InvalidCommitMessage::ControlCharacter);
        }
        if contains_sensitive_marker(&message) {
            return Err(InvalidCommitMessage::Sensitive);
        }
        Ok(CommitMessage(message))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CommitMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidRemoteName {
    #[error("remote name must be 1 to {MAX_REMOTE_NAME_BYTES} lowercase ASCII characters")]
    Bounded,
    #[error("remote name contains a disallowed character or sequence")]
    Invalid,
    #[error("remote name contains a sensitive credential marker")]
    Sensitive,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RemoteName(String);

impl RemoteName {
    pub fn parse(text: &str) -> Result<Self, InvalidRemoteName> {
        if text.is_empty() || text.len() > MAX_REMOTE_NAME_BYTES {
            return Err(InvalidRemoteName::Bounded);
        }
        if contains_sensitive_marker(text) {
            return Err(InvalidRemoteName::Sensitive);
        }
        if text.starts_with('-')
            || text.contains("..")
            || text.bytes().any(|byte| byte.is_ascii_uppercase())
            || !text.as_bytes()[0].is_ascii_alphanumeric()
            || !text.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'.' | b'_' | b'-' | b'/')
            })
        {
            return Err(InvalidRemoteName::Invalid);
        }
        Ok(RemoteName(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RemoteName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    #[error("destination must not be empty or exceed {MAX_PATH_BYTES} bytes")]
    InvalidDestination,
    #[error("destination contains a control character or sensitive marker")]
    UnsafeDestination,
    #[error("local source must not be empty or exceed {MAX_PATH_BYTES} bytes")]
    InvalidLocalSource,
    #[error("local source contains a control character or sensitive marker")]
    UnsafeLocalSource,
}

fn validate_path(text: &str) -> Result<(), CommandError> {
    if text.is_empty() || text.len() > MAX_PATH_BYTES {
        return Err(CommandError::InvalidDestination);
    }
    if text.chars().any(|character| character.is_control()) || contains_sensitive_marker(text) {
        return Err(CommandError::UnsafeDestination);
    }
    Ok(())
}

fn validate_local_source(text: &str) -> Result<(), CommandError> {
    if text.is_empty() || text.len() > MAX_PATH_BYTES {
        return Err(CommandError::InvalidLocalSource);
    }
    if text.chars().any(|character| character.is_control()) || contains_sensitive_marker(text) {
        return Err(CommandError::UnsafeLocalSource);
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq)]
pub struct GitInvocation {
    args: Vec<String>,
}

impl GitInvocation {
    pub const PROGRAM: &'static str = "git";

    fn from_args<I>(args: I) -> Self
    where
        I: IntoIterator<Item = String>,
    {
        GitInvocation {
            args: args.into_iter().collect(),
        }
    }

    pub fn clone_https(url: &SafeRemoteUrl, destination: &str) -> Result<Self, CommandError> {
        validate_path(destination)?;
        Ok(Self::from_args([
            "clone".to_owned(),
            "--".to_owned(),
            url.as_str().to_owned(),
            destination.to_owned(),
        ]))
    }

    pub fn clone_local(source: &str, destination: &str) -> Result<Self, CommandError> {
        validate_local_source(source)?;
        validate_path(destination)?;
        Ok(Self::from_args([
            "clone".to_owned(),
            "--".to_owned(),
            source.to_owned(),
            destination.to_owned(),
        ]))
    }

    pub fn fetch(remote: &RemoteName) -> Self {
        Self::from_args([
            "fetch".to_owned(),
            "--prune".to_owned(),
            remote.as_str().to_owned(),
        ])
    }

    pub fn pull_ff_only(remote: &RemoteName, branch: &BranchName) -> Self {
        Self::from_args([
            "pull".to_owned(),
            "--ff-only".to_owned(),
            remote.as_str().to_owned(),
            branch.as_str().to_owned(),
        ])
    }

    pub fn push(remote: &RemoteName, branch: &BranchName) -> Self {
        Self::from_args([
            "push".to_owned(),
            remote.as_str().to_owned(),
            branch.as_str().to_owned(),
        ])
    }

    pub fn commit(message: &CommitMessage) -> Self {
        Self::from_args([
            "commit".to_owned(),
            "-m".to_owned(),
            message.as_str().to_owned(),
        ])
    }

    pub fn status_porcelain() -> Self {
        Self::from_args(["status".to_owned(), "--porcelain=v1".to_owned()])
    }

    pub const fn program(&self) -> &'static str {
        Self::PROGRAM
    }

    pub fn args(&self) -> &[String] {
        &self.args
    }

    pub fn subcommand(&self) -> Option<&str> {
        self.args.first().map(String::as_str)
    }

    pub fn redacted(&self) -> String {
        match self.subcommand() {
            Some(subcommand) => format!("git {subcommand} [{} arguments]", self.args.len() - 1),
            None => "git [empty]".to_owned(),
        }
    }

    pub fn contains_force(&self) -> bool {
        self.args
            .iter()
            .any(|argument| argument == "--force" || argument.starts_with("--force="))
    }
}

impl fmt::Debug for GitInvocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitInvocation")
            .field("redacted", &self.redacted())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_urls_reject_credentials_and_plaintext() {
        assert!(SafeRemoteUrl::parse("https://github.com/owner/repo.git").is_ok());
        assert!(SafeRemoteUrl::parse("https://git.example.com:8443/owner/repo.git").is_ok());
        assert_eq!(
            SafeRemoteUrl::parse("http://github.com/owner/repo").unwrap_err(),
            SafeRemoteUrlError::InvalidScheme
        );
        assert_eq!(
            SafeRemoteUrl::parse("https://user:pass@github.com/owner/repo").unwrap_err(),
            SafeRemoteUrlError::ForbiddenContent
        );
        assert_eq!(
            SafeRemoteUrl::parse("https://github.com/owner/repo?access_token=abc").unwrap_err(),
            SafeRemoteUrlError::Sensitive
        );
        assert_eq!(
            SafeRemoteUrl::parse("https://github.com/ghp_abcdef/repo").unwrap_err(),
            SafeRemoteUrlError::Sensitive
        );
    }

    #[test]
    fn git_invocations_use_argument_arrays_and_never_force() {
        let url = SafeRemoteUrl::parse("https://github.com/owner/repo.git").unwrap();
        let clone = GitInvocation::clone_https(&url, "checkout").unwrap();
        assert_eq!(clone.program(), "git");
        assert_eq!(
            clone.args(),
            [
                "clone",
                "--",
                "https://github.com/owner/repo.git",
                "checkout"
            ]
        );
        assert!(!clone.redacted().contains("github.com"));

        let remote = RemoteName::parse("origin").unwrap();
        let branch = BranchName::parse("main").unwrap();
        let push = GitInvocation::push(&remote, &branch);
        assert_eq!(push.args(), ["push", "origin", "main"]);
        assert!(!push.contains_force());
        let pull = GitInvocation::pull_ff_only(&remote, &branch);
        assert!(!pull.contains_force());
        assert_eq!(pull.args(), ["pull", "--ff-only", "origin", "main"]);
    }

    #[test]
    fn messages_and_paths_are_validated() {
        assert!(CommitMessage::new("sync devices").is_ok());
        assert!(CommitMessage::new("line one\nline two").is_ok());
        assert_eq!(
            CommitMessage::new("ghp_abcdef").unwrap_err(),
            InvalidCommitMessage::Sensitive
        );
        assert_eq!(
            CommitMessage::new("bad\u{0}").unwrap_err(),
            InvalidCommitMessage::ControlCharacter
        );
        assert!(GitInvocation::clone_local("-repo", "-dest").is_ok());
        assert!(GitInvocation::clone_local("repo\0", "dest").is_err());
        assert!(RemoteName::parse("--upload-pack").is_err());
        assert!(RemoteName::parse("Origin").is_err());
    }
}
