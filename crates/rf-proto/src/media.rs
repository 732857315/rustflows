use prost::{Enumeration, Message};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Enumeration)]
#[repr(i32)]
pub enum VideoCodec {
    Unspecified = 0,
    RawBgra = 1,
    H264 = 2,
    Hevc = 3,
    Av1 = 4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Enumeration)]
#[repr(i32)]
pub enum QualityTier {
    Snapshot = 0,
    Thumbnail = 1,
    Interactive = 2,
    High = 3,
    Lossless = 4,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct DisplayDescriptor {
    #[prost(uint32, tag = "1")]
    pub display_id: u32,
    #[prost(sint32, tag = "2")]
    pub x: i32,
    #[prost(sint32, tag = "3")]
    pub y: i32,
    #[prost(uint32, tag = "4")]
    pub width: u32,
    #[prost(uint32, tag = "5")]
    pub height: u32,
    #[prost(uint32, tag = "6")]
    pub scale_milli: u32,
    #[prost(uint32, tag = "7")]
    pub rotation_degrees: u32,
    #[prost(uint32, tag = "8")]
    pub refresh_millihz: u32,
    #[prost(bool, tag = "9")]
    pub primary: bool,
    #[prost(string, tag = "10")]
    pub stable_key: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct DeviceTopology {
    #[prost(bytes = "vec", tag = "1")]
    pub device: Vec<u8>,
    #[prost(uint64, tag = "2")]
    pub epoch: u64,
    #[prost(message, repeated, tag = "3")]
    pub displays: Vec<DisplayDescriptor>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct TopologyUpdate {
    #[prost(message, repeated, tag = "1")]
    pub devices: Vec<DeviceTopology>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct VideoConfig {
    #[prost(uint32, tag = "1")]
    pub display_id: u32,
    #[prost(enumeration = "VideoCodec", tag = "2")]
    pub codec: i32,
    #[prost(uint32, tag = "3")]
    pub width: u32,
    #[prost(uint32, tag = "4")]
    pub height: u32,
    #[prost(uint32, tag = "5")]
    pub max_fps: u32,
    #[prost(uint64, tag = "6")]
    pub target_bitrate_bps: u64,
    #[prost(uint32, tag = "7")]
    pub config_epoch: u32,
    #[prost(bool, tag = "8")]
    pub intra_refresh: bool,
    #[prost(bool, tag = "9")]
    pub long_term_reference: bool,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct VideoFrame {
    #[prost(uint32, tag = "1")]
    pub display_id: u32,
    #[prost(uint64, tag = "2")]
    pub sequence: u64,
    #[prost(uint64, tag = "3")]
    pub captured_at_us: u64,
    #[prost(enumeration = "VideoCodec", tag = "4")]
    pub codec: i32,
    #[prost(bool, tag = "5")]
    pub keyframe: bool,
    #[prost(uint32, tag = "6")]
    pub config_epoch: u32,
    #[prost(uint32, tag = "7")]
    pub fragment_index: u32,
    #[prost(uint32, tag = "8")]
    pub fragment_count: u32,
    #[prost(uint64, tag = "9")]
    pub total_size: u64,
    #[prost(bytes = "vec", tag = "10")]
    pub payload: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ViewSubscription {
    #[prost(uint64, tag = "1")]
    pub viewer_id: u64,
    #[prost(uint32, tag = "2")]
    pub display_id: u32,
    #[prost(uint32, tag = "3")]
    pub max_width: u32,
    #[prost(uint32, tag = "4")]
    pub max_height: u32,
    #[prost(uint32, tag = "5")]
    pub max_fps: u32,
    #[prost(enumeration = "QualityTier", tag = "6")]
    pub quality: i32,
    #[prost(bool, tag = "7")]
    pub active: bool,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct KeyframeRequest {
    #[prost(uint32, tag = "1")]
    pub display_id: u32,
    #[prost(uint64, tag = "2")]
    pub last_received_sequence: u64,
    #[prost(string, tag = "3")]
    pub reason: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct VideoMessage {
    #[prost(oneof = "video_message::Body", tags = "1, 2, 3, 4, 5")]
    pub body: Option<video_message::Body>,
}

pub mod video_message {
    use prost::Oneof;

    #[derive(Clone, PartialEq, Eq, Oneof)]
    pub enum Body {
        #[prost(message, tag = "1")]
        Config(super::VideoConfig),
        #[prost(message, tag = "2")]
        Frame(super::VideoFrame),
        #[prost(message, tag = "3")]
        Subscribe(super::ViewSubscription),
        #[prost(message, tag = "4")]
        KeyframeRequest(super::KeyframeRequest),
        #[prost(bool, tag = "5")]
        EndOfStream(bool),
    }
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct AudioConfig {
    #[prost(uint32, tag = "1")]
    pub sample_rate: u32,
    #[prost(uint32, tag = "2")]
    pub channels: u32,
    #[prost(string, tag = "3")]
    pub codec: String,
    #[prost(uint32, tag = "4")]
    pub frame_samples: u32,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct AudioFrame {
    #[prost(uint64, tag = "1")]
    pub sequence: u64,
    #[prost(uint64, tag = "2")]
    pub captured_at_us: u64,
    #[prost(uint32, tag = "3")]
    pub duration_us: u32,
    #[prost(bytes = "vec", tag = "4")]
    pub payload: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct AudioMessage {
    #[prost(oneof = "audio_message::Body", tags = "1, 2, 3")]
    pub body: Option<audio_message::Body>,
}

pub mod audio_message {
    use prost::Oneof;

    #[derive(Clone, PartialEq, Eq, Oneof)]
    pub enum Body {
        #[prost(message, tag = "1")]
        Config(super::AudioConfig),
        #[prost(message, tag = "2")]
        Frame(super::AudioFrame),
        #[prost(bool, tag = "3")]
        Muted(bool),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MediaValidationError {
    #[error("video dimensions and frame rate must be non-zero")]
    InvalidVideoConfig,
    #[error("invalid video fragment {index}/{count}")]
    InvalidFragment { index: u32, count: u32 },
    #[error("video payload size overflow or mismatch")]
    InvalidPayloadSize,
    #[error("subscription dimensions and frame rate must be non-zero")]
    InvalidSubscription,
    #[error("topology contains an invalid or duplicate display")]
    InvalidDisplay,
    #[error("audio configuration is invalid")]
    InvalidAudioConfig,
}

impl VideoConfig {
    pub fn validate(&self) -> Result<(), MediaValidationError> {
        if self.width == 0 || self.height == 0 || self.max_fps == 0 || self.target_bitrate_bps == 0
        {
            return Err(MediaValidationError::InvalidVideoConfig);
        }
        if VideoCodec::try_from(self.codec).unwrap_or(VideoCodec::Unspecified)
            == VideoCodec::Unspecified
        {
            return Err(MediaValidationError::InvalidVideoConfig);
        }
        Ok(())
    }
}

impl VideoFrame {
    pub fn validate(&self) -> Result<(), MediaValidationError> {
        if self.fragment_count == 0 || self.fragment_index >= self.fragment_count {
            return Err(MediaValidationError::InvalidFragment {
                index: self.fragment_index,
                count: self.fragment_count,
            });
        }
        let payload_len = u64::try_from(self.payload.len())
            .map_err(|_| MediaValidationError::InvalidPayloadSize)?;
        if self.total_size < payload_len
            || (self.fragment_count == 1 && self.total_size != payload_len)
        {
            return Err(MediaValidationError::InvalidPayloadSize);
        }
        if VideoCodec::try_from(self.codec).unwrap_or(VideoCodec::Unspecified)
            == VideoCodec::Unspecified
        {
            return Err(MediaValidationError::InvalidPayloadSize);
        }
        Ok(())
    }
}

impl ViewSubscription {
    pub fn validate(&self) -> Result<(), MediaValidationError> {
        if self.max_width == 0 || self.max_height == 0 || self.max_fps == 0 {
            return Err(MediaValidationError::InvalidSubscription);
        }
        QualityTier::try_from(self.quality)
            .map_err(|_| MediaValidationError::InvalidSubscription)?;
        Ok(())
    }
}

impl TopologyUpdate {
    pub fn validate(&self) -> Result<(), MediaValidationError> {
        let mut displays = std::collections::BTreeSet::new();
        for device in &self.devices {
            if device.device.len() != crate::identity::DeviceId::LEN {
                return Err(MediaValidationError::InvalidDisplay);
            }
            for display in &device.displays {
                if display.width == 0
                    || display.height == 0
                    || display.scale_milli == 0
                    || display.stable_key.is_empty()
                    || !displays.insert((device.device.clone(), display.display_id))
                {
                    return Err(MediaValidationError::InvalidDisplay);
                }
            }
        }
        Ok(())
    }
}

impl AudioConfig {
    pub fn validate(&self) -> Result<(), MediaValidationError> {
        if self.sample_rate == 0
            || self.channels == 0
            || self.channels > 32
            || self.frame_samples == 0
            || self.codec.is_empty()
            || self.codec.len() > 64
        {
            return Err(MediaValidationError::InvalidAudioConfig);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_media_messages_roundtrip() {
        let video = VideoMessage {
            body: Some(video_message::Body::Frame(VideoFrame {
                display_id: 1,
                sequence: 9,
                captured_at_us: 100,
                codec: VideoCodec::H264 as i32,
                keyframe: true,
                config_epoch: 2,
                fragment_index: 0,
                fragment_count: 1,
                total_size: 3,
                payload: vec![1, 2, 3],
            })),
        };
        let encoded = video.encode_to_vec();
        assert_eq!(VideoMessage::decode(encoded.as_slice()).unwrap(), video);
        let audio = AudioMessage {
            body: Some(audio_message::Body::Config(AudioConfig {
                sample_rate: 48_000,
                channels: 2,
                codec: "opus".into(),
                frame_samples: 960,
            })),
        };
        assert_eq!(
            AudioMessage::decode(audio.encode_to_vec().as_slice()).unwrap(),
            audio
        );
    }

    #[test]
    fn validation_rejects_bad_fragments_and_topology() {
        let frame = VideoFrame {
            codec: VideoCodec::H264 as i32,
            fragment_index: 1,
            fragment_count: 1,
            total_size: 1,
            payload: vec![0],
            ..VideoFrame::default()
        };
        assert!(matches!(
            frame.validate(),
            Err(MediaValidationError::InvalidFragment { .. })
        ));
        let topology = TopologyUpdate {
            devices: vec![DeviceTopology {
                device: vec![1; 16],
                epoch: 1,
                displays: vec![DisplayDescriptor {
                    display_id: 1,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                    stable_key: "main".into(),
                    ..DisplayDescriptor::default()
                }],
            }],
        };
        assert_eq!(topology.validate(), Ok(()));
    }
}
