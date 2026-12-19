use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Timestamp(u64);

impl Timestamp {
    pub const EPOCH: Timestamp = Timestamp(0);

    pub const fn from_secs(secs: u64) -> Self {
        Timestamp(secs)
    }

    pub const fn as_secs(self) -> u64 {
        self.0
    }

    pub const fn checked_add(self, secs: u64) -> Option<Self> {
        match self.0.checked_add(secs) {
            Some(value) => Some(Timestamp(value)),
            None => None,
        }
    }

    pub fn saturating_add(self, secs: u64) -> Self {
        Timestamp(self.0.saturating_add(secs))
    }

    pub const fn duration_since(self, earlier: Timestamp) -> Option<u64> {
        self.0.checked_sub(earlier.0)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::str::FromStr for Timestamp {
    type Err = InvalidTimestamp;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.is_empty() || text.starts_with('+') || text.starts_with('-') {
            return Err(InvalidTimestamp);
        }
        if text.len() > 1 && text.starts_with('0') {
            return Err(InvalidTimestamp);
        }
        if !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(InvalidTimestamp);
        }
        text.parse::<u64>()
            .map(Timestamp)
            .map_err(|_| InvalidTimestamp)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid timestamp")]
pub struct InvalidTimestamp;
