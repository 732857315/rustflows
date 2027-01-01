//! 远程桌面推流：直接复用 `rf_session::video` 共享屏幕流引擎。

use std::sync::Arc;

use rf_link::Link;
use rf_session::{Screen, ViewStream};

pub(crate) use rf_session::video::{
    CAP_H264, CAP_TILES, CAP_TILES_V2, CAP_TILES_V3, DecoderFactory, Media, QualityMode,
    decode_capture_error, decode_h264, decode_pong, decode_privacy_state,
    decode_sleep_on_disconnect_state, encode_caps, encode_focus_hint, encode_keyframe_request,
    encode_ping, encode_privacy_set, encode_quality, encode_rtt_report, encode_select,
    encode_sleep_on_disconnect_set, encode_stream_config, encode_tile_ack, encode_tile_miss,
};
#[cfg(test)]
pub(crate) use rf_session::video::{Capture, EncoderFactory};

/// 远程桌面默认立即开始推流（非暂停模式）。
pub(crate) fn start(
    link: Arc<Link>,
    displays: &[Screen],
    media: Media,
) -> Result<Box<dyn ViewStream>, String> {
    rf_session::video::start_stream(link, displays, media, false)
}
