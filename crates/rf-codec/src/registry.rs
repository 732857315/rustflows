use std::fmt;

use crate::config::CodecConfig;
use crate::decoder::{Decoder, RawDecoder};
use crate::encoder::{Encoder, RawEncoder};
use crate::error::CodecError;
use crate::kind::CodecKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ImplementationId(u32);

impl ImplementationId {
    pub fn new(raw: u32) -> Result<Self, CodecError> {
        if raw == 0 {
            Err(CodecError::InvalidImplementationId)
        } else {
            Ok(Self(raw))
        }
    }

    pub const fn raw(self) -> u32 {
        self.0
    }
}

impl fmt::Display for ImplementationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Backend {
    Software,
    Hardware,
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Software => "software",
            Self::Hardware => "hardware",
        };
        f.write_str(name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplementationInfo {
    id: ImplementationId,
    kind: CodecKind,
    backend: Backend,
    max_width: u32,
    max_height: u32,
    low_latency: bool,
    available: bool,
}

impl ImplementationInfo {
    pub fn new(
        id: ImplementationId,
        kind: CodecKind,
        backend: Backend,
        max_width: u32,
        max_height: u32,
        low_latency: bool,
    ) -> Result<Self, CodecError> {
        if max_width < 2 || max_height < 2 {
            return Err(CodecError::InvalidImplementationDimensions {
                width: max_width,
                height: max_height,
            });
        }
        Ok(Self {
            id,
            kind,
            backend,
            max_width,
            max_height,
            low_latency,
            available: true,
        })
    }

    pub fn with_available(mut self, available: bool) -> Self {
        self.available = available;
        self
    }

    pub const fn id(&self) -> ImplementationId {
        self.id
    }

    pub const fn kind(&self) -> CodecKind {
        self.kind
    }

    pub const fn backend(&self) -> Backend {
        self.backend
    }

    pub const fn max_width(&self) -> u32 {
        self.max_width
    }

    pub const fn max_height(&self) -> u32 {
        self.max_height
    }

    pub const fn supports_low_latency(&self) -> bool {
        self.low_latency
    }

    pub const fn is_available(&self) -> bool {
        self.available
    }

    pub const fn supports(&self, config: &CodecConfig) -> bool {
        config.width() <= self.max_width
            && config.height() <= self.max_height
            && (!config.low_latency().is_low_latency() || self.low_latency)
    }
}

#[derive(Debug, Clone, Default)]
pub struct CodecRegistry {
    implementations: Vec<ImplementationInfo>,
}

impl CodecRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_builtin() -> Self {
        Self {
            implementations: vec![ImplementationInfo {
                id: ImplementationId(1),
                kind: CodecKind::Raw,
                backend: Backend::Software,
                max_width: crate::config::MAX_CODEC_DIMENSION,
                max_height: crate::config::MAX_CODEC_DIMENSION,
                low_latency: true,
                available: true,
            }],
        }
    }

    pub fn register(&mut self, info: ImplementationInfo) -> Result<(), CodecError> {
        if self.get(info.id()).is_some() {
            return Err(CodecError::DuplicateImplementation { id: info.id() });
        }
        self.implementations.push(info);
        Ok(())
    }

    pub fn remove(&mut self, id: ImplementationId) -> Option<ImplementationInfo> {
        let index = self
            .implementations
            .iter()
            .position(|info| info.id() == id)?;
        Some(self.implementations.remove(index))
    }

    pub fn get(&self, id: ImplementationId) -> Option<&ImplementationInfo> {
        self.implementations.iter().find(|info| info.id() == id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &ImplementationInfo> {
        self.implementations.iter()
    }

    pub fn len(&self) -> usize {
        self.implementations.len()
    }

    pub fn is_empty(&self) -> bool {
        self.implementations.is_empty()
    }

    pub fn find_exact(&self, kind: CodecKind, backend: Backend) -> Option<&ImplementationInfo> {
        self.implementations
            .iter()
            .find(|info| info.available && info.kind == kind && info.backend == backend)
    }

    pub fn select(&self, kind: CodecKind, preferred: Backend) -> Option<&ImplementationInfo> {
        self.find_exact(kind, preferred).or_else(|| {
            let fallback = match preferred {
                Backend::Software => Backend::Hardware,
                Backend::Hardware => Backend::Software,
            };
            self.find_exact(kind, fallback)
        })
    }

    pub fn open_encoder(&self, config: &CodecConfig) -> Result<Box<dyn Encoder>, CodecError> {
        config.validate()?;
        if !config.kind().is_raw() {
            return Err(CodecError::UnsupportedCodec(config.kind()));
        }
        let info = self.select(CodecKind::Raw, Backend::Software).ok_or(
            CodecError::ImplementationUnavailable {
                kind: CodecKind::Raw,
                backend: Backend::Software,
            },
        )?;
        if !info.supports(config) {
            return Err(CodecError::ImplementationUnavailable {
                kind: CodecKind::Raw,
                backend: info.backend(),
            });
        }
        Ok(Box::new(RawEncoder::new(config.clone())?))
    }

    pub fn open_decoder(&self, config: &CodecConfig) -> Result<Box<dyn Decoder>, CodecError> {
        config.validate()?;
        if !config.kind().is_raw() {
            return Err(CodecError::UnsupportedCodec(config.kind()));
        }
        let info = self.select(CodecKind::Raw, Backend::Software).ok_or(
            CodecError::ImplementationUnavailable {
                kind: CodecKind::Raw,
                backend: Backend::Software,
            },
        )?;
        if !info.supports(config) {
            return Err(CodecError::ImplementationUnavailable {
                kind: CodecKind::Raw,
                backend: info.backend(),
            });
        }
        Ok(Box::new(RawDecoder::new(config.clone())?))
    }
}
