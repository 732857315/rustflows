use std::collections::{BTreeMap, VecDeque};

use rf_proto::ChannelKind;
use thiserror::Error;

use crate::channel::{CHANNEL_COUNT, ChannelSet, channel_index};
use crate::connection::{
    ConnectionConfig, ConnectionCore, ConnectionError, ConnectionEvent, ConnectionState,
};
use crate::queue::QueueError;
use crate::stream::{StreamError, StreamId, StreamState, StreamTable};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TransportError {
    #[error("transport is not established")]
    NotConnected,
    #[error("transport capacity must be nonzero")]
    InvalidCapacity,
    #[error("outbound queue is backpressured")]
    Backpressure,
    #[error("inbound queue is full")]
    InboundFull,
    #[error("channel queue error: {0}")]
    Queue(#[from] QueueError),
    #[error("stream error: {0}")]
    Stream(#[from] StreamError),
    #[error("connection error: {0}")]
    Connection(#[from] ConnectionError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireEvent {
    Open {
        stream: StreamId,
        kind: ChannelKind,
    },
    Data {
        stream: StreamId,
        kind: ChannelKind,
        offset: u64,
        payload: Vec<u8>,
    },
    Reset {
        stream: StreamId,
        code: u32,
    },
    Close {
        stream: StreamId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundEvent {
    Opened {
        stream: StreamId,
        kind: ChannelKind,
    },
    Data {
        stream: StreamId,
        kind: ChannelKind,
        payload: Vec<u8>,
    },
    Closed {
        stream: StreamId,
    },
    Reset {
        stream: StreamId,
        code: u32,
    },
}

pub trait Transport {
    fn state(&self) -> ConnectionState;
    fn open_stream(&mut self, kind: ChannelKind, now: u64) -> Result<StreamId, TransportError>;
    fn close_stream(&mut self, stream: StreamId, now: u64) -> Result<(), TransportError>;
    fn reset_stream(&mut self, stream: StreamId, code: u32, now: u64)
    -> Result<(), TransportError>;
    fn send(&mut self, stream: StreamId, payload: &[u8], now: u64) -> Result<(), TransportError>;
    fn receive(&mut self, now: u64) -> Result<Option<InboundEvent>, TransportError>;
    fn tick(&mut self, now: u64) -> Vec<ConnectionEvent>;
    fn poll_timeout(&self, now: u64) -> Option<u64>;
    fn queued_bytes(&self, kind: ChannelKind) -> usize;
}

#[derive(Debug, Clone)]
pub struct MemoryTransport {
    core: ConnectionCore,
    streams: StreamTable,
    channels: ChannelSet,
    pending_streams: [VecDeque<StreamId>; CHANNEL_COUNT],
    tx_offsets: BTreeMap<StreamId, u64>,
    outbound: VecDeque<WireEvent>,
    inbound: VecDeque<WireEvent>,
    max_outbound: usize,
    max_inbound: usize,
}

impl MemoryTransport {
    pub fn new(config: ConnectionConfig) -> Result<Self, TransportError> {
        Self::with_capacity(config, 64, 1_024, 1_024)
    }

    pub fn with_capacity(
        config: ConnectionConfig,
        max_streams: usize,
        max_outbound: usize,
        max_inbound: usize,
    ) -> Result<Self, TransportError> {
        if max_outbound == 0 || max_inbound == 0 {
            return Err(TransportError::InvalidCapacity);
        }
        Ok(Self {
            core: ConnectionCore::new(config),
            streams: StreamTable::new(max_streams)?,
            channels: ChannelSet::new(),
            pending_streams: std::array::from_fn(|_| VecDeque::new()),
            tx_offsets: BTreeMap::new(),
            outbound: VecDeque::new(),
            inbound: VecDeque::new(),
            max_outbound,
            max_inbound,
        })
    }

    pub fn establish(&mut self, now: u64) -> Result<(), TransportError> {
        self.core.begin_connect(now)?;
        self.core.begin_handshake(now)?;
        self.core.establish(now)?;
        Ok(())
    }

    pub fn stream_state(&self, stream: StreamId) -> Option<StreamState> {
        self.streams.get(stream).map(|value| value.state())
    }

    pub fn open_stream_count(&self) -> usize {
        self.streams.len()
    }

    pub fn outbound_len(&self) -> usize {
        self.outbound.len()
    }

    pub fn inbound_len(&self) -> usize {
        self.inbound.len()
    }

    pub fn take_outbound(&mut self) -> Option<WireEvent> {
        self.outbound.pop_front()
    }

    pub fn push_inbound(&mut self, event: WireEvent) -> Result<(), TransportError> {
        if self.inbound.len() >= self.max_inbound {
            return Err(TransportError::InboundFull);
        }
        self.inbound.push_back(event);
        Ok(())
    }

    pub fn flush(&mut self) {
        while self.outbound.len() < self.max_outbound {
            let Some(frame) = self.channels.pop() else {
                break;
            };
            let index = channel_index(frame.kind());
            let Some(stream) = self.pending_streams[index].pop_front() else {
                continue;
            };
            let kind = frame.kind();
            let offset = self.tx_offsets.get(&stream).copied().unwrap_or(0);
            let payload = frame.into_payload();
            let next = offset.saturating_add(payload.len() as u64);
            self.tx_offsets.insert(stream, next);
            self.outbound.push_back(WireEvent::Data {
                stream,
                kind,
                offset,
                payload,
            });
        }
    }

    pub fn deliver(
        &mut self,
        event: WireEvent,
        now: u64,
    ) -> Result<Option<InboundEvent>, TransportError> {
        self.core.on_received(now);
        if !matches!(
            self.core.state(),
            ConnectionState::Established | ConnectionState::Draining
        ) {
            return Err(TransportError::NotConnected);
        }
        match event {
            WireEvent::Open { stream, kind } => {
                let opened = self.streams.open_inbound(stream, kind)?;
                if opened {
                    Ok(Some(InboundEvent::Opened { stream, kind }))
                } else {
                    Ok(None)
                }
            }
            WireEvent::Data {
                stream,
                kind,
                offset,
                payload,
            } => {
                let current = self
                    .streams
                    .get(stream)
                    .ok_or(StreamError::Unknown(stream))?;
                if current.kind() != kind {
                    return Err(TransportError::Stream(StreamError::KindMismatch));
                }
                match self.streams.receive(stream, offset, &payload)? {
                    crate::stream::ReceiveOutcome::Delivered(payload) => {
                        Ok(Some(InboundEvent::Data {
                            stream,
                            kind,
                            payload,
                        }))
                    }
                    crate::stream::ReceiveOutcome::Buffered
                    | crate::stream::ReceiveOutcome::Duplicate => Ok(None),
                }
            }
            WireEvent::Reset { stream, code } => {
                if self.streams.reset(stream, code)? {
                    Ok(Some(InboundEvent::Reset { stream, code }))
                } else {
                    Ok(None)
                }
            }
            WireEvent::Close { stream } => {
                if self.streams.close_remote(stream)? {
                    Ok(Some(InboundEvent::Closed { stream }))
                } else {
                    Ok(None)
                }
            }
        }
    }
}

impl Transport for MemoryTransport {
    fn state(&self) -> ConnectionState {
        self.core.state()
    }

    fn open_stream(&mut self, kind: ChannelKind, now: u64) -> Result<StreamId, TransportError> {
        if !self.core.can_send() {
            return Err(TransportError::NotConnected);
        }
        if self.outbound.len() >= self.max_outbound {
            return Err(TransportError::Backpressure);
        }
        let stream = self.streams.open(kind)?;
        self.outbound.push_back(WireEvent::Open { stream, kind });
        self.core.on_sent(now);
        Ok(stream)
    }

    fn close_stream(&mut self, stream: StreamId, now: u64) -> Result<(), TransportError> {
        if !self.core.can_send() {
            return Err(TransportError::NotConnected);
        }
        self.flush();
        if !self.channels.is_empty() || self.outbound.len() >= self.max_outbound {
            return Err(TransportError::Backpressure);
        }
        let changed = self.streams.close_local(stream)?;
        if changed {
            self.outbound.push_back(WireEvent::Close { stream });
        }
        self.core.on_sent(now);
        Ok(())
    }

    fn reset_stream(
        &mut self,
        stream: StreamId,
        code: u32,
        now: u64,
    ) -> Result<(), TransportError> {
        if !self.core.can_send() {
            return Err(TransportError::NotConnected);
        }
        self.flush();
        if !self.channels.is_empty() || self.outbound.len() >= self.max_outbound {
            return Err(TransportError::Backpressure);
        }
        let changed = self.streams.reset(stream, code)?;
        if changed {
            self.outbound.push_back(WireEvent::Reset { stream, code });
        }
        self.core.on_sent(now);
        Ok(())
    }

    fn send(&mut self, stream: StreamId, payload: &[u8], now: u64) -> Result<(), TransportError> {
        if !self.core.can_send() {
            return Err(TransportError::NotConnected);
        }
        let current = self
            .streams
            .get(stream)
            .ok_or(StreamError::Unknown(stream))?;
        match current.state() {
            StreamState::Open | StreamState::RemoteClosed => {}
            StreamState::Reset => {
                return Err(TransportError::Stream(StreamError::Reset(
                    current.reset_code().unwrap_or(0),
                )));
            }
            StreamState::LocalClosed | StreamState::Closed => {
                return Err(TransportError::Stream(StreamError::Closed));
            }
        }
        let kind = current.kind();
        self.channels.push(kind, payload)?;
        self.pending_streams[channel_index(kind)].push_back(stream);
        self.flush();
        self.core.on_sent(now);
        Ok(())
    }

    fn receive(&mut self, now: u64) -> Result<Option<InboundEvent>, TransportError> {
        while let Some(event) = self.inbound.pop_front() {
            if let Some(delivered) = self.deliver(event, now)? {
                return Ok(Some(delivered));
            }
        }
        Ok(None)
    }

    fn tick(&mut self, now: u64) -> Vec<ConnectionEvent> {
        self.core.tick(now)
    }

    fn poll_timeout(&self, now: u64) -> Option<u64> {
        self.core.poll_timeout(now)
    }

    fn queued_bytes(&self, kind: ChannelKind) -> usize {
        self.channels.queued_bytes(kind)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PumpReport {
    pub left_to_right: usize,
    pub right_to_left: usize,
}

#[derive(Debug, Clone)]
pub struct MemoryNetwork {
    left: MemoryTransport,
    right: MemoryTransport,
}

impl MemoryNetwork {
    pub fn new(config: ConnectionConfig) -> Result<Self, TransportError> {
        Ok(Self {
            left: MemoryTransport::new(config)?,
            right: MemoryTransport::new(config)?,
        })
    }

    pub fn with_capacity(
        config: ConnectionConfig,
        max_streams: usize,
        max_outbound: usize,
        max_inbound: usize,
    ) -> Result<Self, TransportError> {
        Ok(Self {
            left: MemoryTransport::with_capacity(config, max_streams, max_outbound, max_inbound)?,
            right: MemoryTransport::with_capacity(config, max_streams, max_outbound, max_inbound)?,
        })
    }

    pub fn connect(&mut self, now: u64) -> Result<(), TransportError> {
        self.left.establish(now)?;
        self.right.establish(now)?;
        Ok(())
    }

    pub fn left(&mut self) -> &mut MemoryTransport {
        &mut self.left
    }

    pub fn right(&mut self) -> &mut MemoryTransport {
        &mut self.right
    }

    pub fn pump(&mut self) -> PumpReport {
        let left_to_right = move_events(&mut self.left, &mut self.right);
        let right_to_left = move_events(&mut self.right, &mut self.left);
        PumpReport {
            left_to_right,
            right_to_left,
        }
    }
}

fn move_events(from: &mut MemoryTransport, to: &mut MemoryTransport) -> usize {
    let mut moved = 0;
    while from.outbound.front().is_some() && to.inbound.len() < to.max_inbound {
        let Some(event) = from.outbound.pop_front() else {
            break;
        };
        to.inbound.push_back(event);
        moved += 1;
    }
    moved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::ConnectionConfig;

    fn config() -> ConnectionConfig {
        ConnectionConfig::new(100, 1_000, 500, 200).unwrap()
    }

    fn network() -> MemoryNetwork {
        let mut network = MemoryNetwork::new(config()).unwrap();
        network.connect(0).unwrap();
        network
    }

    fn open_pair(network: &mut MemoryNetwork, kind: ChannelKind) -> StreamId {
        let stream = network.left().open_stream(kind, 0).unwrap();
        network.pump();
        let event = network.right().receive(0).unwrap();
        assert_eq!(event, Some(InboundEvent::Opened { stream, kind }));
        stream
    }

    #[test]
    fn memory_transport_moves_open_data_and_close() {
        let mut network = network();
        let stream = open_pair(&mut network, ChannelKind::Terminal);
        network.left().send(stream, b"hello", 1).unwrap();
        let report = network.pump();
        assert_eq!(report.left_to_right, 1);
        assert_eq!(
            network.right().receive(2).unwrap(),
            Some(InboundEvent::Data {
                stream,
                kind: ChannelKind::Terminal,
                payload: b"hello".to_vec(),
            })
        );
        network.left().close_stream(stream, 3).unwrap();
        network.pump();
        assert_eq!(
            network.right().receive(4).unwrap(),
            Some(InboundEvent::Closed { stream })
        );
        assert_eq!(
            network.right().stream_state(stream),
            Some(StreamState::RemoteClosed)
        );
        assert!(matches!(
            network.left().send(stream, b"x", 5),
            Err(TransportError::Stream(StreamError::Closed))
        ));
    }

    #[test]
    fn duplicate_open_and_close_events_are_ignored() {
        let mut network = network();
        let stream = network.left().open_stream(ChannelKind::Data, 0).unwrap();
        let open = network.left().take_outbound().unwrap();
        assert!(network.right().deliver(open.clone(), 0).unwrap().is_some());
        assert_eq!(network.right().deliver(open, 1).unwrap(), None);
        network.left().close_stream(stream, 2).unwrap();
        let close = network.left().take_outbound().unwrap();
        assert!(network.right().deliver(close.clone(), 3).unwrap().is_some());
        assert_eq!(network.right().deliver(close, 4).unwrap(), None);
    }

    #[test]
    fn reordering_and_duplicate_data_are_reassembled() {
        let mut network = network();
        let stream = open_pair(&mut network, ChannelKind::File);
        network.left().send(stream, b"aa", 1).unwrap();
        network.left().send(stream, b"bb", 2).unwrap();
        network.left().send(stream, b"cc", 3).unwrap();
        let first = network.left().take_outbound().unwrap();
        let second = network.left().take_outbound().unwrap();
        let third = network.left().take_outbound().unwrap();
        assert_eq!(network.right().deliver(second.clone(), 4).unwrap(), None);
        assert_eq!(network.right().deliver(second, 5).unwrap(), None);
        assert_eq!(
            network.right().deliver(first, 6).unwrap(),
            Some(InboundEvent::Data {
                stream,
                kind: ChannelKind::File,
                payload: b"aabb".to_vec(),
            })
        );
        assert_eq!(
            network.right().deliver(third, 7).unwrap(),
            Some(InboundEvent::Data {
                stream,
                kind: ChannelKind::File,
                payload: b"cc".to_vec(),
            })
        );
    }

    #[test]
    fn closed_streams_reject_late_data_and_resets_are_idempotent() {
        let mut network = network();
        let stream = open_pair(&mut network, ChannelKind::Audio);
        network.right().reset_stream(stream, 9, 1).unwrap();
        let reset = network.right().take_outbound().unwrap();
        assert!(network.left().deliver(reset.clone(), 2).unwrap().is_some());
        assert_eq!(network.left().deliver(reset, 3).unwrap(), None);
        assert_eq!(
            network.left().stream_state(stream),
            Some(StreamState::Reset)
        );
        assert!(matches!(
            network.left().send(stream, b"x", 4),
            Err(TransportError::Stream(StreamError::Reset(9)))
        ));
        let data = WireEvent::Data {
            stream,
            kind: ChannelKind::Audio,
            offset: 0,
            payload: b"x".to_vec(),
        };
        assert!(matches!(
            network.left().deliver(data, 5),
            Err(TransportError::Stream(StreamError::Reset(9)))
        ));
    }

    #[test]
    fn frame_limits_and_backpressure_are_enforced() {
        let mut network = network();
        let stream = open_pair(&mut network, ChannelKind::Input);
        let oversized = vec![0u8; ChannelKind::Input.max_frame_len() as usize + 1];
        assert!(matches!(
            network.left().send(stream, &oversized, 1),
            Err(TransportError::Queue(QueueError::FrameTooLarge { .. }))
        ));
        let mut small = MemoryTransport::with_capacity(config(), 4, 2, 1).unwrap();
        small.establish(0).unwrap();
        let stream = small.open_stream(ChannelKind::Data, 0).unwrap();
        small.send(stream, b"a", 1).unwrap();
        small.send(stream, b"b", 2).unwrap();
        assert_eq!(small.outbound_len(), 2);
        assert_eq!(small.queued_bytes(ChannelKind::Data), 1);
    }

    #[test]
    fn connection_keepalive_and_timeouts_use_caller_time() {
        let mut network = network();
        let events = network.left().tick(100);
        assert_eq!(events, vec![ConnectionEvent::KeepaliveDue { nonce: 0 }]);
        assert_eq!(network.left().poll_timeout(100), Some(200));
        network
            .right()
            .open_stream(ChannelKind::Control, 100)
            .unwrap();
        network.pump();
        assert!(network.left().receive(150).unwrap().is_some());
        assert_eq!(network.left().state(), ConnectionState::Established);
        assert!(
            !network
                .left()
                .tick(1_149)
                .contains(&ConnectionEvent::TimedOut)
        );
        assert!(
            network
                .left()
                .tick(1_150)
                .contains(&ConnectionEvent::TimedOut)
        );
        assert_eq!(network.left().state(), ConnectionState::Failed);
    }
}
