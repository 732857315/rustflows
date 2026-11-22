use std::fmt;
use std::num::NonZeroU64;

use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum IdError {
    #[error("identifier must not be zero")]
    Zero,
}

macro_rules! uuid_like {
    ($name:ident, $inner:ty) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name($inner);

        impl $name {
            pub fn new(raw: $inner) -> Result<Self, IdError> {
                if raw == 0 {
                    Err(IdError::Zero)
                } else {
                    Ok(Self(raw))
                }
            }

            pub const fn get(self) -> $inner {
                self.0
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self.0)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PathId(NonZeroU64);

impl PathId {
    pub fn new(raw: u64) -> Result<Self, IdError> {
        NonZeroU64::new(raw).map(Self).ok_or(IdError::Zero)
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Debug for PathId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PathId({})", self.get())
    }
}

impl fmt::Display for PathId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.get())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(NonZeroU64);

impl SessionId {
    pub fn new(raw: u64) -> Result<Self, IdError> {
        NonZeroU64::new(raw).map(Self).ok_or(IdError::Zero)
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

uuid_like!(InterfaceId, u32);
uuid_like!(RegionId, u16);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_identifiers_are_rejected() {
        assert_eq!(PathId::new(0), Err(IdError::Zero));
        assert_eq!(SessionId::new(0), Err(IdError::Zero));
        assert_eq!(InterfaceId::new(0), Err(IdError::Zero));
        assert_eq!(RegionId::new(0), Err(IdError::Zero));
    }

    #[test]
    fn nonzero_identifiers_roundtrip() {
        assert_eq!(PathId::new(9).unwrap().get(), 9);
        assert_eq!(SessionId::new(7).unwrap().to_string(), "7");
        assert_eq!(InterfaceId::new(3).unwrap().get(), 3);
        assert_eq!(RegionId::new(4).unwrap().get(), 4);
    }
}
