//! 远程桌面推流：直接复用 `rf_session::video` 共享屏幕流引擎。

use std::sync::Arc;

use rf_link::Link;
use rf_session::{Screen, ViewStream};

pub(crate) use rf_session::video::{
    CAP_H264, CAP_TILES, CAP_TILES_V2, DecoderFactory, Media, QualityMode, decode_h264,
    decode_pong, encode_caps, encode_keyframe_request, encode_ping, encode_quality, encode_select,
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
