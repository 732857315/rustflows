use std::collections::BTreeMap;
use std::fmt;

use sha2::{Digest, Sha256};

use crate::command::CommitMessage;
use crate::repository::{GitRevision, RepositoryRef};
use crate::snapshot::{ControlSnapshot, SnapshotError};

const REVISION_DOMAIN: &[u8] = b"rustflows-fake-git-revision-v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSnapshot {
    revision: GitRevision,
    snapshot: ControlSnapshot,
}

impl RemoteSnapshot {
    pub fn new(revision: GitRevision, snapshot: ControlSnapshot) -> Self {
        RemoteSnapshot { revision, snapshot }
    }

    pub fn revision(&self) -> &GitRevision {
        &self.revision
    }

    pub fn snapshot(&self) -> &ControlSnapshot {
        &self.snapshot
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("base revision conflict: expected {expected:?}, actual {actual:?}")]
    Conflict {
        expected: Option<GitRevision>,
        actual: Option<GitRevision>,
    },
    #[error("transport is unavailable")]
    Unavailable,
    #[error("transport rejected an internal state transition")]
    Internal,
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
}

pub trait GitTransport {
    fn fetch(
        &mut self,
        repository: &RepositoryRef,
    ) -> Result<Option<RemoteSnapshot>, TransportError>;

    fn commit(
        &mut self,
        repository: &RepositoryRef,
        expected_base: Option<&GitRevision>,
        snapshot: &ControlSnapshot,
        message: &CommitMessage,
    ) -> Result<GitRevision, TransportError>;
}

#[derive(Debug, Clone)]
struct StoredState {
    revision: GitRevision,
    snapshot: ControlSnapshot,
}

#[derive(Debug, Clone, Default)]
pub struct InMemoryGitTransport {
    states: BTreeMap<RepositoryRef, StoredState>,
}

impl InMemoryGitTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.states.len()
    }

    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }

    pub fn head(&self, repository: &RepositoryRef) -> Option<&GitRevision> {
        self.states.get(repository).map(|state| &state.revision)
    }

    pub fn remove(&mut self, repository: &RepositoryRef) -> Option<RemoteSnapshot> {
        self.states
            .remove(repository)
            .map(|state| RemoteSnapshot::new(state.revision, state.snapshot))
    }

    fn revision_for(
        repository: &RepositoryRef,
        expected_base: Option<&GitRevision>,
        message: &CommitMessage,
        encoded: &str,
    ) -> GitRevision {
        let mut hasher = Sha256::new();
        hasher.update(REVISION_DOMAIN);
        hasher.update(repository.to_string().as_bytes());
        hasher.update(b"\0");
        hasher.update(expected_base.map_or("", GitRevision::as_str).as_bytes());
        hasher.update(b"\0");
        hasher.update(message.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(encoded.as_bytes());
        GitRevision::from_bytes(&hasher.finalize())
    }
}

impl GitTransport for InMemoryGitTransport {
    fn fetch(
        &mut self,
        repository: &RepositoryRef,
    ) -> Result<Option<RemoteSnapshot>, TransportError> {
        Ok(self
            .states
            .get(repository)
            .map(|state| RemoteSnapshot::new(state.revision.clone(), state.snapshot.clone())))
    }

    fn commit(
        &mut self,
        repository: &RepositoryRef,
        expected_base: Option<&GitRevision>,
        snapshot: &ControlSnapshot,
        message: &CommitMessage,
    ) -> Result<GitRevision, TransportError> {
        let actual = self
            .states
            .get(repository)
            .map(|state| state.revision.clone());
        let matches = match (expected_base, actual.as_ref()) {
            (None, None) => true,
            (Some(expected), Some(actual)) => expected == actual,
            _ => false,
        };
        if !matches {
            return Err(TransportError::Conflict {
                expected: expected_base.cloned(),
                actual,
            });
        }
        let encoded = snapshot.encode()?;
        let revision = Self::revision_for(repository, expected_base, message, &encoded);
        self.states.insert(
            repository.clone(),
            StoredState {
                revision: revision.clone(),
                snapshot: snapshot.clone(),
            },
        );
        Ok(revision)
    }
}

impl fmt::Display for RemoteSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.revision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::{PrivacyMode, RouteId, RouteRecord, RouteTransport};
    use rf_account::{
        AccountId, AccountPolicy, AdministratorId, DeviceId, DeviceName, DeviceRecord,
        KeyAlgorithm, PolicyRevision, PublicIdentity, SignedPolicyEnvelope, Timestamp,
    };
    use rf_proto::Capability;

    const ACCOUNT: &str = "00112233445566778899aabbccddeeff";
    const DEVICE: &str = "10212233445566778899aabbccddeeff";
    const ADMIN: &str = "30212233445566778899aabbccddeeff";

    fn snapshot(revision: u64) -> ControlSnapshot {
        let policy = SignedPolicyEnvelope::new(
            AccountPolicy::new(
                AccountId::parse(ACCOUNT).unwrap(),
                PolicyRevision::new(revision).unwrap(),
                Timestamp::from_secs(100),
                Timestamp::from_secs(1000),
                AdministratorId::parse(ADMIN).unwrap(),
                [Capability::View].into_iter().collect(),
            )
            .unwrap(),
            b"signature".to_vec(),
        )
        .unwrap();
        let device = DeviceRecord::new(
            DeviceId::parse(DEVICE).unwrap(),
            AccountId::parse(ACCOUNT).unwrap(),
            PublicIdentity::new(KeyAlgorithm::Ed25519, vec![1; 32]).unwrap(),
            DeviceName::new("Workstation").unwrap(),
            Timestamp::from_secs(100),
        )
        .with_capabilities([Capability::View].into_iter().collect());
        let route = RouteRecord::new(
            RouteId::parse("direct").unwrap(),
            DeviceId::parse(DEVICE).unwrap(),
            RouteTransport::Auto,
            None,
            PrivacyMode::Standard,
            true,
        );
        ControlSnapshot::new(
            AccountId::parse(ACCOUNT).unwrap(),
            policy,
            [crate::snapshot::DeviceSnapshot::from_record(&device)],
            [route],
        )
        .unwrap()
    }

    fn repository() -> RepositoryRef {
        RepositoryRef::github("owner", "control", "main").unwrap()
    }

    fn message() -> CommitMessage {
        CommitMessage::new("sync control").unwrap()
    }

    #[test]
    fn commit_and_fetch_roundtrip_with_compare_and_swap() {
        let mut transport = InMemoryGitTransport::new();
        let repo = repository();
        assert!(transport.fetch(&repo).unwrap().is_none());
        let revision = transport
            .commit(&repo, None, &snapshot(1), &message())
            .unwrap();
        let fetched = transport.fetch(&repo).unwrap().unwrap();
        assert_eq!(fetched.revision(), &revision);
        assert_eq!(fetched.snapshot(), &snapshot(1));

        let conflict = transport
            .commit(&repo, None, &snapshot(2), &message())
            .unwrap_err();
        assert!(matches!(
            conflict,
            TransportError::Conflict {
                expected: None,
                actual: Some(_)
            }
        ));
    }

    #[test]
    fn revisions_are_deterministic_and_content_bound() {
        let repo = repository();
        let mut first = InMemoryGitTransport::new();
        let mut second = InMemoryGitTransport::new();
        let one = first.commit(&repo, None, &snapshot(1), &message()).unwrap();
        let two = second
            .commit(&repo, None, &snapshot(1), &message())
            .unwrap();
        assert_eq!(one, two);
        let changed = second
            .commit(&repo, Some(&two), &snapshot(2), &message())
            .unwrap();
        assert_ne!(one, changed);
    }

    #[test]
    fn missing_remote_is_explicit() {
        let mut transport = InMemoryGitTransport::new();
        let repo = repository();
        transport
            .commit(&repo, None, &snapshot(1), &message())
            .unwrap();
        assert!(transport.remove(&repo).is_some());
        assert!(transport.fetch(&repo).unwrap().is_none());
        assert!(transport.head(&repo).is_none());
    }
}
