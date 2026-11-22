use std::collections::BTreeSet;
use std::fmt;

use rf_proto::CapabilitySet;
use sha2::{Digest, Sha256};

use crate::error::{TransferDirection, TransferDomain, TransferError, authorize};
use crate::file::Sha256Digest;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ClipboardFormat {
    Text,
    Html,
    Rtf,
    Png,
}

impl ClipboardFormat {
    pub const ALL: [ClipboardFormat; 4] = [
        ClipboardFormat::Text,
        ClipboardFormat::Html,
        ClipboardFormat::Rtf,
        ClipboardFormat::Png,
    ];

    pub const fn mime(self) -> &'static str {
        match self {
            ClipboardFormat::Text => "text/plain; charset=utf-8",
            ClipboardFormat::Html => "text/html; charset=utf-8",
            ClipboardFormat::Rtf => "application/rtf",
            ClipboardFormat::Png => "image/png",
        }
    }

    pub const fn is_textual(self) -> bool {
        matches!(
            self,
            ClipboardFormat::Text | ClipboardFormat::Html | ClipboardFormat::Rtf
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Sensitivity {
    #[default]
    Ordinary,
    Sensitive,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ClipboardItem {
    format: ClipboardFormat,
    data: Vec<u8>,
    sensitivity: Sensitivity,
}

impl ClipboardItem {
    pub fn new(
        format: ClipboardFormat,
        data: impl Into<Vec<u8>>,
        sensitivity: Sensitivity,
    ) -> Self {
        Self {
            format,
            data: data.into(),
            sensitivity,
        }
    }

    pub fn text(text: &str) -> Self {
        Self::new(
            ClipboardFormat::Text,
            text.as_bytes().to_vec(),
            Sensitivity::Ordinary,
        )
    }

    pub fn sensitive_text(text: &str) -> Self {
        Self::new(
            ClipboardFormat::Text,
            text.as_bytes().to_vec(),
            Sensitivity::Sensitive,
        )
    }

    pub const fn format(&self) -> ClipboardFormat {
        self.format
    }

    pub const fn sensitivity(&self) -> Sensitivity {
        self.sensitivity
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn metadata(&self) -> ClipboardMetadata {
        ClipboardMetadata {
            format: self.format,
            sensitivity: self.sensitivity,
            byte_len: self.data.len(),
            digest: Sha256Digest::of(&self.data),
        }
    }
}

impl fmt::Debug for ClipboardItem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClipboardItem")
            .field("format", &self.format)
            .field("byte_len", &self.data.len())
            .field("sensitivity", &self.sensitivity)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardMetadata {
    pub format: ClipboardFormat,
    pub sensitivity: Sensitivity,
    pub byte_len: usize,
    pub digest: Sha256Digest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardLimits {
    pub max_items: usize,
    pub max_item_bytes: usize,
    pub max_total_bytes: usize,
    pub allowed_formats: BTreeSet<ClipboardFormat>,
}

impl Default for ClipboardLimits {
    fn default() -> Self {
        Self {
            max_items: 32,
            max_item_bytes: 8 * 1024 * 1024,
            max_total_bytes: 16 * 1024 * 1024,
            allowed_formats: ClipboardFormat::ALL.into_iter().collect(),
        }
    }
}

impl ClipboardLimits {
    pub fn new(
        max_items: usize,
        max_item_bytes: usize,
        max_total_bytes: usize,
        allowed_formats: impl IntoIterator<Item = ClipboardFormat>,
    ) -> Self {
        Self {
            max_items,
            max_item_bytes,
            max_total_bytes,
            allowed_formats: allowed_formats.into_iter().collect(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ClipboardPayload {
    items: Vec<ClipboardItem>,
}

impl ClipboardPayload {
    pub fn new(items: Vec<ClipboardItem>, limits: &ClipboardLimits) -> Result<Self, TransferError> {
        if items.is_empty() {
            return Err(TransferError::Clipboard("payload is empty"));
        }
        if items.len() > limits.max_items {
            return Err(TransferError::Clipboard("too many items"));
        }
        let mut total = 0usize;
        for item in &items {
            if item.data.is_empty() {
                return Err(TransferError::Clipboard("item is empty"));
            }
            if item.data.len() > limits.max_item_bytes {
                return Err(TransferError::Clipboard("item exceeds size limit"));
            }
            total = total
                .checked_add(item.data.len())
                .ok_or(TransferError::Clipboard("payload size overflow"))?;
            if total > limits.max_total_bytes {
                return Err(TransferError::Clipboard("payload exceeds total size limit"));
            }
            if !limits.allowed_formats.contains(&item.format) {
                return Err(TransferError::Clipboard("format is not allowed"));
            }
            if item.format.is_textual() && std::str::from_utf8(&item.data).is_err() {
                return Err(TransferError::Clipboard("textual item is not valid UTF-8"));
            }
        }
        Ok(Self { items })
    }

    pub fn items(&self) -> &[ClipboardItem] {
        &self.items
    }

    pub fn total_bytes(&self) -> usize {
        self.items.iter().map(ClipboardItem::len).sum()
    }

    pub fn is_sensitive(&self) -> bool {
        self.items
            .iter()
            .any(|item| item.sensitivity == Sensitivity::Sensitive)
    }

    pub fn metadata(&self) -> Vec<ClipboardMetadata> {
        self.items.iter().map(ClipboardItem::metadata).collect()
    }

    pub fn digest(&self) -> Sha256Digest {
        let mut hasher = Sha256::new();
        for item in &self.items {
            hasher.update(item.format.mime().as_bytes());
            hasher.update([0u8]);
            hasher.update((item.data.len() as u64).to_le_bytes());
            hasher.update(&item.data);
        }
        Sha256Digest::from_bytes(hasher.finalize().into())
    }

    pub fn authorize(
        &self,
        capabilities: CapabilitySet,
        direction: TransferDirection,
    ) -> Result<(), TransferError> {
        authorize(capabilities, TransferDomain::Clipboard, direction)
    }
}

impl fmt::Debug for ClipboardPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClipboardPayload")
            .field("item_count", &self.items.len())
            .field("total_bytes", &self.total_bytes())
            .field("sensitive", &self.is_sensitive())
            .field("digest", &self.digest())
            .finish()
    }
}
