mod config;
mod decoder;
mod encoder;
mod error;
mod kind;
mod packet;
mod registry;
pub mod tiles;

pub use config::{
    CodecConfig, LowLatencySettings, MAX_BITRATE_BPS, MAX_CODEC_DIMENSION, MAX_FPS, MAX_GOP_FRAMES,
};
pub use decoder::{Decoder, DecoderState, RawDecoder};
pub use encoder::{Encoder, EncoderState, RawEncoder};
pub use error::CodecError;
pub use kind::CodecKind;
pub use packet::{DecodedFrame, EncodedFrame, EncodedFrameMeta};
pub use registry::{Backend, CodecRegistry, ImplementationId, ImplementationInfo};

#[cfg(test)]
mod tests {
    use super::*;
    use rf_capture::{Frame, FrameLayout, PixelFormat};

    fn raw_config(width: u32, height: u32, format: PixelFormat) -> CodecConfig {
        CodecConfig::new(CodecKind::Raw, width, height, format).unwrap()
    }

    fn frame(width: u32, height: u32, format: PixelFormat, fill: u8) -> Frame {
        let layout = FrameLayout::tight(format, width, height).unwrap();
        Frame::filled(layout, fill)
    }

    fn packet(
        config: &CodecConfig,
        sequence: u64,
        pts_ns: u64,
        keyframe: bool,
        depends_on: Option<u64>,
        payload: Vec<u8>,
        config_generation: u32,
    ) -> EncodedFrame {
        EncodedFrame::new(
            EncodedFrameMeta {
                kind: config.kind(),
                format: config.input_format(),
                width: config.width(),
                height: config.height(),
                sequence,
                pts_ns,
                keyframe,
                idr: keyframe,
                depends_on,
                config_generation,
            },
            payload,
        )
    }

    #[test]
    fn config_validates_dimensions_rates_and_formats() {
        assert!(matches!(
            CodecConfig::new(CodecKind::Raw, 0, 10, PixelFormat::Bgra8),
            Err(CodecError::InvalidDimensions { .. })
        ));
        assert!(matches!(
            CodecConfig::new(
                CodecKind::H264,
                MAX_CODEC_DIMENSION + 1,
                10,
                PixelFormat::Bgra8
            ),
            Err(CodecError::InvalidDimensions { .. })
        ));
        assert!(matches!(
            CodecConfig::new(CodecKind::Av1, 3, 2, PixelFormat::I420),
            Err(CodecError::OddYuvDimensions {
                width: 3,
                height: 2
            })
        ));
        let config = raw_config(4, 2, PixelFormat::Bgra8);
        assert_eq!(config.layout().unwrap().required_len(), 32);
        assert!(matches!(
            config.clone().with_fps(0),
            Err(CodecError::InvalidFps(0))
        ));
        assert!(matches!(
            config.clone().with_bitrate(0),
            Err(CodecError::InvalidBitrate(0))
        ));
        assert!(matches!(
            config.clone().with_gop(0),
            Err(CodecError::InvalidGop(0))
        ));
        assert!(config.clone().with_fps(60).is_ok());
        assert!(config.with_input_format(PixelFormat::Nv12).is_ok());
        assert!(!CodecKind::H264.is_raw());
        assert!(CodecKind::H264.is_native());
        assert!(CodecKind::Raw.is_raw());
    }

    #[test]
    fn low_latency_defaults_and_overrides() {
        let default = LowLatencySettings::default();
        assert!(default.no_b_frames());
        assert!(default.zero_reorder_delay());
        assert!(!default.intra_refresh());
        assert!(default.is_low_latency());
        let custom = LowLatencySettings::new(false, false, true);
        assert!(custom.intra_refresh());
        assert!(!custom.is_low_latency());
        let config = raw_config(2, 2, PixelFormat::Bgra8).with_low_latency(custom);
        assert_eq!(config.low_latency(), custom);
    }

    #[test]
    fn encoder_emits_initial_and_periodic_keyframes_with_references() {
        let config = raw_config(2, 2, PixelFormat::Bgra8).with_gop(3).unwrap();
        let input = frame(2, 2, PixelFormat::Bgra8, 1);
        let mut encoder = RawEncoder::new(config).unwrap();
        assert!(encoder.state().needs_keyframe);

        let first = encoder.encode(&input, 10).unwrap();
        assert_eq!(first.meta().sequence, 0);
        assert!(first.meta().keyframe);
        assert!(first.meta().idr);
        assert_eq!(first.meta().depends_on, None);
        assert_eq!(first.meta().config_generation, 0);
        assert!(first.meta().is_intra());

        let second = encoder.encode(&input, 20).unwrap();
        assert_eq!(second.meta().sequence, 1);
        assert!(!second.meta().keyframe);
        assert_eq!(second.meta().depends_on, Some(0));

        let third = encoder.encode(&input, 30).unwrap();
        assert_eq!(third.meta().sequence, 2);
        assert!(!third.meta().keyframe);
        assert_eq!(third.meta().depends_on, Some(1));

        let fourth = encoder.encode(&input, 40).unwrap();
        assert_eq!(fourth.meta().sequence, 3);
        assert!(fourth.meta().keyframe);
        assert_eq!(fourth.meta().depends_on, None);

        encoder.request_keyframe();
        assert!(encoder.state().needs_keyframe);
        let forced = encoder.encode(&input, 50).unwrap();
        assert_eq!(forced.meta().sequence, 4);
        assert!(forced.meta().keyframe);
        assert_eq!(encoder.state().next_sequence, 5);
        assert!(!encoder.state().needs_keyframe);
        assert_eq!(encoder.state().frames_since_keyframe, 0);
        assert!(encoder.flush().unwrap().is_empty());
        assert!(matches!(
            encoder.encode(&frame(4, 4, PixelFormat::Bgra8, 0), 60),
            Err(CodecError::FrameMismatch)
        ));
    }

    #[test]
    fn encoder_reconfigure_forces_new_generation_and_keyframe() {
        let first = raw_config(2, 2, PixelFormat::Bgra8);
        let second = raw_config(4, 4, PixelFormat::Bgra8);
        let mut encoder = RawEncoder::new(first.clone()).unwrap();
        encoder
            .encode(&frame(2, 2, PixelFormat::Bgra8, 1), 0)
            .unwrap();
        encoder.reconfigure(second.clone()).unwrap();
        let state = encoder.state();
        assert!(state.needs_keyframe);
        assert_eq!(state.config_generation, 1);
        assert_eq!(state.next_sequence, 1);
        assert!(matches!(
            encoder.encode(&frame(2, 2, PixelFormat::Bgra8, 1), 10),
            Err(CodecError::FrameMismatch)
        ));
        let key = encoder
            .encode(&frame(4, 4, PixelFormat::Bgra8, 1), 20)
            .unwrap();
        assert_eq!(key.meta().sequence, 1);
        assert!(key.meta().keyframe);
        assert_eq!(key.meta().config_generation, 1);
        encoder.reconfigure(second).unwrap();
        assert_eq!(encoder.state().config_generation, 1);
        assert!(matches!(
            encoder
                .reconfigure(CodecConfig::new(CodecKind::H264, 4, 4, PixelFormat::Bgra8).unwrap()),
            Err(CodecError::UnsupportedCodec(CodecKind::H264))
        ));
    }

    #[test]
    fn raw_codec_roundtrips_and_normalizes_padded_rows() {
        let config = raw_config(4, 2, PixelFormat::Bgra8);
        let padded_layout = FrameLayout::new(PixelFormat::Bgra8, 4, 2, 20).unwrap();
        let mut data = vec![0xEEu8; padded_layout.required_len()];
        for row in 0..2usize {
            for col in 0..16usize {
                data[row * 20 + col] = (row * 100 + col) as u8;
            }
        }
        let padded = Frame::new(padded_layout, data).unwrap();
        let mut encoder = RawEncoder::new(config.clone()).unwrap();
        let encoded = encoder.encode(&padded, 99).unwrap();
        assert_eq!(encoded.payload_len(), 32);
        let expected: Vec<u8> = (0..16u8).chain(100..116u8).collect();
        assert_eq!(encoded.data(), expected.as_slice());

        let mut decoder = RawDecoder::new(config).unwrap();
        let decoded = decoder.decode(&encoded).unwrap();
        assert_eq!(decoded.sequence(), 0);
        assert_eq!(decoded.pts_ns(), 99);
        assert!(decoded.keyframe());
        assert_eq!(decoded.frame().stride(), 16);
        assert_eq!(decoded.frame().data(), expected.as_slice());
        assert_eq!(decoder.state().decoded_frames, 1);
        assert!(!decoder.state().needs_keyframe);
    }

    #[test]
    fn decoder_requires_keyframes_and_recovers_reference_chains() {
        let config = raw_config(2, 2, PixelFormat::Bgra8);
        let payload = vec![7u8; 16];
        let mut decoder = RawDecoder::new(config.clone()).unwrap();
        assert!(decoder.state().needs_keyframe);
        assert_eq!(
            decoder
                .decode(&packet(&config, 0, 0, false, None, payload.clone(), 0))
                .unwrap_err(),
            CodecError::KeyframeRequired
        );
        decoder
            .decode(&packet(&config, 0, 0, true, None, payload.clone(), 0))
            .unwrap();
        assert_eq!(decoder.state().last_sequence, Some(0));
        assert_eq!(
            decoder
                .decode(&packet(&config, 1, 1, false, Some(9), payload.clone(), 0))
                .unwrap_err(),
            CodecError::ReferenceMismatch {
                expected: Some(0),
                actual: Some(9)
            }
        );
        assert!(decoder.state().needs_keyframe);
        assert!(decoder.state().broken);
        assert_eq!(
            decoder
                .decode(&packet(&config, 2, 2, false, Some(1), payload.clone(), 0))
                .unwrap_err(),
            CodecError::KeyframeRequired
        );
        decoder
            .decode(&packet(&config, 2, 2, true, None, payload.clone(), 0))
            .unwrap();
        assert!(!decoder.state().broken);
        decoder
            .decode(&packet(&config, 3, 3, false, Some(2), payload.clone(), 0))
            .unwrap();
        assert_eq!(decoder.state().last_sequence, Some(3));
    }

    #[test]
    fn decoder_recovers_after_malformed_payload_and_config_change() {
        let config = raw_config(2, 2, PixelFormat::Bgra8);
        let mut decoder = RawDecoder::new(config.clone()).unwrap();
        assert_eq!(
            decoder
                .decode(&packet(&config, 0, 0, true, None, vec![0; 15], 0))
                .unwrap_err(),
            CodecError::MalformedPayload {
                expected: 16,
                actual: 15
            }
        );
        assert!(decoder.state().needs_keyframe);
        decoder
            .decode(&packet(&config, 1, 1, true, None, vec![0; 16], 0))
            .unwrap();

        let new_config = raw_config(2, 2, PixelFormat::Rgba8);
        decoder.reconfigure(new_config.clone()).unwrap();
        assert!(decoder.state().needs_keyframe);
        assert_eq!(
            decoder
                .decode(&packet(&config, 2, 2, true, None, vec![0; 16], 0))
                .unwrap_err(),
            CodecError::ConfigMismatch
        );
        decoder
            .decode(&packet(&new_config, 3, 3, true, None, vec![0; 16], 1))
            .unwrap();
        assert_eq!(decoder.config().input_format(), PixelFormat::Rgba8);
        assert!(matches!(
            decoder
                .reconfigure(CodecConfig::new(CodecKind::Hevc, 2, 2, PixelFormat::Rgba8).unwrap()),
            Err(CodecError::UnsupportedCodec(CodecKind::Hevc))
        ));
    }

    #[test]
    fn registry_exposes_only_real_builtin_codecs() {
        let mut registry = CodecRegistry::with_builtin();
        assert_eq!(registry.len(), 1);
        assert!(
            registry
                .find_exact(CodecKind::Raw, Backend::Software)
                .is_some()
        );
        assert!(
            registry
                .find_exact(CodecKind::H264, Backend::Hardware)
                .is_none()
        );
        assert!(
            registry
                .select(CodecKind::H264, Backend::Hardware)
                .is_none()
        );

        let native = CodecConfig::new(CodecKind::H264, 640, 480, PixelFormat::Bgra8).unwrap();
        assert_eq!(
            registry.open_encoder(&native).unwrap_err(),
            CodecError::UnsupportedCodec(CodecKind::H264)
        );
        assert_eq!(
            registry.open_decoder(&native).unwrap_err(),
            CodecError::UnsupportedCodec(CodecKind::H264)
        );

        let info = ImplementationInfo::new(
            ImplementationId::new(7).unwrap(),
            CodecKind::H264,
            Backend::Hardware,
            4096,
            2160,
            true,
        )
        .unwrap()
        .with_available(false);
        registry.register(info.clone()).unwrap();
        assert!(
            registry
                .select(CodecKind::H264, Backend::Hardware)
                .is_none()
        );
        assert_eq!(
            registry.register(info.clone()).unwrap_err(),
            CodecError::DuplicateImplementation { id: info.id() }
        );
        assert_eq!(registry.remove(info.id()), Some(info));

        let raw = raw_config(2, 2, PixelFormat::Bgra8);
        assert!(registry.open_encoder(&raw).is_ok());
        assert!(registry.open_decoder(&raw).is_ok());
        assert!(ImplementationId::new(0).is_err());
        assert!(matches!(
            ImplementationInfo::new(
                ImplementationId::new(8).unwrap(),
                CodecKind::Raw,
                Backend::Software,
                0,
                10,
                true
            ),
            Err(CodecError::InvalidImplementationDimensions { .. })
        ));
        assert_eq!(
            registry
                .select(CodecKind::Raw, Backend::Software)
                .unwrap()
                .id()
                .raw(),
            1
        );
    }
}
