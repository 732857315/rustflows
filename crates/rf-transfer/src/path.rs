use std::fmt;

use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PathError {
    #[error("path is empty")]
    Empty,
    #[error("absolute paths are not allowed")]
    Absolute,
    #[error("Windows path prefixes are not allowed")]
    WindowsPrefix,
    #[error("parent traversal is not allowed")]
    ParentTraversal,
    #[error("current-directory components are not allowed")]
    CurrentDirectory,
    #[error("empty path component")]
    EmptyComponent,
    #[error("path contains control characters")]
    ControlCharacter,
    #[error("path component exceeds 255 bytes")]
    ComponentTooLong,
    #[error("path exceeds 4096 bytes")]
    TooLong,
    #[error("path component uses a Windows reserved name")]
    ReservedName,
    #[error("path component has a trailing dot or space")]
    WindowsTrailing,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RelativePath {
    normalized: String,
}

impl RelativePath {
    pub fn as_str(&self) -> &str {
        &self.normalized
    }

    pub fn components(&self) -> impl Iterator<Item = &str> {
        self.normalized.split('/')
    }
}

impl fmt::Display for RelativePath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.normalized)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SymlinkPolicy {
    StorageMustRejectLinks,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DestinationPath {
    path: RelativePath,
    symlink_policy: SymlinkPolicy,
}

impl DestinationPath {
    pub const fn symlink_policy(&self) -> SymlinkPolicy {
        self.symlink_policy
    }

    pub fn path(&self) -> &RelativePath {
        &self.path
    }

    pub fn as_str(&self) -> &str {
        self.path.as_str()
    }
}

pub fn validate_destination(input: &str) -> Result<DestinationPath, PathError> {
    Ok(DestinationPath {
        path: validate_relative_path(input)?,
        symlink_policy: SymlinkPolicy::StorageMustRejectLinks,
    })
}

pub fn validate_relative_path(input: &str) -> Result<RelativePath, PathError> {
    if input.is_empty() {
        return Err(PathError::Empty);
    }
    if input.len() > 4096 {
        return Err(PathError::TooLong);
    }
    if input.chars().any(char::is_control) {
        return Err(PathError::ControlCharacter);
    }
    let unified = input.replace('\\', "/");
    if unified.starts_with("//") {
        return Err(PathError::WindowsPrefix);
    }
    if unified.starts_with('/') {
        return Err(PathError::Absolute);
    }
    let mut normalized = String::with_capacity(unified.len());
    for component in unified.split('/') {
        if component.is_empty() {
            return Err(PathError::EmptyComponent);
        }
        if component == "." {
            return Err(PathError::CurrentDirectory);
        }
        if component == ".." {
            return Err(PathError::ParentTraversal);
        }
        if component.contains(':') {
            return Err(PathError::WindowsPrefix);
        }
        if component.len() > 255 {
            return Err(PathError::ComponentTooLong);
        }
        if component.ends_with('.') || component.ends_with(' ') {
            return Err(PathError::WindowsTrailing);
        }
        if is_reserved_name(component) {
            return Err(PathError::ReservedName);
        }
        if !normalized.is_empty() {
            normalized.push('/');
        }
        normalized.push_str(component);
    }
    Ok(RelativePath { normalized })
}

fn is_reserved_name(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component);
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = upper.as_bytes();
    if bytes.len() == 4 {
        let prefix = &upper[..3];
        let digit = bytes[3];
        if (prefix == "COM" || prefix == "LPT") && (b'1'..=b'9').contains(&digit) {
            return true;
        }
    }
    false
}
