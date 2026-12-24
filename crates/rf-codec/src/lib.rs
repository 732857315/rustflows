//! 桌面画面编解码：增量 64×64 图块 + LZ4 无损压缩。
//!
//! 硬件 H.264 编解码由各平台后端（`rf-sys-*`）通过 `rf-platform-api` 提供；
//! 本 crate 负责全平台通用的低延迟图块编码路径。

pub mod audio;
pub mod color;
pub mod rft3;
pub mod tiles;

pub use audio::{decode_ima_adpcm, encode_ima_adpcm, is_silent};
pub use color::{
    ColorError, ColorRange, MAX_COLOR_DIMENSION, PackedFormat, YuvMatrix, YuvPlaneData,
    bgra_to_nv12, convert_yuv_to_rgb, nv12_to_bgra,
};
pub use rft3::{
    CopyRectMove, DirtyRectSet, FrameContentProfile, MAGIC_V3, MAX_CACHE_SLOTS, MAX_DIRTY_RECTS,
    Rft3DecodeFeedback, Rft3EncodeStats, Rft3Decoder, Rft3Encoder, TileContentClass,
    apply_copy_rect_in_place, classify_tile_content, detect_scroll_copy_rect, hash_bytes_64,
};
pub use tiles::{BgraRef, EncodeStats, MAX_DIMENSION, TILE, TileDecoder, TileEncoder, TileError};
