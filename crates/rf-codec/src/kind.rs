use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CodecKind {
    H264,
    Hevc,
    Av1,
    Raw,
}

impl CodecKind {
    pub const fn is_raw(self) -> bool {
        matches!(self, Self::Raw)
    }

    pub const fn is_native(self) -> bool {
        !self.is_raw()
    }
}

impl fmt::Display for CodecKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
            Self::Raw => "raw",
        };
        f.write_str(name)
    }
}
