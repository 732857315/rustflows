use std::fmt;
use std::str::FromStr;

pub const ID_BYTES: usize = 16;
const ID_HEX_LEN: usize = ID_BYTES * 2;
const HEX: &[u8; 16] = b"0123456789abcdef";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdKind {
    Account,
    Device,
    Administrator,
}

impl fmt::Display for IdKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IdKind::Account => f.write_str("account"),
            IdKind::Device => f.write_str("device"),
            IdKind::Administrator => f.write_str("administrator"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdErrorReason {
    WrongLength,
    InvalidCharacter,
    Zero,
}

impl fmt::Display for IdErrorReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IdErrorReason::WrongLength => {
                f.write_str("expected 32 lowercase hexadecimal characters")
            }
            IdErrorReason::InvalidCharacter => f.write_str("contains a non-hexadecimal character"),
            IdErrorReason::Zero => f.write_str("all-zero identifiers are reserved"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} id: {reason}")]
pub struct InvalidId {
    kind: IdKind,
    reason: IdErrorReason,
}

impl InvalidId {
    pub const fn new(kind: IdKind, reason: IdErrorReason) -> Self {
        InvalidId { kind, reason }
    }

    pub const fn kind(self) -> IdKind {
        self.kind
    }

    pub const fn reason(self) -> IdErrorReason {
        self.reason
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn parse_id(text: &str, kind: IdKind) -> Result<[u8; ID_BYTES], InvalidId> {
    let bytes = text.as_bytes();
    if bytes.len() != ID_HEX_LEN {
        return Err(InvalidId::new(kind, IdErrorReason::WrongLength));
    }
    let mut output = [0u8; ID_BYTES];
    for (index, pair) in bytes.chunks_exact(2).enumerate() {
        let high = hex_value(pair[0])
            .ok_or_else(|| InvalidId::new(kind, IdErrorReason::InvalidCharacter))?;
        let low = hex_value(pair[1])
            .ok_or_else(|| InvalidId::new(kind, IdErrorReason::InvalidCharacter))?;
        output[index] = (high << 4) | low;
    }
    if output.iter().all(|byte| *byte == 0) {
        return Err(InvalidId::new(kind, IdErrorReason::Zero));
    }
    Ok(output)
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

macro_rules! id_type {
    ($name:ident, $kind:expr) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name([u8; ID_BYTES]);

        impl $name {
            pub const fn from_array(bytes: [u8; ID_BYTES]) -> Result<Self, InvalidId> {
                let mut index = 0;
                let mut zero = true;
                while index < ID_BYTES {
                    if bytes[index] != 0 {
                        zero = false;
                    }
                    index += 1;
                }
                if zero {
                    Err(InvalidId::new($kind, IdErrorReason::Zero))
                } else {
                    Ok($name(bytes))
                }
            }

            pub fn parse(text: &str) -> Result<Self, InvalidId> {
                parse_id(text, $kind).map($name)
            }

            pub const fn as_bytes(&self) -> &[u8; ID_BYTES] {
                &self.0
            }

            pub fn to_hex(self) -> String {
                encode_hex(self.as_bytes())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.to_hex())
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple(stringify!($name))
                    .field(&self.to_hex())
                    .finish()
            }
        }

        impl FromStr for $name {
            type Err = InvalidId;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                Self::parse(text)
            }
        }

        impl TryFrom<[u8; ID_BYTES]> for $name {
            type Error = InvalidId;

            fn try_from(bytes: [u8; ID_BYTES]) -> Result<Self, Self::Error> {
                Self::from_array(bytes)
            }
        }
    };
}

id_type!(AccountId, IdKind::Account);
id_type!(DeviceId, IdKind::Device);
id_type!(AdministratorId, IdKind::Administrator);

macro_rules! shared_identity {
    ($local:ident, $wire:ident, $kind:expr) => {
        impl From<$local> for rf_proto::$wire {
            fn from(value: $local) -> Self {
                Self(*value.as_bytes())
            }
        }

        impl TryFrom<rf_proto::$wire> for $local {
            type Error = InvalidId;

            fn try_from(value: rf_proto::$wire) -> Result<Self, Self::Error> {
                Self::from_array(value.0).map_err(|_| InvalidId::new($kind, IdErrorReason::Zero))
            }
        }
    };
}

shared_identity!(AccountId, AccountId, IdKind::Account);
shared_identity!(DeviceId, DeviceId, IdKind::Device);
shared_identity!(AdministratorId, AdministratorId, IdKind::Administrator);

#[cfg(test)]
mod tests {
    use super::*;

    const HEX_ID: &str = "00112233445566778899aabbccddeeff";

    #[test]
    fn parse_and_display_roundtrip() {
        let id = AccountId::parse(HEX_ID).unwrap();
        assert_eq!(id.to_string(), HEX_ID);
        assert_eq!(
            id.to_hex(),
            HEX_ID.to_ascii_uppercase().to_ascii_lowercase()
        );
        assert_eq!(AccountId::from_str(HEX_ID).unwrap(), id);
        assert_eq!(DeviceId::parse(HEX_ID).unwrap().to_hex(), HEX_ID);
        assert_eq!(AdministratorId::parse(HEX_ID).unwrap().to_hex(), HEX_ID);
    }

    #[test]
    fn malformed_ids_are_rejected() {
        assert_eq!(
            AccountId::parse("00").unwrap_err().reason(),
            IdErrorReason::WrongLength
        );
        assert_eq!(
            AccountId::parse("zz112233445566778899aabbccddeeff")
                .unwrap_err()
                .reason(),
            IdErrorReason::InvalidCharacter
        );
        assert_eq!(
            DeviceId::parse("00000000000000000000000000000000")
                .unwrap_err()
                .reason(),
            IdErrorReason::Zero
        );
    }

    #[test]
    fn shared_wire_identity_conversions_are_checked() {
        let account = AccountId::parse(HEX_ID).unwrap();
        let wire = rf_proto::AccountId::from(account);
        assert_eq!(AccountId::try_from(wire).unwrap(), account);
        let device = DeviceId::parse(HEX_ID).unwrap();
        assert_eq!(
            DeviceId::try_from(rf_proto::DeviceId::from(device)).unwrap(),
            device
        );
        assert!(DeviceId::try_from(rf_proto::DeviceId([0; 16])).is_err());
    }

    #[test]
    fn array_construction_rejects_zero() {
        assert!(AccountId::from_array([0; ID_BYTES]).is_err());
        assert_eq!(
            DeviceId::try_from([7; ID_BYTES]).unwrap(),
            DeviceId::from_array([7; ID_BYTES]).unwrap()
        );
    }
}
