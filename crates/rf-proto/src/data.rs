use prost::Message;

#[derive(Clone, PartialEq, Eq, Message)]
pub struct CursorUpdate {
    #[prost(uint32, tag = "1")]
    pub display_id: u32,
    #[prost(sint32, tag = "2")]
    pub x: i32,
    #[prost(sint32, tag = "3")]
    pub y: i32,
    #[prost(bool, tag = "4")]
    pub visible: bool,
    #[prost(bytes = "vec", tag = "5")]
    pub shape_digest: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ClipboardFormat {
    #[prost(string, tag = "1")]
    pub mime: String,
    #[prost(uint64, tag = "2")]
    pub size: u64,
    #[prost(bytes = "vec", tag = "3")]
    pub sha256: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ClipboardOffer {
    #[prost(uint64, tag = "1")]
    pub transfer_id: u64,
    #[prost(message, repeated, tag = "2")]
    pub formats: Vec<ClipboardFormat>,
    #[prost(bool, tag = "3")]
    pub sensitive: bool,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ClipboardChunk {
    #[prost(uint64, tag = "1")]
    pub transfer_id: u64,
    #[prost(string, tag = "2")]
    pub mime: String,
    #[prost(uint64, tag = "3")]
    pub offset: u64,
    #[prost(bytes = "vec", tag = "4")]
    pub payload: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct TransferCancel {
    #[prost(uint64, tag = "1")]
    pub transfer_id: u64,
    #[prost(string, tag = "2")]
    pub reason: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct TransferReceipt {
    #[prost(uint64, tag = "1")]
    pub transfer_id: u64,
    #[prost(uint64, tag = "2")]
    pub size: u64,
    #[prost(bytes = "vec", tag = "3")]
    pub sha256: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct DataMessage {
    #[prost(oneof = "data_message::Body", tags = "1, 2, 3, 4, 5")]
    pub body: Option<data_message::Body>,
}

pub mod data_message {
    use prost::Oneof;

    #[derive(Clone, PartialEq, Eq, Oneof)]
    pub enum Body {
        #[prost(message, tag = "1")]
        Cursor(super::CursorUpdate),
        #[prost(message, tag = "2")]
        ClipboardOffer(super::ClipboardOffer),
        #[prost(message, tag = "3")]
        ClipboardChunk(super::ClipboardChunk),
        #[prost(message, tag = "4")]
        ClipboardCommit(super::TransferReceipt),
        #[prost(message, tag = "5")]
        Cancel(super::TransferCancel),
    }
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct FileEntry {
    #[prost(string, tag = "1")]
    pub relative_path: String,
    #[prost(uint64, tag = "2")]
    pub size: u64,
    #[prost(bytes = "vec", tag = "3")]
    pub sha256: Vec<u8>,
    #[prost(bool, tag = "4")]
    pub directory: bool,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct FileOffer {
    #[prost(uint64, tag = "1")]
    pub transfer_id: u64,
    #[prost(message, repeated, tag = "2")]
    pub entries: Vec<FileEntry>,
    #[prost(uint64, tag = "3")]
    pub total_size: u64,
    #[prost(bool, tag = "4")]
    pub resumable: bool,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct FileChunk {
    #[prost(uint64, tag = "1")]
    pub transfer_id: u64,
    #[prost(string, tag = "2")]
    pub relative_path: String,
    #[prost(uint64, tag = "3")]
    pub offset: u64,
    #[prost(bytes = "vec", tag = "4")]
    pub payload: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct FileAck {
    #[prost(uint64, tag = "1")]
    pub transfer_id: u64,
    #[prost(string, tag = "2")]
    pub relative_path: String,
    #[prost(uint64, tag = "3")]
    pub received_bytes: u64,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct FileMessage {
    #[prost(oneof = "file_message::Body", tags = "1, 2, 3, 4, 5")]
    pub body: Option<file_message::Body>,
}

pub mod file_message {
    use prost::Oneof;

    #[derive(Clone, PartialEq, Eq, Oneof)]
    pub enum Body {
        #[prost(message, tag = "1")]
        Offer(super::FileOffer),
        #[prost(message, tag = "2")]
        Chunk(super::FileChunk),
        #[prost(message, tag = "3")]
        Ack(super::FileAck),
        #[prost(message, tag = "4")]
        Complete(super::TransferReceipt),
        #[prost(message, tag = "5")]
        Cancel(super::TransferCancel),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DataValidationError {
    #[error("digest must contain exactly 32 bytes")]
    InvalidDigest,
    #[error("clipboard offer is empty or oversized")]
    InvalidClipboardOffer,
    #[error("file entry path is empty or too long")]
    InvalidPath,
    #[error("file offer size or entry count is invalid")]
    InvalidFileOffer,
}

impl ClipboardOffer {
    pub fn validate(&self) -> Result<(), DataValidationError> {
        if self.formats.is_empty() || self.formats.len() > 64 {
            return Err(DataValidationError::InvalidClipboardOffer);
        }
        for format in &self.formats {
            if format.mime.is_empty()
                || format.mime.len() > 255
                || format.size > 64 * 1024 * 1024
                || format.sha256.len() != 32
            {
                return Err(DataValidationError::InvalidClipboardOffer);
            }
        }
        Ok(())
    }
}

impl FileOffer {
    pub fn validate(&self) -> Result<(), DataValidationError> {
        if self.entries.is_empty() || self.entries.len() > 100_000 {
            return Err(DataValidationError::InvalidFileOffer);
        }
        let mut total = 0u64;
        for entry in &self.entries {
            if entry.relative_path.is_empty() || entry.relative_path.len() > 4096 {
                return Err(DataValidationError::InvalidPath);
            }
            if !entry.directory {
                if entry.sha256.len() != 32 {
                    return Err(DataValidationError::InvalidDigest);
                }
                total = total
                    .checked_add(entry.size)
                    .ok_or(DataValidationError::InvalidFileOffer)?;
            }
        }
        if total != self.total_size {
            return Err(DataValidationError::InvalidFileOffer);
        }
        Ok(())
    }
}

impl TransferReceipt {
    pub fn validate(&self) -> Result<(), DataValidationError> {
        if self.sha256.len() != 32 {
            return Err(DataValidationError::InvalidDigest);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_and_file_messages_roundtrip() {
        let data = DataMessage {
            body: Some(data_message::Body::Cursor(CursorUpdate {
                display_id: 1,
                x: 50,
                y: -2,
                visible: true,
                shape_digest: vec![0; 32],
            })),
        };
        assert_eq!(
            DataMessage::decode(data.encode_to_vec().as_slice()).unwrap(),
            data
        );
        let file = FileMessage {
            body: Some(file_message::Body::Ack(FileAck {
                transfer_id: 4,
                relative_path: "docs/a.txt".into(),
                received_bytes: 100,
            })),
        };
        assert_eq!(
            FileMessage::decode(file.encode_to_vec().as_slice()).unwrap(),
            file
        );
    }

    #[test]
    fn offer_validation_checks_digests_and_sizes() {
        let clipboard = ClipboardOffer {
            transfer_id: 1,
            formats: vec![ClipboardFormat {
                mime: "text/plain".into(),
                size: 12,
                sha256: vec![0; 32],
            }],
            sensitive: false,
        };
        assert_eq!(clipboard.validate(), Ok(()));
        let file = FileOffer {
            transfer_id: 2,
            entries: vec![FileEntry {
                relative_path: "a.txt".into(),
                size: 3,
                sha256: vec![0; 32],
                directory: false,
            }],
            total_size: 3,
            resumable: true,
        };
        assert_eq!(file.validate(), Ok(()));
    }
}
