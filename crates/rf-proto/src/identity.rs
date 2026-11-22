use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdentityError {
    #[error("invalid {kind} length: expected {expected} bytes, got {actual}")]
    InvalidLength {
        kind: &'static str,
        expected: usize,
        actual: usize,
    },
    #[error("invalid hexadecimal identity")]
    InvalidHex,
}

macro_rules! fixed_identity {
    ($name:ident, $len:expr, $kind:expr) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub [u8; $len]);

        impl $name {
            pub const LEN: usize = $len;

            pub fn from_slice(bytes: &[u8]) -> Result<Self, IdentityError> {
                let value: [u8; $len] =
                    bytes.try_into().map_err(|_| IdentityError::InvalidLength {
                        kind: $kind,
                        expected: $len,
                        actual: bytes.len(),
                    })?;
                Ok(Self(value))
            }

            pub const fn as_bytes(&self) -> &[u8; $len] {
                &self.0
            }

            pub fn to_hex(self) -> String {
                self.to_string()
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!($kind, "({})"), self)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                for byte in self.0 {
                    write!(f, "{byte:02x}")?;
                }
                Ok(())
            }
        }

        impl AsRef<[u8]> for $name {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }

        impl FromStr for $name {
            type Err = IdentityError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                if value.len() != $len * 2 {
                    return Err(IdentityError::InvalidLength {
                        kind: $kind,
                        expected: $len,
                        actual: value.len() / 2,
                    });
                }
                let mut bytes = [0u8; $len];
                for (index, pair) in value.as_bytes().chunks_exact(2).enumerate() {
                    let high = (pair[0] as char)
                        .to_digit(16)
                        .ok_or(IdentityError::InvalidHex)?;
                    let low = (pair[1] as char)
                        .to_digit(16)
                        .ok_or(IdentityError::InvalidHex)?;
                    bytes[index] = ((high << 4) | low) as u8;
                }
                Ok(Self(bytes))
            }
        }

        impl TryFrom<&[u8]> for $name {
            type Error = IdentityError;

            fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
                Self::from_slice(value)
            }
        }
    };
}

fixed_identity!(AccountId, 16, "account");
fixed_identity!(DeviceId, 16, "device");
fixed_identity!(GroupId, 16, "group");
fixed_identity!(AdministratorId, 16, "administrator");
fixed_identity!(AdminKeyId, 32, "admin key");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_identities_roundtrip_hex_and_slices() {
        let account = AccountId([0xabu8; 16]);
        assert_eq!(account.to_string().parse(), Ok(account));
        assert_eq!(AccountId::from_slice(account.as_ref()), Ok(account));
        let admin = AdminKeyId([7u8; 32]);
        assert_eq!(admin.to_string().parse(), Ok(admin));
        assert_eq!(admin.as_bytes().len(), 32);
    }

    #[test]
    fn malformed_identities_are_rejected() {
        assert!(matches!(
            AccountId::from_slice(&[0; 15]),
            Err(IdentityError::InvalidLength { .. })
        ));
        assert!("zz".parse::<DeviceId>().is_err());
        assert!("00".parse::<DeviceId>().is_err());
    }
}
