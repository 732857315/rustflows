#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use rf_ssh::{
    AgentForwarding, AuthMethod, CloseOutcome, ExitStatus, HostKey, HostKeyRejection, HostKeyType,
    HostKeyVerdict, HostPort, OpenSshCommand, OpenSshLauncher, PivotAllowlist, PivotError,
    ProcessHandle, ProcessSpawner, ProcessSpec, ProcessTransport, RelayEndpoint, RelayPath,
    ResizeOutcome, SessionCommand, SessionFailure, SessionSpec, SessionState, SpawnError,
    SshConfig, SshEndpoint, SshPath, SshSession, SshTransport, TargetEndpoint, TransportError,
    TrustStore,
};
use rf_terminal::TerminalSize;

#[derive(Debug, Default)]
struct ProcessRecord {
    written: Vec<u8>,
    resizes: Vec<TerminalSize>,
    terminated: bool,
}

#[derive(Debug, Clone, Default)]
struct FakeProcess {
    record: Arc<Mutex<ProcessRecord>>,
    closed: bool,
}

impl ProcessHandle for FakeProcess {
    fn write_stdin(&mut self, bytes: &[u8]) -> Result<usize, TransportError> {
        if self.closed {
            return Err(TransportError::Closed);
        }
        self.record.lock().unwrap().written.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn read_stdout(&mut self, _buffer: &mut [u8]) -> Result<usize, TransportError> {
        Ok(0)
    }

    fn resize_pty(&mut self, size: TerminalSize) -> Result<(), TransportError> {
        if self.closed {
            return Err(TransportError::Closed);
        }
        self.record.lock().unwrap().resizes.push(size);
        Ok(())
    }

    fn terminate(&mut self) -> Result<(), TransportError> {
        self.closed = true;
        self.record.lock().unwrap().terminated = true;
        Ok(())
    }

    fn try_wait(&mut self) -> Result<Option<ExitStatus>, TransportError> {
        Ok(if self.closed {
            Some(ExitStatus {
                code: Some(0),
                success: true,
            })
        } else {
            None
        })
    }

    fn wait(&mut self) -> Result<ExitStatus, TransportError> {
        Ok(ExitStatus {
            code: Some(0),
            success: true,
        })
    }
}

#[derive(Debug, Clone, Default)]
struct FakeSpawner {
    specs: Arc<Mutex<Vec<ProcessSpec>>>,
    record: Arc<Mutex<ProcessRecord>>,
}

impl ProcessSpawner for FakeSpawner {
    fn spawn(&mut self, spec: &ProcessSpec) -> Result<Box<dyn ProcessHandle>, SpawnError> {
        self.specs.lock().unwrap().push(spec.clone());
        Ok(Box::new(FakeProcess {
            record: Arc::clone(&self.record),
            closed: false,
        }))
    }
}

fn config() -> SshConfig {
    SshConfig::new(
        SshEndpoint::new("alice", "example.com", 2222).unwrap(),
        AuthMethod::PublicKey {
            identity_file: None,
        },
    )
    .unwrap()
}

fn direct_spec() -> SessionSpec {
    SessionSpec::new(config(), SshPath::Direct).unwrap()
}

#[test]
fn launcher_passes_argv_and_drives_fake_process() {
    let mut launcher = OpenSshLauncher::new(FakeSpawner::default());
    let command = OpenSshCommand::direct(&config()).unwrap();
    let expected = command.args().to_vec();
    let mut transport = launcher.launch(&command).unwrap();

    let specs = launcher.spawner().specs.lock().unwrap();
    assert_eq!(specs.len(), 1);
    assert!(specs[0].pty());
    assert_eq!(specs[0].program(), "ssh");
    assert_eq!(specs[0].args(), expected.as_slice());
    drop(specs);

    let size = TerminalSize::new(40, 120).unwrap();
    assert_eq!(transport.send(b"echo ok\n").unwrap(), 8);
    transport.resize(size).unwrap();
    transport.close().unwrap();
    assert!(transport.is_closed());
    assert_eq!(transport.send(b"x"), Err(TransportError::Closed));
    assert_eq!(transport.resize(size), Err(TransportError::Closed));
    assert!(transport.close().is_ok());

    let record = launcher.spawner().record.lock().unwrap();
    assert_eq!(record.written, b"echo ok\n");
    assert_eq!(record.resizes, vec![size]);
    assert!(record.terminated);
}

#[test]
fn command_has_no_weak_or_shell_options() {
    let command = OpenSshCommand::direct(&config()).unwrap();
    assert!(
        command
            .args()
            .contains(&"StrictHostKeyChecking=yes".to_string())
    );
    assert!(
        !command
            .args()
            .iter()
            .any(|argument| argument.contains("StrictHostKeyChecking=no"))
    );
    assert!(!command.args().iter().any(|argument| argument.contains(' ')));
    assert!(
        !command
            .args()
            .iter()
            .any(|argument| argument.contains('\n'))
    );
    assert_eq!(command.destination_arg(), Some("alice@example.com"));
    assert!(
        command
            .args()
            .contains(&"ClearAllForwardings=yes".to_string())
    );
    assert!(command.args().contains(&"ForwardAgent=no".to_string()));
    assert!(command.args().contains(&"ForwardX11=no".to_string()));
}

#[test]
fn trust_store_unknown_and_changed_are_distinct() {
    let mut store = TrustStore::new();
    let host = HostPort::new("Example.COM", 22).unwrap();
    let key = HostKey::new(HostKeyType::Ed25519, vec![1; 32]).unwrap();
    let other = HostKey::new(HostKeyType::Ed25519, vec![2; 32]).unwrap();
    assert_eq!(store.check(&host, &key), HostKeyVerdict::Unknown);
    assert_eq!(store.authorize(&host, &key), Err(HostKeyRejection::Unknown));
    store.add(host.clone(), key.clone()).unwrap();
    assert_eq!(store.check(&host, &key), HostKeyVerdict::Trusted);
    assert_eq!(store.check(&host, &other), HostKeyVerdict::Changed);
    assert_eq!(
        store.authorize(&host, &other),
        Err(HostKeyRejection::Changed)
    );
    let other_port = HostPort::new("example.com", 2222).unwrap();
    assert_eq!(store.check(&other_port, &key), HostKeyVerdict::Unknown);
    let rsa = HostKey::new(HostKeyType::Rsa, vec![3; 8]).unwrap();
    assert!(store.add(host.clone(), rsa.clone()).unwrap());
    assert_eq!(store.check(&host, &rsa), HostKeyVerdict::Trusted);
    assert!(store.remove(&host, &rsa));
    assert_eq!(store.check(&host, &rsa), HostKeyVerdict::Changed);
    assert!(store.remove(&host, &key));
    assert_eq!(store.check(&host, &key), HostKeyVerdict::Unknown);
}

#[test]
fn relay_allowlist_blocks_remote_pivots_and_wrong_ports() {
    assert_eq!(
        RelayEndpoint::new("0.0.0.0", 2222),
        Err(PivotError::RelayNotLoopback)
    );
    assert_eq!(
        RelayEndpoint::new("localhost", 2222),
        Err(PivotError::RelayNotLoopback)
    );
    let relay = RelayEndpoint::new("127.0.0.1", 2222).unwrap();
    let target = TargetEndpoint::new("example.com", 2222).unwrap();
    let mut allowlist = PivotAllowlist::new();
    allowlist
        .allow_relay(HostPort::new("127.0.0.1", 2222).unwrap())
        .unwrap();
    allowlist
        .allow_target(HostPort::new("example.com", 2222).unwrap())
        .unwrap();

    let path = RelayPath::new(
        relay.clone(),
        target,
        allowlist.clone(),
        AgentForwarding::Disabled,
    )
    .unwrap();
    assert_eq!(path.authorize_pivot(), Ok(()));
    assert_eq!(path.authorize_agent_forwarding(), Ok(()));

    let wrong_port = TargetEndpoint::new("example.com", 22).unwrap();
    assert_eq!(
        RelayPath::new(
            relay.clone(),
            wrong_port,
            allowlist.clone(),
            AgentForwarding::Disabled
        ),
        Err(PivotError::TargetNotAllowed)
    );
    let remote_target = TargetEndpoint::new("10.0.0.5", 22).unwrap();
    assert_eq!(
        RelayPath::new(relay, remote_target, allowlist, AgentForwarding::Disabled),
        Err(PivotError::TargetNotAllowed)
    );

    let command = OpenSshCommand::build(&config(), &SshPath::RustFlowsRelay(path));
    assert!(command.is_err());
}

#[test]
fn session_state_resize_and_close_flow() {
    let mut session = SshSession::new(direct_spec(), TerminalSize::new(24, 80).unwrap()).unwrap();
    let first = TerminalSize::new(30, 100).unwrap();
    let second = TerminalSize::new(31, 101).unwrap();
    assert_eq!(session.resize(first).unwrap(), ResizeOutcome::Queued);
    assert_eq!(session.resize(first).unwrap(), ResizeOutcome::Unchanged);
    assert_eq!(session.resize(second).unwrap(), ResizeOutcome::Queued);
    assert_eq!(
        session.take_commands(),
        vec![SessionCommand::Resize(second)]
    );

    session.begin_connect().unwrap();
    assert!(session.on_authenticated().is_err());
    session.on_transport_ready().unwrap();
    session.on_authenticated().unwrap();
    assert_eq!(session.state(), SessionState::Open);
    assert_eq!(session.take_commands(), vec![SessionCommand::Open]);
    assert!(session.resize(TerminalSize::new(50, 150).unwrap()).is_ok());
    assert_eq!(session.resize(second).unwrap(), ResizeOutcome::Queued);

    session.request_close().unwrap();
    assert_eq!(session.state(), SessionState::Closing);
    assert!(session.resize(second).is_err());
    assert_eq!(
        session.request_close().unwrap(),
        CloseOutcome::AlreadyClosing
    );
    session.on_transport_closed();
    assert_eq!(session.state(), SessionState::Closed);
    assert_eq!(
        session.request_close().unwrap(),
        CloseOutcome::AlreadyClosed
    );
    assert!(session.begin_connect().is_err());
}

#[test]
fn session_failure_is_sticky_and_clears_commands() {
    let mut session = SshSession::new(direct_spec(), TerminalSize::new(10, 40).unwrap()).unwrap();
    session.resize(TerminalSize::new(20, 60).unwrap()).unwrap();
    session.fail(SessionFailure::Authentication).unwrap();
    assert_eq!(session.state(), SessionState::Failed);
    assert_eq!(session.failure(), Some(SessionFailure::Authentication));
    assert_eq!(session.pending_commands(), 0);
    assert!(session.request_close().is_err());
    assert!(session.resize(TerminalSize::new(20, 60).unwrap()).is_err());
}

#[test]
fn session_spec_rejects_relay_target_mismatch() {
    let mut allowlist = PivotAllowlist::new();
    allowlist
        .allow_relay(HostPort::new("127.0.0.1", 2222).unwrap())
        .unwrap();
    allowlist
        .allow_target(HostPort::new("example.com", 22).unwrap())
        .unwrap();
    let relay = RelayEndpoint::new("127.0.0.1", 2222).unwrap();
    let target = TargetEndpoint::new("example.com", 22).unwrap();
    let path = RelayPath::new(relay, target, allowlist, AgentForwarding::Disabled).unwrap();
    assert!(SessionSpec::new(config(), SshPath::RustFlowsRelay(path)).is_err());
}

#[test]
fn process_transport_and_fake_are_consistent() {
    let record = Arc::new(Mutex::new(ProcessRecord::default()));
    let process = FakeProcess {
        record: Arc::clone(&record),
        closed: false,
    };
    let mut transport = ProcessTransport::new(process);
    let size = TerminalSize::new(25, 81).unwrap();
    assert_eq!(transport.send(b"abc").unwrap(), 3);
    transport.resize(size).unwrap();
    assert!(!transport.is_closed());
    transport.close().unwrap();
    assert!(transport.is_closed());
    assert!(transport.send(b"x").is_err());
    let record = record.lock().unwrap();
    assert_eq!(record.written, b"abc");
    assert_eq!(record.resizes, vec![size]);
    assert!(record.terminated);
}
