use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU64;

use thiserror::Error;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(NonZeroU64);

impl SessionId {
    pub fn new(raw: u64) -> Result<Self, ReplayError> {
        NonZeroU64::new(raw)
            .map(Self)
            .ok_or(ReplayError::ZeroSessionId)
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Debug for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SessionId({})", self.get())
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.get())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ReplayError {
    #[error("session id must not be zero")]
    ZeroSessionId,
    #[error("sequence numbers must start at one")]
    ZeroSequence,
    #[error("sequence number or nonce was already accepted")]
    Duplicate,
    #[error("sequence number is older than the replay window")]
    TooOld,
    #[error("replay cache capacity exceeded")]
    CapacityExceeded,
    #[error("replay cache limits must be nonzero")]
    InvalidConfig,
}

#[derive(Debug, Clone)]
pub struct ReplayWindow {
    highest: Option<u64>,
    bitmap: u128,
}

impl Default for ReplayWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayWindow {
    pub const fn new() -> Self {
        Self {
            highest: None,
            bitmap: 0,
        }
    }

    pub const fn highest(&self) -> Option<u64> {
        self.highest
    }

    pub fn check_and_update(&mut self, sequence: u64) -> Result<(), ReplayError> {
        if sequence == 0 {
            return Err(ReplayError::ZeroSequence);
        }
        let Some(highest) = self.highest else {
            self.highest = Some(sequence);
            self.bitmap = 1;
            return Ok(());
        };
        if sequence > highest {
            let shift = sequence - highest;
            self.bitmap = if shift >= 128 {
                1
            } else {
                (self.bitmap << shift) | 1
            };
            self.highest = Some(sequence);
            return Ok(());
        }
        let delta = highest - sequence;
        if delta >= 128 {
            return Err(ReplayError::TooOld);
        }
        let mask = 1u128 << delta;
        if self.bitmap & mask != 0 {
            return Err(ReplayError::Duplicate);
        }
        self.bitmap |= mask;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct NonceWindow {
    seen: BTreeMap<[u8; 16], u64>,
    max_entries: usize,
    retention_ms: u64,
}

impl NonceWindow {
    pub fn new(max_entries: usize, retention_ms: u64) -> Result<Self, ReplayError> {
        if max_entries == 0 || retention_ms == 0 {
            return Err(ReplayError::InvalidConfig);
        }
        Ok(Self {
            seen: BTreeMap::new(),
            max_entries,
            retention_ms,
        })
    }

    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    pub fn check_and_insert(&mut self, nonce: &[u8; 16], now: u64) -> Result<(), ReplayError> {
        self.seen.retain(|_, expires_at| *expires_at > now);
        if self.seen.contains_key(nonce) {
            return Err(ReplayError::Duplicate);
        }
        if self.seen.len() >= self.max_entries {
            return Err(ReplayError::CapacityExceeded);
        }
        self.seen
            .insert(*nonce, now.saturating_add(self.retention_ms));
        Ok(())
    }
}

pub trait ReplayProtection {
    fn validate_nonce(&mut self, nonce: &[u8; 16], now: u64) -> Result<(), ReplayError>;
    fn validate_sequence(&mut self, sequence: u64) -> Result<(), ReplayError>;
}

#[derive(Debug, Clone)]
pub struct SessionValidator {
    session: SessionId,
    nonces: NonceWindow,
    sequences: ReplayWindow,
}

impl SessionValidator {
    pub fn new(
        session: SessionId,
        max_nonces: usize,
        nonce_retention_ms: u64,
    ) -> Result<Self, ReplayError> {
        Ok(Self {
            session,
            nonces: NonceWindow::new(max_nonces, nonce_retention_ms)?,
            sequences: ReplayWindow::new(),
        })
    }

    pub const fn session(&self) -> SessionId {
        self.session
    }

    pub fn validate_nonce(&mut self, nonce: &[u8; 16], now: u64) -> Result<(), ReplayError> {
        self.nonces.check_and_insert(nonce, now)
    }

    pub fn validate_sequence(&mut self, sequence: u64) -> Result<(), ReplayError> {
        self.sequences.check_and_update(sequence)
    }

    pub const fn highest_sequence(&self) -> Option<u64> {
        self.sequences.highest()
    }

    pub fn cached_nonces(&self) -> usize {
        self.nonces.len()
    }
}

impl ReplayProtection for SessionValidator {
    fn validate_nonce(&mut self, nonce: &[u8; 16], now: u64) -> Result<(), ReplayError> {
        SessionValidator::validate_nonce(self, nonce, now)
    }

    fn validate_sequence(&mut self, sequence: u64) -> Result<(), ReplayError> {
        SessionValidator::validate_sequence(self, sequence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_window_accepts_reordering_and_rejects_duplicates() {
        let mut window = ReplayWindow::new();
        assert_eq!(window.check_and_update(1), Ok(()));
        assert_eq!(window.check_and_update(3), Ok(()));
        assert_eq!(window.check_and_update(2), Ok(()));
        assert_eq!(window.check_and_update(2), Err(ReplayError::Duplicate));
        assert_eq!(window.check_and_update(3), Err(ReplayError::Duplicate));
        assert_eq!(window.highest(), Some(3));
        assert_eq!(window.check_and_update(0), Err(ReplayError::ZeroSequence));
    }

    #[test]
    fn replay_window_bounds_old_sequences_and_resets_on_large_jump() {
        let mut window = ReplayWindow::new();
        window.check_and_update(1).unwrap();
        window.check_and_update(200).unwrap();
        assert_eq!(window.check_and_update(70), Err(ReplayError::TooOld));
        assert_eq!(window.check_and_update(73), Ok(()));
        assert_eq!(window.check_and_update(199), Ok(()));
        assert_eq!(window.check_and_update(199), Err(ReplayError::Duplicate));
        window.check_and_update(1_000).unwrap();
        assert_eq!(window.check_and_update(999), Ok(()));
    }

    #[test]
    fn nonce_window_expires_and_fails_closed_at_capacity() {
        let mut window = NonceWindow::new(2, 100).unwrap();
        let first = [1u8; 16];
        let second = [2u8; 16];
        let third = [3u8; 16];
        window.check_and_insert(&first, 0).unwrap();
        assert_eq!(
            window.check_and_insert(&first, 1),
            Err(ReplayError::Duplicate)
        );
        window.check_and_insert(&second, 10).unwrap();
        assert_eq!(
            window.check_and_insert(&third, 20),
            Err(ReplayError::CapacityExceeded)
        );
        assert_eq!(window.check_and_insert(&third, 101), Ok(()));
        assert_eq!(window.len(), 2);
        assert_eq!(window.check_and_insert(&first, 111), Ok(()));
    }

    #[test]
    fn session_validator_binds_nonce_and_sequence_checks() {
        let session = SessionId::new(7).unwrap();
        let mut validator = SessionValidator::new(session, 4, 50).unwrap();
        assert_eq!(validator.session().get(), 7);
        validator.validate_nonce(&[9; 16], 0).unwrap();
        assert_eq!(
            validator.validate_nonce(&[9; 16], 1),
            Err(ReplayError::Duplicate)
        );
        validator.validate_sequence(4).unwrap();
        validator.validate_sequence(6).unwrap();
        validator.validate_sequence(5).unwrap();
        assert_eq!(validator.highest_sequence(), Some(6));
        assert_eq!(validator.validate_sequence(5), Err(ReplayError::Duplicate));
        assert_eq!(validator.cached_nonces(), 1);
        assert_eq!(SessionId::new(0), Err(ReplayError::ZeroSessionId));
        assert!(SessionValidator::new(session, 0, 1).is_err());
    }

    #[test]
    fn replay_trait_matches_inherent_hooks() {
        fn apply<T: ReplayProtection>(guard: &mut T) -> Result<(), ReplayError> {
            guard.validate_nonce(&[4; 16], 0)?;
            guard.validate_sequence(1)
        }
        let session = SessionId::new(1).unwrap();
        let mut validator = SessionValidator::new(session, 2, 10).unwrap();
        assert_eq!(apply(&mut validator), Ok(()));
        assert_eq!(apply(&mut validator), Err(ReplayError::Duplicate));
    }
}
