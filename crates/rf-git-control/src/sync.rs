use rf_account::{AccountId, PolicyRevision};

use crate::command::CommitMessage;
use crate::repository::{GitRevision, RepositoryRef};
use crate::snapshot::ControlSnapshot;
use crate::transport::{GitTransport, TransportError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncState {
    repository: RepositoryRef,
    account: AccountId,
    revision: Option<GitRevision>,
    policy_revision: Option<PolicyRevision>,
}

impl SyncState {
    pub fn repository(&self) -> &RepositoryRef {
        &self.repository
    }

    pub const fn account(&self) -> AccountId {
        self.account
    }

    pub fn revision(&self) -> Option<&GitRevision> {
        self.revision.as_ref()
    }

    pub const fn policy_revision(&self) -> Option<PolicyRevision> {
        self.policy_revision
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncResult {
    NoRemote,
    UpToDate {
        revision: GitRevision,
    },
    Fetched {
        revision: GitRevision,
        snapshot: Box<ControlSnapshot>,
    },
    Pushed {
        revision: GitRevision,
        previous: Option<GitRevision>,
    },
}

impl SyncResult {
    pub fn revision(&self) -> Option<&GitRevision> {
        match self {
            SyncResult::NoRemote => None,
            SyncResult::UpToDate { revision }
            | SyncResult::Fetched { revision, .. }
            | SyncResult::Pushed { revision, .. } => Some(revision),
        }
    }

    pub fn snapshot(&self) -> Option<&ControlSnapshot> {
        match self {
            SyncResult::Fetched { snapshot, .. } => Some(snapshot),
            _ => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("remote repository is missing after a known synchronization")]
    RemoteMissing,
    #[error("snapshot belongs to account {actual}, expected {expected}")]
    AccountMismatch {
        expected: AccountId,
        actual: AccountId,
    },
    #[error("remote policy revision {remote} is older than known revision {known}")]
    RemoteRollback {
        known: PolicyRevision,
        remote: PolicyRevision,
    },
    #[error("local policy revision {offered} is older than known revision {known}")]
    LocalRollback {
        known: PolicyRevision,
        offered: PolicyRevision,
    },
    #[error("base revision conflict: expected {expected:?}, actual {actual:?}")]
    BaseRevisionConflict {
        expected: Option<GitRevision>,
        actual: Option<GitRevision>,
    },
    #[error(transparent)]
    Transport(#[from] TransportError),
}

#[derive(Debug, Clone)]
pub struct SnapshotSync {
    state: SyncState,
}

impl SnapshotSync {
    pub fn new(repository: RepositoryRef, account: AccountId) -> Self {
        SnapshotSync {
            state: SyncState {
                repository,
                account,
                revision: None,
                policy_revision: None,
            },
        }
    }

    pub fn state(&self) -> &SyncState {
        &self.state
    }

    pub fn pull(&mut self, transport: &mut impl GitTransport) -> Result<SyncResult, SyncError> {
        let remote = transport.fetch(&self.state.repository)?;
        let Some(remote) = remote else {
            if self.state.revision.is_some() {
                return Err(SyncError::RemoteMissing);
            }
            return Ok(SyncResult::NoRemote);
        };
        let actual_account = remote.snapshot().account();
        if actual_account != self.state.account {
            return Err(SyncError::AccountMismatch {
                expected: self.state.account,
                actual: actual_account,
            });
        }
        if self.state.revision.as_ref() == Some(remote.revision()) {
            return Ok(SyncResult::UpToDate {
                revision: remote.revision().clone(),
            });
        }
        let remote_policy = remote.snapshot().policy_value().revision();
        if let Some(known) = self.state.policy_revision
            && remote_policy < known
        {
            return Err(SyncError::RemoteRollback {
                known,
                remote: remote_policy,
            });
        }
        self.state.revision = Some(remote.revision().clone());
        self.state.policy_revision = Some(remote_policy);
        Ok(SyncResult::Fetched {
            revision: remote.revision().clone(),
            snapshot: Box::new(remote.snapshot().clone()),
        })
    }

    pub fn push(
        &mut self,
        transport: &mut impl GitTransport,
        snapshot: &ControlSnapshot,
        message: &CommitMessage,
    ) -> Result<SyncResult, SyncError> {
        if snapshot.account() != self.state.account {
            return Err(SyncError::AccountMismatch {
                expected: self.state.account,
                actual: snapshot.account(),
            });
        }
        let offered = snapshot.policy_value().revision();
        if let Some(known) = self.state.policy_revision
            && offered < known
        {
            return Err(SyncError::LocalRollback { known, offered });
        }
        let previous = self.state.revision.clone();
        let revision =
            match transport.commit(&self.state.repository, previous.as_ref(), snapshot, message) {
                Ok(revision) => revision,
                Err(TransportError::Conflict { expected, actual }) => {
                    return Err(SyncError::BaseRevisionConflict { expected, actual });
                }
                Err(error) => return Err(SyncError::Transport(error)),
            };
        self.state.revision = Some(revision.clone());
        self.state.policy_revision = Some(offered);
        Ok(SyncResult::Pushed { revision, previous })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::{PrivacyMode, RouteId, RouteRecord, RouteTransport};
    use crate::snapshot::DeviceSnapshot;
    use crate::transport::InMemoryGitTransport;
    use rf_account::{
        AccountPolicy, AdministratorId, DeviceId, DeviceName, DeviceRecord, KeyAlgorithm,
        PublicIdentity, SignedPolicyEnvelope, Timestamp,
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
            [DeviceSnapshot::from_record(&device)],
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

    fn new_sync() -> SnapshotSync {
        SnapshotSync::new(repository(), AccountId::parse(ACCOUNT).unwrap())
    }

    #[test]
    fn pull_and_push_track_base_and_policy_revision() {
        let mut transport = InMemoryGitTransport::new();
        let mut sync = new_sync();
        assert_eq!(sync.pull(&mut transport).unwrap(), SyncResult::NoRemote);

        let pushed = sync.push(&mut transport, &snapshot(2), &message()).unwrap();
        assert_eq!(
            sync.state().policy_revision(),
            Some(PolicyRevision::new(2).unwrap())
        );
        assert_eq!(
            sync.pull(&mut transport).unwrap(),
            SyncResult::UpToDate {
                revision: pushed.revision().unwrap().clone()
            }
        );

        let mut other = new_sync();
        let fetched = other.pull(&mut transport).unwrap();
        assert!(matches!(fetched, SyncResult::Fetched { .. }));
        assert_eq!(
            other.state().policy_revision(),
            Some(PolicyRevision::new(2).unwrap())
        );
    }

    #[test]
    fn base_revision_conflict_preserves_state() {
        let mut transport = InMemoryGitTransport::new();
        let mut first = new_sync();
        let mut second = new_sync();
        first
            .push(&mut transport, &snapshot(1), &message())
            .unwrap();
        let known = first.state().revision().unwrap().clone();
        second.pull(&mut transport).unwrap();

        first
            .push(&mut transport, &snapshot(2), &message())
            .unwrap();
        let actual = first.state().revision().cloned();
        let error = second
            .push(&mut transport, &snapshot(3), &message())
            .unwrap_err();
        assert!(matches!(
            error,
            SyncError::BaseRevisionConflict {
                expected,
                actual: Some(actual_revision),
            } if expected == Some(known) && actual.as_ref() == Some(&actual_revision)
        ));
    }

    #[test]
    fn remote_and_local_rollbacks_are_rejected() {
        let mut transport = InMemoryGitTransport::new();
        let mut sync = new_sync();
        sync.push(&mut transport, &snapshot(2), &message()).unwrap();
        let head = sync.state().revision().unwrap().clone();

        let error = sync
            .push(&mut transport, &snapshot(1), &message())
            .unwrap_err();
        assert!(matches!(
            error,
            SyncError::LocalRollback { known, offered }
                if known == PolicyRevision::new(2).unwrap()
                    && offered == PolicyRevision::new(1).unwrap()
        ));

        transport
            .commit(&repository(), Some(&head), &snapshot(1), &message())
            .unwrap();
        let error = sync.pull(&mut transport).unwrap_err();
        assert!(matches!(
            error,
            SyncError::RemoteRollback { known, remote }
                if known == PolicyRevision::new(2).unwrap()
                    && remote == PolicyRevision::new(1).unwrap()
        ));
    }

    #[test]
    fn account_mismatch_is_rejected() {
        let mut transport = InMemoryGitTransport::new();
        let mut owner = new_sync();
        owner
            .push(&mut transport, &snapshot(1), &message())
            .unwrap();
        let mut foreign = SnapshotSync::new(
            repository(),
            AccountId::parse("ff112233445566778899aabbccddeeff").unwrap(),
        );
        assert!(matches!(
            foreign.pull(&mut transport).unwrap_err(),
            SyncError::AccountMismatch { .. }
        ));
    }
}
