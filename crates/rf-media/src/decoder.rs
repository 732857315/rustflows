use crate::error::MediaError;
use crate::subscription::ViewId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecoderPolicy {
    hardware_limit: usize,
    software_limit: usize,
    snapshot_fallback: bool,
    snapshot_fps: u16,
}

impl DecoderPolicy {
    pub fn new(hardware_limit: usize, software_limit: usize, snapshot_fallback: bool) -> Self {
        Self {
            hardware_limit,
            software_limit,
            snapshot_fallback,
            snapshot_fps: 1,
        }
    }

    pub fn with_snapshot_fps(mut self, snapshot_fps: u16) -> Result<Self, MediaError> {
        if !(1..=30).contains(&snapshot_fps) {
            return Err(MediaError::InvalidSnapshotFps(snapshot_fps));
        }
        self.snapshot_fps = snapshot_fps;
        Ok(self)
    }

    pub const fn hardware_limit(&self) -> usize {
        self.hardware_limit
    }

    pub const fn software_limit(&self) -> usize {
        self.software_limit
    }

    pub const fn snapshot_fallback(&self) -> bool {
        self.snapshot_fallback
    }

    pub const fn snapshot_fps(&self) -> u16 {
        self.snapshot_fps
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeMode {
    Hardware,
    Software,
    Snapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DecoderCounts {
    pub hardware: usize,
    pub software: usize,
    pub snapshot: usize,
}

#[derive(Debug, Clone)]
pub struct DecoderSessions {
    policy: DecoderPolicy,
    hardware: Vec<ViewId>,
    software: Vec<ViewId>,
    snapshot: Vec<ViewId>,
}

impl DecoderSessions {
    pub fn new(policy: DecoderPolicy) -> Self {
        Self {
            policy,
            hardware: Vec::new(),
            software: Vec::new(),
            snapshot: Vec::new(),
        }
    }

    pub const fn policy(&self) -> &DecoderPolicy {
        &self.policy
    }

    pub fn request(&mut self, view: ViewId) -> Result<DecodeMode, MediaError> {
        self.request_with(view, true)
    }

    pub fn request_with(
        &mut self,
        view: ViewId,
        allow_software: bool,
    ) -> Result<DecodeMode, MediaError> {
        if self.hardware.contains(&view) {
            return Ok(DecodeMode::Hardware);
        }
        if self.software.contains(&view) {
            return Ok(DecodeMode::Software);
        }
        if self.snapshot.contains(&view) {
            return Ok(DecodeMode::Snapshot);
        }
        if self.hardware.len() < self.policy.hardware_limit {
            self.hardware.push(view);
            return Ok(DecodeMode::Hardware);
        }
        if allow_software && self.software.len() < self.policy.software_limit {
            self.software.push(view);
            return Ok(DecodeMode::Software);
        }
        if self.policy.snapshot_fallback {
            self.snapshot.push(view);
            return Ok(DecodeMode::Snapshot);
        }
        Err(MediaError::CapacityExhausted { view })
    }

    pub fn release(&mut self, view: ViewId) -> Option<DecodeMode> {
        if remove(&mut self.hardware, view) {
            return Some(DecodeMode::Hardware);
        }
        if remove(&mut self.software, view) {
            return Some(DecodeMode::Software);
        }
        if remove(&mut self.snapshot, view) {
            return Some(DecodeMode::Snapshot);
        }
        None
    }

    pub fn mode(&self, view: ViewId) -> Option<DecodeMode> {
        if self.hardware.contains(&view) {
            Some(DecodeMode::Hardware)
        } else if self.software.contains(&view) {
            Some(DecodeMode::Software)
        } else if self.snapshot.contains(&view) {
            Some(DecodeMode::Snapshot)
        } else {
            None
        }
    }

    pub fn counts(&self) -> DecoderCounts {
        DecoderCounts {
            hardware: self.hardware.len(),
            software: self.software.len(),
            snapshot: self.snapshot.len(),
        }
    }
}

fn remove(items: &mut Vec<ViewId>, view: ViewId) -> bool {
    if let Some(index) = items.iter().position(|item| *item == view) {
        items.remove(index);
        true
    } else {
        false
    }
}
