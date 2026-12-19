use std::fmt;

use crate::sensitive::contains_sensitive_marker;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GitProvider {
    GitHub,
    Gitee,
    Local,
    SelfHosted,
}

impl GitProvider {
    pub const fn name(self) -> &'static str {
        match self {
            GitProvider::GitHub => "github",
            GitProvider::Gitee => "gitee",
            GitProvider::Local => "local",
            GitProvider::SelfHosted => "self-hosted",
        }
    }
}

impl fmt::Display for GitProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefComponent {
    Host,
    Namespace,
    Repository,
    Branch,
}

impl RefComponent {
    pub const fn name(self) -> &'static str {
        match self {
            RefComponent::Host => "host",
            RefComponent::Namespace => "namespace",
            RefComponent::Repository => "repository",
            RefComponent::Branch => "branch",
        }
    }
}

impl fmt::Display for RefComponent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefErrorReason {
    Empty,
    TooLong,
    InvalidCharacter,
    Uppercase,
    InvalidSequence,
    Sensitive,
}

impl RefErrorReason {
    pub const fn name(self) -> &'static str {
        match self {
            RefErrorReason::Empty => "must not be empty",
            RefErrorReason::TooLong => "is too long",
            RefErrorReason::InvalidCharacter => "contains a disallowed character",
            RefErrorReason::Uppercase => "must use lowercase ASCII",
            RefErrorReason::InvalidSequence => "contains an invalid sequence",
            RefErrorReason::Sensitive => "contains a sensitive credential marker",
        }
    }
}

impl fmt::Display for RefErrorReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {component}: {reason}")]
pub struct RepositoryRefError {
    component: RefComponent,
    reason: RefErrorReason,
}

impl RepositoryRefError {
    const fn new(component: RefComponent, reason: RefErrorReason) -> Self {
        RepositoryRefError { component, reason }
    }

    pub const fn component(&self) -> RefComponent {
        self.component
    }

    pub const fn reason(&self) -> RefErrorReason {
        self.reason
    }
}

fn validate_host(text: &str) -> Result<(), RepositoryRefError> {
    let error = |reason| Err(RepositoryRefError::new(RefComponent::Host, reason));
    if text.is_empty() {
        return error(RefErrorReason::Empty);
    }
    if text.len() > 253 {
        return error(RefErrorReason::TooLong);
    }
    if contains_sensitive_marker(text) {
        return error(RefErrorReason::Sensitive);
    }
    if text.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return error(RefErrorReason::Uppercase);
    }
    for label in text.split('.') {
        if label.is_empty() || label.len() > 63 {
            return error(RefErrorReason::InvalidSequence);
        }
        if !label
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return error(RefErrorReason::InvalidCharacter);
        }
        if label.starts_with('-') || label.ends_with('-') {
            return error(RefErrorReason::InvalidSequence);
        }
    }
    Ok(())
}

fn validate_repository_name(text: &str) -> Result<(), RepositoryRefError> {
    validate_name(text, RefComponent::Repository, 100)
}

fn validate_namespace(text: &str) -> Result<(), RepositoryRefError> {
    validate_name(text, RefComponent::Namespace, 100)
}

fn validate_name(
    text: &str,
    component: RefComponent,
    max_len: usize,
) -> Result<(), RepositoryRefError> {
    let error = |reason| Err(RepositoryRefError::new(component, reason));
    if text.is_empty() {
        return error(RefErrorReason::Empty);
    }
    if text.len() > max_len {
        return error(RefErrorReason::TooLong);
    }
    if contains_sensitive_marker(text) {
        return error(RefErrorReason::Sensitive);
    }
    if text.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return error(RefErrorReason::Uppercase);
    }
    if text.contains("..") {
        return error(RefErrorReason::InvalidSequence);
    }
    let first = text.as_bytes()[0];
    let last = text.as_bytes()[text.len() - 1];
    if !first.is_ascii_alphanumeric() || !last.is_ascii_alphanumeric() {
        return error(RefErrorReason::InvalidSequence);
    }
    if !text.bytes().all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
    }) {
        return error(RefErrorReason::InvalidCharacter);
    }
    Ok(())
}

fn validate_branch(text: &str) -> Result<(), RepositoryRefError> {
    let component = RefComponent::Branch;
    let error = |reason| Err(RepositoryRefError::new(component, reason));
    if text.is_empty() {
        return error(RefErrorReason::Empty);
    }
    if text.len() > 200 {
        return error(RefErrorReason::TooLong);
    }
    if contains_sensitive_marker(text) {
        return error(RefErrorReason::Sensitive);
    }
    if text.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return error(RefErrorReason::Uppercase);
    }
    if text.starts_with('-')
        || text.starts_with('/')
        || text.ends_with('/')
        || text.ends_with('.')
        || text.contains("..")
        || text.contains("//")
        || text.contains("@{")
        || text.ends_with(".lock")
    {
        return error(RefErrorReason::InvalidSequence);
    }
    if !text.bytes().all(|byte| {
        byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || matches!(byte, b'.' | b'_' | b'-' | b'/')
    }) {
        return error(RefErrorReason::InvalidCharacter);
    }
    let first = text.as_bytes()[0];
    let last = text.as_bytes()[text.len() - 1];
    if !(first.is_ascii_alphanumeric() || first == b'_')
        || !(last.is_ascii_alphanumeric() || last == b'_')
    {
        return error(RefErrorReason::InvalidSequence);
    }
    Ok(())
}

macro_rules! ref_component {
    ($name:ident, $validate:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn parse(text: &str) -> Result<Self, RepositoryRefError> {
                $validate(text)?;
                Ok($name(text.to_owned()))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl std::str::FromStr for $name {
            type Err = RepositoryRefError;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                Self::parse(text)
            }
        }
    };
}

ref_component!(HostName, validate_host);
ref_component!(RepositoryName, validate_repository_name);
ref_component!(BranchName, validate_branch);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepositoryRef {
    provider: GitProvider,
    host: Option<HostName>,
    namespace: Option<RepositoryName>,
    repository: RepositoryName,
    branch: BranchName,
}

impl RepositoryRef {
    pub fn github(owner: &str, repository: &str, branch: &str) -> Result<Self, RepositoryRefError> {
        Self::hosted(GitProvider::GitHub, owner, repository, branch)
    }

    pub fn gitee(owner: &str, repository: &str, branch: &str) -> Result<Self, RepositoryRefError> {
        Self::hosted(GitProvider::Gitee, owner, repository, branch)
    }

    pub fn self_hosted(
        host: &str,
        owner: &str,
        repository: &str,
        branch: &str,
    ) -> Result<Self, RepositoryRefError> {
        validate_host(host)?;
        let mut reference = Self::hosted(GitProvider::SelfHosted, owner, repository, branch)?;
        reference.host = Some(HostName(host.to_owned()));
        Ok(reference)
    }

    pub fn local(repository: &str, branch: &str) -> Result<Self, RepositoryRefError> {
        validate_repository_name(repository)?;
        validate_branch(branch)?;
        Ok(RepositoryRef {
            provider: GitProvider::Local,
            host: None,
            namespace: None,
            repository: RepositoryName(repository.to_owned()),
            branch: BranchName(branch.to_owned()),
        })
    }

    fn hosted(
        provider: GitProvider,
        owner: &str,
        repository: &str,
        branch: &str,
    ) -> Result<Self, RepositoryRefError> {
        validate_namespace(owner)?;
        validate_repository_name(repository)?;
        validate_branch(branch)?;
        Ok(RepositoryRef {
            provider,
            host: None,
            namespace: Some(RepositoryName(owner.to_owned())),
            repository: RepositoryName(repository.to_owned()),
            branch: BranchName(branch.to_owned()),
        })
    }

    pub const fn provider(&self) -> GitProvider {
        self.provider
    }

    pub fn host(&self) -> Option<&HostName> {
        self.host.as_ref()
    }

    pub fn namespace(&self) -> Option<&RepositoryName> {
        self.namespace.as_ref()
    }

    pub fn repository(&self) -> &RepositoryName {
        &self.repository
    }

    pub fn branch(&self) -> &BranchName {
        &self.branch
    }
}

impl fmt::Display for RepositoryRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.provider {
            GitProvider::GitHub | GitProvider::Gitee => {
                write!(
                    f,
                    "{}:{}/{}#{}",
                    self.provider,
                    self.namespace.as_ref().map_or("", RepositoryName::as_str),
                    self.repository,
                    self.branch
                )
            }
            GitProvider::Local => write!(f, "local:{}#{}", self.repository, self.branch),
            GitProvider::SelfHosted => write!(
                f,
                "self-hosted:{}:{}/{}#{}",
                self.host.as_ref().map_or("", HostName::as_str),
                self.namespace.as_ref().map_or("", RepositoryName::as_str),
                self.repository,
                self.branch
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitRevision(Box<str>);

impl GitRevision {
    pub fn parse(text: &str) -> Result<Self, InvalidGitRevision> {
        if text.is_empty() || text.len() > 128 || text.starts_with('-') {
            return Err(InvalidGitRevision);
        }
        if contains_sensitive_marker(text) {
            return Err(InvalidGitRevision);
        }
        if !text.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        }) {
            return Err(InvalidGitRevision);
        }
        Ok(GitRevision(text.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> Self {
        GitRevision(crate::text::encode_hex(bytes).into())
    }
}

impl fmt::Display for GitRevision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for GitRevision {
    type Err = InvalidGitRevision;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid git revision")]
pub struct InvalidGitRevision;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_references_are_safe_and_provider_neutral() {
        let github = RepositoryRef::github("owner", "private-control", "main").unwrap();
        let gitee = RepositoryRef::gitee("owner", "private-control", "main").unwrap();
        let local = RepositoryRef::local("private-control", "main").unwrap();
        let hosted =
            RepositoryRef::self_hosted("git.example.com", "owner", "private-control", "main")
                .unwrap();
        assert_eq!(github.provider(), GitProvider::GitHub);
        assert_eq!(gitee.provider(), GitProvider::Gitee);
        assert_eq!(local.provider(), GitProvider::Local);
        assert_eq!(hosted.provider(), GitProvider::SelfHosted);
        assert_eq!(github.to_string(), "github:owner/private-control#main");
        assert_eq!(
            hosted.to_string(),
            "self-hosted:git.example.com:owner/private-control#main"
        );
    }

    #[test]
    fn credentials_and_ambiguous_references_are_rejected() {
        assert!(RepositoryRef::github("owner", "repo", "main").is_ok());
        assert!(RepositoryRef::github("Owner", "repo", "main").is_err());
        assert!(RepositoryRef::github("owner@evil", "repo", "main").is_err());
        assert!(RepositoryRef::github("owner", "ghp_abcdef", "main").is_err());
        assert!(RepositoryRef::github("owner", "repo", "-main").is_err());
        assert!(RepositoryRef::github("owner", "repo", "feature//x").is_err());
        assert!(RepositoryRef::self_hosted("user@host", "owner", "repo", "main").is_err());
        assert!(RepositoryRef::self_hosted("host:443", "owner", "repo", "main").is_err());
    }

    #[test]
    fn revisions_are_bounded_and_canonical() {
        let revision = GitRevision::parse("abc123").unwrap();
        assert_eq!(revision.to_string(), "abc123");
        assert!(GitRevision::parse("").is_err());
        assert!(GitRevision::parse("--force").is_err());
        assert!(GitRevision::parse("ABC").is_err());
        assert!(GitRevision::parse("ghp_token").is_err());
    }
}
