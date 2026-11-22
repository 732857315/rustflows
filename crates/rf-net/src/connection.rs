use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConnectionState {
    Idle,
    Connecting,
    Handshaking,
    Established,
    Draining,
    Closed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ConnectionConfigError {
    #[error("connection timing values must be nonzero")]
    ZeroTiming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionConfig {
    keepalive_interval_ms: u64,
    idle_timeout_ms: u64,
    handshake_timeout_ms: u64,
    drain_timeout_ms: u64,
}

impl ConnectionConfig {
    pub fn new(
        keepalive_interval_ms: u64,
        idle_timeout_ms: u64,
        handshake_timeout_ms: u64,
        drain_timeout_ms: u64,
    ) -> Result<Self, ConnectionConfigError> {
        if keepalive_interval_ms == 0
            || idle_timeout_ms == 0
            || handshake_timeout_ms == 0
            || drain_timeout_ms == 0
        {
            return Err(ConnectionConfigError::ZeroTiming);
        }
        Ok(Self {
            keepalive_interval_ms,
            idle_timeout_ms,
            handshake_timeout_ms,
            drain_timeout_ms,
        })
    }

    pub const fn keepalive_interval_ms(self) -> u64 {
        self.keepalive_interval_ms
    }

    pub const fn idle_timeout_ms(self) -> u64 {
        self.idle_timeout_ms
    }

    pub const fn handshake_timeout_ms(self) -> u64 {
        self.handshake_timeout_ms
    }

    pub const fn drain_timeout_ms(self) -> u64 {
        self.drain_timeout_ms
    }
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            keepalive_interval_ms: 15_000,
            idle_timeout_ms: 45_000,
            handshake_timeout_ms: 20_000,
            drain_timeout_ms: 10_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ConnectionError {
    #[error("invalid connection transition from {from:?} to {to:?}")]
    InvalidTransition {
        from: ConnectionState,
        to: ConnectionState,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionEvent {
    KeepaliveDue { nonce: u64 },
    TimedOut,
    DrainComplete,
}

#[derive(Debug, Clone)]
pub struct ConnectionCore {
    state: ConnectionState,
    config: ConnectionConfig,
    phase_started: Option<u64>,
    last_rx: u64,
    last_tx: u64,
    next_keepalive: u64,
    drain_started: Option<u64>,
    keepalive_nonce: u64,
}

impl ConnectionCore {
    pub fn new(config: ConnectionConfig) -> Self {
        Self {
            state: ConnectionState::Idle,
            config,
            phase_started: None,
            last_rx: 0,
            last_tx: 0,
            next_keepalive: 0,
            drain_started: None,
            keepalive_nonce: 0,
        }
    }

    pub const fn state(&self) -> ConnectionState {
        self.state
    }

    pub const fn config(&self) -> ConnectionConfig {
        self.config
    }

    pub const fn last_received_at(&self) -> u64 {
        self.last_rx
    }

    pub const fn last_sent_at(&self) -> u64 {
        self.last_tx
    }

    pub const fn is_established(&self) -> bool {
        matches!(self.state, ConnectionState::Established)
    }

    pub const fn can_send(&self) -> bool {
        matches!(
            self.state,
            ConnectionState::Established | ConnectionState::Draining
        )
    }

    pub fn begin_connect(&mut self, now: u64) -> Result<(), ConnectionError> {
        self.transition(ConnectionState::Connecting)?;
        self.phase_started = Some(now);
        Ok(())
    }

    pub fn begin_handshake(&mut self, now: u64) -> Result<(), ConnectionError> {
        self.transition(ConnectionState::Handshaking)?;
        self.phase_started = Some(now);
        Ok(())
    }

    pub fn establish(&mut self, now: u64) -> Result<(), ConnectionError> {
        self.transition(ConnectionState::Established)?;
        self.phase_started = None;
        self.last_rx = now;
        self.last_tx = now;
        self.next_keepalive = now.saturating_add(self.config.keepalive_interval_ms);
        Ok(())
    }

    pub fn on_received(&mut self, now: u64) {
        if self.is_established() {
            self.last_rx = now;
        }
    }

    pub fn on_sent(&mut self, now: u64) {
        if self.is_established() {
            self.last_tx = now;
            self.next_keepalive = now.saturating_add(self.config.keepalive_interval_ms);
        }
    }

    pub fn begin_drain(&mut self, now: u64) -> Result<(), ConnectionError> {
        self.transition(ConnectionState::Draining)?;
        self.drain_started = Some(now);
        self.phase_started = None;
        Ok(())
    }

    pub fn close(&mut self) {
        self.state = ConnectionState::Closed;
        self.phase_started = None;
        self.drain_started = None;
    }

    pub fn fail(&mut self) {
        self.state = ConnectionState::Failed;
        self.phase_started = None;
        self.drain_started = None;
    }

    pub fn tick(&mut self, now: u64) -> Vec<ConnectionEvent> {
        let mut events = Vec::new();
        match self.state {
            ConnectionState::Connecting | ConnectionState::Handshaking => {
                let started = self.phase_started.unwrap_or(now);
                if now >= started.saturating_add(self.config.handshake_timeout_ms) {
                    self.state = ConnectionState::Failed;
                    self.phase_started = None;
                    events.push(ConnectionEvent::TimedOut);
                }
            }
            ConnectionState::Established => {
                if now >= self.last_rx.saturating_add(self.config.idle_timeout_ms) {
                    self.state = ConnectionState::Failed;
                    events.push(ConnectionEvent::TimedOut);
                } else if now >= self.next_keepalive {
                    let nonce = self.keepalive_nonce;
                    self.keepalive_nonce = self.keepalive_nonce.saturating_add(1);
                    self.last_tx = now;
                    self.next_keepalive = now.saturating_add(self.config.keepalive_interval_ms);
                    events.push(ConnectionEvent::KeepaliveDue { nonce });
                }
            }
            ConnectionState::Draining => {
                let started = self.drain_started.unwrap_or(now);
                if now >= started.saturating_add(self.config.drain_timeout_ms) {
                    self.state = ConnectionState::Closed;
                    self.drain_started = None;
                    events.push(ConnectionEvent::DrainComplete);
                }
            }
            ConnectionState::Idle | ConnectionState::Closed | ConnectionState::Failed => {}
        }
        events
    }

    pub fn poll_timeout(&self, now: u64) -> Option<u64> {
        let deadline = match self.state {
            ConnectionState::Connecting | ConnectionState::Handshaking => self
                .phase_started
                .map(|started| started.saturating_add(self.config.handshake_timeout_ms)),
            ConnectionState::Established => Some(
                self.last_rx
                    .saturating_add(self.config.idle_timeout_ms)
                    .min(self.next_keepalive),
            ),
            ConnectionState::Draining => self
                .drain_started
                .map(|started| started.saturating_add(self.config.drain_timeout_ms)),
            ConnectionState::Idle | ConnectionState::Closed | ConnectionState::Failed => None,
        };
        deadline.map(|at| at.max(now))
    }

    fn transition(&mut self, to: ConnectionState) -> Result<(), ConnectionError> {
        let allowed = matches!(
            (self.state, to),
            (ConnectionState::Idle, ConnectionState::Connecting)
                | (ConnectionState::Connecting, ConnectionState::Handshaking)
                | (ConnectionState::Handshaking, ConnectionState::Established)
                | (ConnectionState::Established, ConnectionState::Draining)
        );
        if allowed {
            self.state = to;
            Ok(())
        } else {
            Err(ConnectionError::InvalidTransition {
                from: self.state,
                to,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ConnectionConfig {
        ConnectionConfig::new(100, 300, 200, 50).unwrap()
    }

    #[test]
    fn lifecycle_transitions_are_strict() {
        let mut core = ConnectionCore::new(config());
        assert!(core.establish(0).is_err());
        core.begin_connect(0).unwrap();
        assert!(core.begin_connect(1).is_err());
        core.begin_handshake(10).unwrap();
        core.establish(20).unwrap();
        assert!(core.can_send());
        core.begin_drain(30).unwrap();
        assert!(core.can_send());
        core.close();
        assert_eq!(core.state(), ConnectionState::Closed);
    }

    #[test]
    fn keepalive_is_due_and_resets_when_sending() {
        let mut core = ConnectionCore::new(config());
        core.begin_connect(0).unwrap();
        core.begin_handshake(0).unwrap();
        core.establish(0).unwrap();
        assert!(core.tick(99).is_empty());
        assert_eq!(
            core.tick(100),
            vec![ConnectionEvent::KeepaliveDue { nonce: 0 }]
        );
        core.on_sent(150);
        assert!(core.tick(200).is_empty());
        assert_eq!(
            core.tick(250),
            vec![ConnectionEvent::KeepaliveDue { nonce: 1 }]
        );
    }

    #[test]
    fn idle_timeout_uses_caller_time_and_receive_resets_it() {
        let mut core = ConnectionCore::new(config());
        core.begin_connect(0).unwrap();
        core.begin_handshake(0).unwrap();
        core.establish(0).unwrap();
        core.on_received(200);
        assert!(!core.tick(499).contains(&ConnectionEvent::TimedOut));
        assert_eq!(core.tick(500), vec![ConnectionEvent::TimedOut]);
        assert_eq!(core.state(), ConnectionState::Failed);
    }

    #[test]
    fn handshake_and_drain_timeouts_are_reported() {
        let mut core = ConnectionCore::new(config());
        core.begin_connect(10).unwrap();
        assert_eq!(core.poll_timeout(10), Some(210));
        assert_eq!(core.tick(210), vec![ConnectionEvent::TimedOut]);
        let mut core = ConnectionCore::new(config());
        core.begin_connect(0).unwrap();
        core.begin_handshake(0).unwrap();
        core.establish(0).unwrap();
        core.begin_drain(10).unwrap();
        assert_eq!(core.poll_timeout(10), Some(60));
        assert_eq!(core.tick(60), vec![ConnectionEvent::DrainComplete]);
        assert_eq!(core.state(), ConnectionState::Closed);
    }

    #[test]
    fn config_rejects_zero_and_exposes_values() {
        assert_eq!(
            ConnectionConfig::new(0, 1, 1, 1),
            Err(ConnectionConfigError::ZeroTiming)
        );
        let config = config();
        assert_eq!(config.keepalive_interval_ms(), 100);
        assert_eq!(config.idle_timeout_ms(), 300);
        assert_eq!(config.handshake_timeout_ms(), 200);
        assert_eq!(config.drain_timeout_ms(), 50);
    }
}
