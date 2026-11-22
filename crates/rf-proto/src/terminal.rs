use prost::Message;

#[derive(Clone, PartialEq, Eq, Message)]
pub struct TerminalOpen {
    #[prost(uint64, tag = "1")]
    pub terminal_id: u64,
    #[prost(uint32, tag = "2")]
    pub columns: u32,
    #[prost(uint32, tag = "3")]
    pub rows: u32,
    #[prost(uint32, tag = "4")]
    pub pixel_width: u32,
    #[prost(uint32, tag = "5")]
    pub pixel_height: u32,
    #[prost(string, tag = "6")]
    pub terminal_type: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct TerminalData {
    #[prost(uint64, tag = "1")]
    pub terminal_id: u64,
    #[prost(uint64, tag = "2")]
    pub sequence: u64,
    #[prost(bytes = "vec", tag = "3")]
    pub payload: Vec<u8>,
    #[prost(bool, tag = "4")]
    pub from_user: bool,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct TerminalResize {
    #[prost(uint64, tag = "1")]
    pub terminal_id: u64,
    #[prost(uint32, tag = "2")]
    pub columns: u32,
    #[prost(uint32, tag = "3")]
    pub rows: u32,
    #[prost(uint32, tag = "4")]
    pub pixel_width: u32,
    #[prost(uint32, tag = "5")]
    pub pixel_height: u32,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct TerminalExit {
    #[prost(uint64, tag = "1")]
    pub terminal_id: u64,
    #[prost(int32, tag = "2")]
    pub exit_code: i32,
    #[prost(string, tag = "3")]
    pub reason: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct SshForwardOpen {
    #[prost(uint64, tag = "1")]
    pub terminal_id: u64,
    #[prost(string, tag = "2")]
    pub host: String,
    #[prost(uint32, tag = "3")]
    pub port: u32,
    #[prost(string, tag = "4")]
    pub user: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct TerminalMessage {
    #[prost(oneof = "terminal_message::Body", tags = "1, 2, 3, 4, 5, 6")]
    pub body: Option<terminal_message::Body>,
}

pub mod terminal_message {
    use prost::Oneof;

    #[derive(Clone, PartialEq, Eq, Oneof)]
    pub enum Body {
        #[prost(message, tag = "1")]
        Open(super::TerminalOpen),
        #[prost(message, tag = "2")]
        Data(super::TerminalData),
        #[prost(message, tag = "3")]
        Resize(super::TerminalResize),
        #[prost(message, tag = "4")]
        Exit(super::TerminalExit),
        #[prost(message, tag = "5")]
        SshForward(super::SshForwardOpen),
        #[prost(bool, tag = "6")]
        Close(bool),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TerminalValidationError {
    #[error("terminal dimensions must be non-zero and fit the platform PTY range")]
    InvalidSize,
    #[error("terminal type is empty or too long")]
    InvalidType,
    #[error("SSH port is out of range")]
    InvalidPort,
}

impl TerminalOpen {
    pub fn validate(&self) -> Result<(), TerminalValidationError> {
        if self.columns == 0
            || self.rows == 0
            || self.columns > u16::MAX as u32
            || self.rows > u16::MAX as u32
            || self.pixel_width > u16::MAX as u32
            || self.pixel_height > u16::MAX as u32
        {
            return Err(TerminalValidationError::InvalidSize);
        }
        if self.terminal_type.is_empty() || self.terminal_type.len() > 64 {
            return Err(TerminalValidationError::InvalidType);
        }
        Ok(())
    }
}

impl TerminalResize {
    pub fn validate(&self) -> Result<(), TerminalValidationError> {
        if self.columns == 0
            || self.rows == 0
            || self.columns > u16::MAX as u32
            || self.rows > u16::MAX as u32
            || self.pixel_width > u16::MAX as u32
            || self.pixel_height > u16::MAX as u32
        {
            return Err(TerminalValidationError::InvalidSize);
        }
        Ok(())
    }
}

impl SshForwardOpen {
    pub fn validate(&self) -> Result<(), TerminalValidationError> {
        if self.port == 0 || self.port > u16::MAX as u32 {
            return Err(TerminalValidationError::InvalidPort);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_messages_roundtrip_and_validate() {
        let open = TerminalOpen {
            terminal_id: 7,
            columns: 120,
            rows: 40,
            pixel_width: 1200,
            pixel_height: 800,
            terminal_type: "xterm-256color".into(),
        };
        assert_eq!(open.validate(), Ok(()));
        let message = TerminalMessage {
            body: Some(terminal_message::Body::Open(open)),
        };
        let decoded = TerminalMessage::decode(message.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded, message);
    }

    #[test]
    fn invalid_sizes_and_ports_fail() {
        assert_eq!(
            TerminalResize {
                terminal_id: 1,
                columns: 0,
                rows: 10,
                pixel_width: 0,
                pixel_height: 0,
            }
            .validate(),
            Err(TerminalValidationError::InvalidSize)
        );
        assert_eq!(
            SshForwardOpen::default().validate(),
            Err(TerminalValidationError::InvalidPort)
        );
    }
}
