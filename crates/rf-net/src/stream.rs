use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fmt;
use std::num::NonZeroU64;

use rf_proto::ChannelKind;
use thiserror::Error;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StreamId(NonZeroU64);

impl StreamId {
    pub fn new(raw: u64) -> Result<Self, StreamError> {
        NonZeroU64::new(raw).map(Self).ok_or(StreamError::ZeroId)
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Debug for StreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StreamId({})", self.get())
    }
}

impl fmt::Display for StreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.get())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamState {
    Open,
    LocalClosed,
    RemoteClosed,
    Closed,
    Reset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiveOutcome {
    Delivered(Vec<u8>),
    Buffered,
    Duplicate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum StreamError {
    #[error("stream id must not be zero")]
    ZeroId,
    #[error("stream {0:?} already exists")]
    AlreadyOpen(StreamId),
    #[error("stream {0:?} is unknown")]
    Unknown(StreamId),
    #[error("stream limit {0} reached")]
    StreamLimit(usize),
    #[error("stream id space exhausted")]
    IdExhausted,
    #[error("stream kind does not match the existing stream")]
    KindMismatch,
    #[error("stream is closed")]
    Closed,
    #[error("stream was reset with code {0}")]
    Reset(u32),
    #[error("stream limits must be nonzero")]
    InvalidLimits,
    #[error("frame of {len} bytes exceeds stream limit {max}")]
    FrameTooLarge { len: usize, max: usize },
    #[error("data offset overflow")]
    OffsetOverflow,
    #[error("reorder buffer limit exceeded")]
    ReorderOverflow,
    #[error("overlapping out-of-order data at offset {0}")]
    Overlap(u64),
    #[error("remote close while {missing_chunks} reordered chunks are missing")]
    GapBeforeClose { missing_chunks: usize },
    #[error("invalid stream transition")]
    InvalidTransition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamLimits {
    max_frame_len: usize,
    max_reorder_bytes: usize,
    max_reorder_chunks: usize,
}

impl StreamLimits {
    pub fn new(
        max_frame_len: usize,
        max_reorder_bytes: usize,
        max_reorder_chunks: usize,
    ) -> Result<Self, StreamError> {
        if max_frame_len == 0 || max_reorder_bytes == 0 || max_reorder_chunks == 0 {
            return Err(StreamError::InvalidLimits);
        }
        Ok(Self {
            max_frame_len,
            max_reorder_bytes,
            max_reorder_chunks,
        })
    }

    pub fn for_channel(kind: ChannelKind) -> Self {
        let frame = kind.max_frame_len() as usize;
        Self {
            max_frame_len: frame,
            max_reorder_bytes: frame.saturating_mul(4).max(64 * 1024),
            max_reorder_chunks: 64,
        }
    }

    pub const fn max_frame_len(self) -> usize {
        self.max_frame_len
    }

    pub const fn max_reorder_bytes(self) -> usize {
        self.max_reorder_bytes
    }

    pub const fn max_reorder_chunks(self) -> usize {
        self.max_reorder_chunks
    }
}

#[derive(Debug, Clone)]
pub struct Stream {
    id: StreamId,
    kind: ChannelKind,
    state: StreamState,
    next_rx_offset: u64,
    reorder: BTreeMap<u64, Vec<u8>>,
    reorder_bytes: usize,
    limits: StreamLimits,
    reset_code: Option<u32>,
}

impl Stream {
    pub fn new(id: StreamId, kind: ChannelKind) -> Self {
        Self {
            id,
            kind,
            state: StreamState::Open,
            next_rx_offset: 0,
            reorder: BTreeMap::new(),
            reorder_bytes: 0,
            limits: StreamLimits::for_channel(kind),
            reset_code: None,
        }
    }

    pub fn with_limits(id: StreamId, kind: ChannelKind, limits: StreamLimits) -> Self {
        Self {
            id,
            kind,
            state: StreamState::Open,
            next_rx_offset: 0,
            reorder: BTreeMap::new(),
            reorder_bytes: 0,
            limits,
            reset_code: None,
        }
    }

    pub const fn id(&self) -> StreamId {
        self.id
    }

    pub const fn kind(&self) -> ChannelKind {
        self.kind
    }

    pub const fn state(&self) -> StreamState {
        self.state
    }

    pub const fn next_rx_offset(&self) -> u64 {
        self.next_rx_offset
    }

    pub fn reorder_chunks(&self) -> usize {
        self.reorder.len()
    }

    pub const fn reorder_bytes(&self) -> usize {
        self.reorder_bytes
    }

    pub const fn reset_code(&self) -> Option<u32> {
        self.reset_code
    }

    pub const fn limits(&self) -> StreamLimits {
        self.limits
    }

    pub fn receive(&mut self, offset: u64, payload: &[u8]) -> Result<ReceiveOutcome, StreamError> {
        match self.state {
            StreamState::Reset => return Err(StreamError::Reset(self.reset_code.unwrap_or(0))),
            StreamState::RemoteClosed | StreamState::Closed => return Err(StreamError::Closed),
            StreamState::Open | StreamState::LocalClosed => {}
        }
        if payload.len() > self.limits.max_frame_len {
            return Err(StreamError::FrameTooLarge {
                len: payload.len(),
                max: self.limits.max_frame_len,
            });
        }
        let end = offset
            .checked_add(payload.len() as u64)
            .ok_or(StreamError::OffsetOverflow)?;
        if end <= self.next_rx_offset {
            return Ok(ReceiveOutcome::Duplicate);
        }
        let (offset, payload) = if offset < self.next_rx_offset {
            let skip = (self.next_rx_offset - offset) as usize;
            (self.next_rx_offset, &payload[skip..])
        } else {
            (offset, payload)
        };
        if offset == self.next_rx_offset {
            let mut delivered = Vec::with_capacity(payload.len());
            delivered.extend_from_slice(payload);
            let mut next = end;
            while let Some(chunk) = self.reorder.remove(&next) {
                self.reorder_bytes = self.reorder_bytes.saturating_sub(chunk.len());
                next = next.saturating_add(chunk.len() as u64);
                delivered.extend_from_slice(&chunk);
            }
            self.next_rx_offset = next;
            return Ok(ReceiveOutcome::Delivered(delivered));
        }
        if self.reorder.contains_key(&offset) {
            return Ok(ReceiveOutcome::Duplicate);
        }
        if let Some((previous_offset, previous)) = self.reorder.range(..offset).next_back() {
            let previous_end = previous_offset.saturating_add(previous.len() as u64);
            if previous_end > offset {
                return Err(StreamError::Overlap(offset));
            }
        }
        if let Some((next_offset, _)) = self.reorder.range(offset..).next()
            && end > *next_offset
        {
            return Err(StreamError::Overlap(offset));
        }
        if self.reorder.len() >= self.limits.max_reorder_chunks
            || self.reorder_bytes.saturating_add(payload.len()) > self.limits.max_reorder_bytes
        {
            return Err(StreamError::ReorderOverflow);
        }
        self.reorder_bytes = self.reorder_bytes.saturating_add(payload.len());
        self.reorder.insert(offset, payload.to_vec());
        Ok(ReceiveOutcome::Buffered)
    }

    pub fn close_local(&mut self) -> Result<bool, StreamError> {
        match self.state {
            StreamState::Open => {
                self.state = StreamState::LocalClosed;
                Ok(true)
            }
            StreamState::RemoteClosed => {
                self.state = StreamState::Closed;
                Ok(true)
            }
            StreamState::LocalClosed | StreamState::Closed => Ok(false),
            StreamState::Reset => Err(StreamError::Reset(self.reset_code.unwrap_or(0))),
        }
    }

    pub fn close_remote(&mut self) -> Result<bool, StreamError> {
        match self.state {
            StreamState::Reset => return Err(StreamError::Reset(self.reset_code.unwrap_or(0))),
            StreamState::RemoteClosed | StreamState::Closed => return Ok(false),
            StreamState::Open | StreamState::LocalClosed => {}
        }
        if !self.reorder.is_empty() {
            return Err(StreamError::GapBeforeClose {
                missing_chunks: self.reorder.len(),
            });
        }
        self.state = if matches!(self.state, StreamState::LocalClosed) {
            StreamState::Closed
        } else {
            StreamState::RemoteClosed
        };
        Ok(true)
    }

    pub fn reset(&mut self, code: u32) -> Result<bool, StreamError> {
        if matches!(self.state, StreamState::Reset) {
            return Ok(false);
        }
        self.state = StreamState::Reset;
        self.reset_code = Some(code);
        self.reorder.clear();
        self.reorder_bytes = 0;
        Ok(true)
    }
}

#[derive(Debug, Clone)]
pub struct StreamTable {
    streams: BTreeMap<StreamId, Stream>,
    max_streams: usize,
    next_id: u64,
}

impl StreamTable {
    pub fn new(max_streams: usize) -> Result<Self, StreamError> {
        if max_streams == 0 {
            return Err(StreamError::StreamLimit(0));
        }
        Ok(Self {
            streams: BTreeMap::new(),
            max_streams,
            next_id: 1,
        })
    }

    pub const fn max_streams(&self) -> usize {
        self.max_streams
    }

    pub fn len(&self) -> usize {
        self.streams.len()
    }

    pub fn is_empty(&self) -> bool {
        self.streams.is_empty()
    }

    pub fn get(&self, id: StreamId) -> Option<&Stream> {
        self.streams.get(&id)
    }

    pub fn get_mut(&mut self, id: StreamId) -> Option<&mut Stream> {
        self.streams.get_mut(&id)
    }

    pub fn open(&mut self, kind: ChannelKind) -> Result<StreamId, StreamError> {
        if self.streams.len() >= self.max_streams {
            return Err(StreamError::StreamLimit(self.max_streams));
        }
        loop {
            let raw = self.next_id;
            self.next_id = raw.checked_add(1).ok_or(StreamError::IdExhausted)?;
            if raw == 0 {
                continue;
            }
            let id = StreamId::new(raw)?;
            if let Entry::Vacant(entry) = self.streams.entry(id) {
                entry.insert(Stream::new(id, kind));
                return Ok(id);
            }
        }
    }

    pub fn open_inbound(&mut self, id: StreamId, kind: ChannelKind) -> Result<bool, StreamError> {
        if let Some(existing) = self.streams.get(&id) {
            if existing.kind == kind {
                return Ok(false);
            }
            return Err(StreamError::KindMismatch);
        }
        if self.streams.len() >= self.max_streams {
            return Err(StreamError::StreamLimit(self.max_streams));
        }
        self.streams.insert(id, Stream::new(id, kind));
        Ok(true)
    }

    pub fn receive(
        &mut self,
        id: StreamId,
        offset: u64,
        payload: &[u8],
    ) -> Result<ReceiveOutcome, StreamError> {
        let stream = self.streams.get_mut(&id).ok_or(StreamError::Unknown(id))?;
        stream.receive(offset, payload)
    }

    pub fn close_local(&mut self, id: StreamId) -> Result<bool, StreamError> {
        let stream = self.streams.get_mut(&id).ok_or(StreamError::Unknown(id))?;
        stream.close_local()
    }

    pub fn close_remote(&mut self, id: StreamId) -> Result<bool, StreamError> {
        let stream = self.streams.get_mut(&id).ok_or(StreamError::Unknown(id))?;
        stream.close_remote()
    }

    pub fn reset(&mut self, id: StreamId, code: u32) -> Result<bool, StreamError> {
        let stream = self.streams.get_mut(&id).ok_or(StreamError::Unknown(id))?;
        stream.reset(code)
    }

    pub fn remove(&mut self, id: StreamId) -> Option<Stream> {
        self.streams.remove(&id)
    }

    pub fn retain_open(&mut self) {
        self.streams
            .retain(|_, stream| !matches!(stream.state, StreamState::Closed | StreamState::Reset));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(raw: u64) -> StreamId {
        StreamId::new(raw).unwrap()
    }

    #[test]
    fn stream_table_allocates_bounded_unique_ids() {
        let mut table = StreamTable::new(2).unwrap();
        let first = table.open(ChannelKind::Data).unwrap();
        let second = table.open(ChannelKind::Data).unwrap();
        assert_ne!(first, second);
        assert_eq!(
            table.open(ChannelKind::Data),
            Err(StreamError::StreamLimit(2))
        );
        assert_eq!(table.open_inbound(first, ChannelKind::Data), Ok(false));
        assert_eq!(
            table.open_inbound(first, ChannelKind::File),
            Err(StreamError::KindMismatch)
        );
        assert_eq!(StreamId::new(0), Err(StreamError::ZeroId));
    }

    #[test]
    fn in_order_and_duplicate_data_is_handled() {
        let mut stream = Stream::new(id(1), ChannelKind::Terminal);
        assert_eq!(
            stream.receive(0, b"hello").unwrap(),
            ReceiveOutcome::Delivered(b"hello".to_vec())
        );
        assert_eq!(stream.receive(0, b"hello"), Ok(ReceiveOutcome::Duplicate));
        assert_eq!(stream.receive(2, b"llo"), Ok(ReceiveOutcome::Duplicate));
        assert_eq!(
            stream.receive(5, b" world").unwrap(),
            ReceiveOutcome::Delivered(b" world".to_vec())
        );
        assert_eq!(stream.next_rx_offset(), 11);
    }

    #[test]
    fn out_of_order_data_is_reassembled_and_overlaps_rejected() {
        let mut stream = Stream::new(id(1), ChannelKind::File);
        assert_eq!(stream.receive(5, b"world"), Ok(ReceiveOutcome::Buffered));
        assert_eq!(stream.receive(5, b"world"), Ok(ReceiveOutcome::Duplicate));
        assert_eq!(stream.receive(3, b"XXXX"), Err(StreamError::Overlap(3)));
        assert_eq!(
            stream.receive(0, b"hello"),
            Ok(ReceiveOutcome::Delivered(b"helloworld".to_vec()))
        );
        assert_eq!(stream.reorder_chunks(), 0);
        assert_eq!(stream.next_rx_offset(), 10);
    }

    #[test]
    fn reorder_budget_and_frame_limits_are_enforced() {
        let limits = StreamLimits::new(4, 8, 2).unwrap();
        let mut stream = Stream::with_limits(id(1), ChannelKind::Data, limits);
        assert_eq!(
            stream.receive(0, b"12345"),
            Err(StreamError::FrameTooLarge { len: 5, max: 4 })
        );
        assert_eq!(stream.receive(4, b"abcd"), Ok(ReceiveOutcome::Buffered));
        assert_eq!(stream.receive(8, b"efgh"), Ok(ReceiveOutcome::Buffered));
        assert_eq!(
            stream.receive(12, b"ijkl"),
            Err(StreamError::ReorderOverflow)
        );
        assert_eq!(
            stream.receive(0, b"12"),
            Ok(ReceiveOutcome::Delivered(b"12".to_vec()))
        );
        assert_eq!(stream.next_rx_offset(), 2);
        assert_eq!(
            stream.receive(2, b"xx"),
            Ok(ReceiveOutcome::Delivered(b"xxabcdefgh".to_vec()))
        );
        assert_eq!(stream.next_rx_offset(), 12);
        assert_eq!(stream.reorder_chunks(), 0);
    }

    #[test]
    fn close_and_reset_are_idempotent_and_data_is_rejected() {
        let mut stream = Stream::new(id(1), ChannelKind::Terminal);
        assert_eq!(stream.close_local(), Ok(true));
        assert_eq!(stream.state(), StreamState::LocalClosed);
        assert_eq!(stream.close_local(), Ok(false));
        assert_eq!(
            stream.receive(0, b"x").unwrap(),
            ReceiveOutcome::Delivered(b"x".to_vec())
        );
        assert_eq!(stream.close_remote(), Ok(true));
        assert_eq!(stream.state(), StreamState::Closed);
        assert_eq!(stream.close_remote(), Ok(false));
        assert_eq!(stream.receive(1, b"x"), Err(StreamError::Closed));
        assert_eq!(stream.reset(7), Ok(true));
        assert_eq!(stream.reset(7), Ok(false));
        assert_eq!(stream.receive(1, b"x"), Err(StreamError::Reset(7)));
    }

    #[test]
    fn remote_close_with_gap_is_rejected_until_data_arrives() {
        let mut stream = Stream::new(id(1), ChannelKind::Data);
        assert_eq!(stream.receive(2, b"c"), Ok(ReceiveOutcome::Buffered));
        assert_eq!(
            stream.close_remote(),
            Err(StreamError::GapBeforeClose { missing_chunks: 1 })
        );
        assert_eq!(stream.state(), StreamState::Open);
        assert_eq!(
            stream.receive(0, b"ab"),
            Ok(ReceiveOutcome::Delivered(b"abc".to_vec()))
        );
        assert_eq!(stream.close_remote(), Ok(true));
    }

    #[test]
    fn table_unknown_and_retain_behavior() {
        let mut table = StreamTable::new(4).unwrap();
        assert_eq!(
            table.receive(id(9), 0, b"x"),
            Err(StreamError::Unknown(id(9)))
        );
        let stream = table.open(ChannelKind::Data).unwrap();
        table.reset(stream, 1).unwrap();
        table.retain_open();
        assert!(table.is_empty());
    }
}
