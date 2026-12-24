//! Android / Meta Quest / PICO 硬件 H.264 解码器（NDK `libmediandk.so` `AMediaCodec`）。
//!
//! - 纯 C ABI 绑定（API 21+），无需任何 Java/Kotlin 代码；
//! - 自动从 Annex B 字节流提取 SPS / PPS 配置硬件解码器，兼容 NV12 / NV21 / I420 输出；
//! - `split_nals` 与 YUV420→BGRA 转换在全平台编译以便在桌面主机运行单元测试。

use rf_platform_api::ScreenFrame;

/// 按 Annex B 起始码（`00 00 01` 或 `00 00 00 01`）切分 NAL 单元（返回不含起始码的切片）。
pub fn split_nals(mut data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    while let Some((pos, sc_len)) = find_start_code(data) {
        data = &data[pos + sc_len..];
        let end = find_start_code(data).map_or(data.len(), |(p, _)| p);
        if end > 0 {
            out.push(&data[..end]);
        }
        data = &data[end..];
    }
    out
}

/// 从 H.264 SPS NAL 单元解析精确裁剪后的视频宽高（兼容 Baseline/Main/High 等 Profile 与 16px 宏块裁剪）。
pub fn parse_sps_dimensions(nal: &[u8]) -> Option<(u32, u32)> {
    if nal.len() < 4 || (nal[0] & 0x1F) != 7 {
        return None;
    }
    // 剥离 Annex B 防竞争字节 0x00 0x00 0x03 -> 0x00 0x00。
    let body = &nal[1..];
    let mut rbsp = Vec::with_capacity(body.len());
    let mut i = 0;
    while i < body.len() {
        if i + 2 < body.len() && body[i] == 0 && body[i + 1] == 0 && body[i + 2] == 3 {
            rbsp.push(0);
            rbsp.push(0);
            i += 3;
        } else {
            rbsp.push(body[i]);
            i += 1;
        }
    }

    struct Bits<'a> {
        data: &'a [u8],
        bit: usize,
    }
    impl Bits<'_> {
        fn read_bit(&mut self) -> Option<u32> {
            let byte = *self.data.get(self.bit / 8)?;
            let shift = 7 - (self.bit % 8);
            self.bit += 1;
            Some(u32::from((byte >> shift) & 1))
        }
        fn read_bits(&mut self, n: usize) -> Option<u32> {
            let mut v = 0u32;
            for _ in 0..n {
                v = (v << 1) | self.read_bit()?;
            }
            Some(v)
        }
        fn read_ue(&mut self) -> Option<u32> {
            let mut zeros = 0usize;
            while self.read_bit()? == 0 {
                zeros += 1;
                if zeros > 31 {
                    return None;
                }
            }
            if zeros == 0 {
                return Some(0);
            }
            let suffix = self.read_bits(zeros)?;
            ((1u32 << zeros).checked_sub(1))?.checked_add(suffix)
        }
        fn read_se(&mut self) -> Option<i32> {
            let ue = self.read_ue()?;
            let mag = ue.div_ceil(2) as i32;
            Some(if ue % 2 == 1 { mag } else { -mag })
        }
    }

    let mut b = Bits {
        data: &rbsp,
        bit: 0,
    };
    let profile_idc = b.read_bits(8)?;
    let _ = b.read_bits(16)?; // constraint flags + level_idc
    let _ = b.read_ue()?; // seq_parameter_set_id

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane_flag = 0u32;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = b.read_ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = b.read_bit()?;
        }
        let _ = b.read_ue()?; // bit_depth_luma_minus8
        let _ = b.read_ue()?; // bit_depth_chroma_minus8
        let _ = b.read_bit()?; // qpprime_y_zero_transform_bypass_flag
        if b.read_bit()? == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for idx in 0..count {
                if b.read_bit()? == 1 {
                    let size = if idx < 6 { 16 } else { 64 };
                    let mut last_scale = 8i32;
                    let mut next_scale = 8i32;
                    for _ in 0..size {
                        if next_scale != 0 {
                            let delta = b.read_se()?;
                            next_scale = (last_scale + delta + 256) % 256;
                        }
                        if next_scale != 0 {
                            last_scale = next_scale;
                        }
                    }
                }
            }
        }
    }
    let _ = b.read_ue()?; // log2_max_frame_num_minus4
    let poc_type = b.read_ue()?;
    if poc_type == 0 {
        let _ = b.read_ue()?;
    } else if poc_type == 1 {
        let _ = b.read_bit()?;
        let _ = b.read_se()?;
        let _ = b.read_se()?;
        let n = b.read_ue()?.min(256);
        for _ in 0..n {
            let _ = b.read_se()?;
        }
    }
    let _ = b.read_ue()?; // max_num_ref_frames
    let _ = b.read_bit()?; // gaps_in_frame_num_value_allowed_flag
    let pic_width_mbs_m1 = b.read_ue()?;
    let pic_height_map_m1 = b.read_ue()?;
    let frame_mbs_only = b.read_bit()?;
    if frame_mbs_only == 0 {
        let _ = b.read_bit()?; // mb_adaptive_frame_field_flag
    }
    let _ = b.read_bit()?; // direct_8x8_inference_flag
    let (crop_l, crop_r, crop_t, crop_b) = if b.read_bit()? == 1 {
        (b.read_ue()?, b.read_ue()?, b.read_ue()?, b.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };
    let chroma_array = if separate_colour_plane_flag == 0 {
        chroma_format_idc
    } else {
        0
    };
    let (sub_w, sub_h) = match chroma_array {
        0 => (1u32, 1u32),
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let crop_unit_x = sub_w;
    let crop_unit_y = sub_h.checked_mul(2u32.checked_sub(frame_mbs_only)?)?;
    let raw_w = pic_width_mbs_m1.checked_add(1)?.checked_mul(16)?;
    let raw_h = pic_height_map_m1
        .checked_add(1)?
        .checked_mul(16)?
        .checked_mul(2u32.checked_sub(frame_mbs_only)?)?;
    let w = raw_w.checked_sub(crop_l.checked_add(crop_r)?.checked_mul(crop_unit_x)?)?;
    let h = raw_h.checked_sub(crop_t.checked_add(crop_b)?.checked_mul(crop_unit_y)?)?;
    (w > 0 && h > 0 && w <= 8192 && h <= 8192).then_some((w, h))
}

fn find_start_code(data: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                return Some((i, 3));
            }
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, 4));
            }
        }
        i += 1;
    }
    None
}

#[inline]
fn yuv_pixel_to_bgra(y: u8, u: u8, v: u8) -> [u8; 4] {
    let c = i32::from(y) - 16;
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    let r = ((298 * c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
    let g = ((298 * c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
    let b = ((298 * c + 516 * d + 128) >> 8).clamp(0, 255) as u8;
    [b, g, r, 255]
}

/// 将半平面 NV12（Y 平面 + UV 交错平面）或 NV21（VU 交错）解码输出转为紧凑 BGRA 帧。
#[allow(clippy::too_many_arguments)]
pub fn nv12_to_bgra(
    buf: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    slice_height: usize,
    crop_x: usize,
    crop_y: usize,
    swap_uv: bool,
) -> Option<ScreenFrame> {
    if width == 0 || height == 0 || stride < crop_x + width || slice_height < crop_y + height {
        return None;
    }
    let uv_base = stride.checked_mul(slice_height)?;
    let uv_rows = (crop_y + height).div_ceil(2);
    let need = uv_base.checked_add(stride.checked_mul(uv_rows)?)?;
    if buf.len() < need {
        return None;
    }
    let mut out = vec![0u8; width * height * 4];
    for row in 0..height {
        let sy = crop_y + row;
        let y_row = sy * stride;
        let uv_row = uv_base + (sy / 2) * stride;
        let dst_row = row * width * 4;
        for col in 0..width {
            let sx = crop_x + col;
            let y = buf[y_row + sx];
            let uv_idx = uv_row + (sx & !1);
            let (u, v) = if swap_uv {
                (buf[uv_idx + 1], buf[uv_idx])
            } else {
                (buf[uv_idx], buf[uv_idx + 1])
            };
            let px = yuv_pixel_to_bgra(y, u, v);
            let d = dst_row + col * 4;
            out[d..d + 4].copy_from_slice(&px);
        }
    }
    Some(ScreenFrame {
        width: width as u32,
        height: height as u32,
        stride: width * 4,
        data: out,
    })
}

/// 将全平面 I420（Y + U + V 三个独立平面）解码输出转为紧凑 BGRA 帧。
#[allow(clippy::too_many_arguments)]
pub fn i420_to_bgra(
    buf: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    slice_height: usize,
    crop_x: usize,
    crop_y: usize,
) -> Option<ScreenFrame> {
    if width == 0 || height == 0 || stride < crop_x + width || slice_height < crop_y + height {
        return None;
    }
    let y_size = stride.checked_mul(slice_height)?;
    let uv_stride = stride.div_ceil(2);
    let uv_plane = uv_stride.checked_mul(slice_height.div_ceil(2))?;
    let u_base = y_size;
    let v_base = y_size.checked_add(uv_plane)?;
    let need = v_base.checked_add(uv_plane)?;
    if buf.len() < need {
        return None;
    }
    let mut out = vec![0u8; width * height * 4];
    for row in 0..height {
        let sy = crop_y + row;
        let y_row = sy * stride;
        let c_row = (sy / 2) * uv_stride;
        let dst_row = row * width * 4;
        for col in 0..width {
            let sx = crop_x + col;
            let y = buf[y_row + sx];
            let u = buf[u_base + c_row + sx / 2];
            let v = buf[v_base + c_row + sx / 2];
            let px = yuv_pixel_to_bgra(y, u, v);
            let d = dst_row + col * 4;
            out[d..d + 4].copy_from_slice(&px);
        }
    }
    Some(ScreenFrame {
        width: width as u32,
        height: height as u32,
        stride: width * 4,
        data: out,
    })
}

/// 将紧凑或带步幅的 BGRA 画面转换为半平面 NV12（Y + UV 交错，尺寸对齐为偶数）。
pub fn bgra_to_nv12(frame: &ScreenFrame, out_w: usize, out_h: usize) -> Option<Vec<u8>> {
    bgra_to_nv12_strided(frame, out_w, out_h, out_w, out_h)
}

/// 将 BGRA 画面零分配写入调用方提供的 NV12 目标缓冲（按编码器硬件 `dst_stride` / `dst_slice_height` 对齐），
/// 返回写入字节数；当尺寸非法或目标缓冲不足时返回 `None`。
pub fn bgra_to_nv12_into(
    frame: &ScreenFrame,
    out_w: usize,
    out_h: usize,
    dst_stride: usize,
    dst_slice_height: usize,
    dst: &mut [u8],
) -> Option<usize> {
    if out_w < 2 || out_h < 2 || (out_w & 1) != 0 || (out_h & 1) != 0 {
        return None;
    }
    let src_w = frame.width as usize;
    let src_h = frame.height as usize;
    if src_w < out_w || src_h < out_h || frame.stride < out_w * 4 {
        return None;
    }
    let need_src = (out_h - 1).checked_mul(frame.stride)?.checked_add(out_w * 4)?;
    if frame.data.len() < need_src {
        return None;
    }
    let stride = dst_stride.max(out_w);
    let slice_h = dst_slice_height.max(out_h);
    let y_size = stride.checked_mul(slice_h)?;
    let uv_size = stride.checked_mul(out_h / 2)?;
    let total = y_size.checked_add(uv_size)?;
    if dst.len() < total {
        return None;
    }
    let (y_plane, uv_plane) = dst[..total].split_at_mut(y_size);
    for row in 0..out_h {
        let src_row = &frame.data[row * frame.stride..row * frame.stride + out_w * 4];
        let dst_y = &mut y_plane[row * stride..row * stride + out_w];
        for (px, y_out) in src_row.chunks_exact(4).zip(dst_y.iter_mut()) {
            let b = i32::from(px[0]);
            let g = i32::from(px[1]);
            let r = i32::from(px[2]);
            *y_out = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(16, 235) as u8;
        }
    }
    for row in (0..out_h).step_by(2) {
        let r0 = &frame.data[row * frame.stride..row * frame.stride + out_w * 4];
        let r1 = &frame.data[(row + 1) * frame.stride..(row + 1) * frame.stride + out_w * 4];
        let dst_uv = &mut uv_plane[(row / 2) * stride..(row / 2) * stride + out_w];
        for col in (0..out_w).step_by(2) {
            let p0 = col * 4;
            let p1 = p0 + 4;
            let b = (i32::from(r0[p0]) + i32::from(r0[p1]) + i32::from(r1[p0]) + i32::from(r1[p1]))
                >> 2;
            let g = (i32::from(r0[p0 + 1])
                + i32::from(r0[p1 + 1])
                + i32::from(r1[p0 + 1])
                + i32::from(r1[p1 + 1]))
                >> 2;
            let r = (i32::from(r0[p0 + 2])
                + i32::from(r0[p1 + 2])
                + i32::from(r1[p0 + 2])
                + i32::from(r1[p1 + 2]))
                >> 2;
            let u = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
            let v = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
            dst_uv[col] = u;
            dst_uv[col + 1] = v;
        }
    }
    Some(total)
}

/// 将 BGRA 画面转换为按编码器硬件 `dst_stride` / `dst_slice_height` 对齐的半平面 NV12
/// （适配高通 Snapdragon XR2 / 骁龙手机等 128 字节行对齐的 `c2.qti.avc.encoder` 输入缓冲）。
pub fn bgra_to_nv12_strided(
    frame: &ScreenFrame,
    out_w: usize,
    out_h: usize,
    dst_stride: usize,
    dst_slice_height: usize,
) -> Option<Vec<u8>> {
    let stride = dst_stride.max(out_w);
    let slice_h = dst_slice_height.max(out_h);
    let total = stride
        .checked_mul(slice_h)?
        .checked_add(stride.checked_mul(out_h / 2)?)?;
    let mut out = vec![0u8; total];
    bgra_to_nv12_into(frame, out_w, out_h, dst_stride, dst_slice_height, &mut out)?;
    Some(out)
}

/// 将紧凑或带步幅的 BGRA 画面转换为全平面 I420（Y + U + V，尺寸对齐为偶数）。
pub fn bgra_to_i420(frame: &ScreenFrame, out_w: usize, out_h: usize) -> Option<Vec<u8>> {
    bgra_to_i420_strided(frame, out_w, out_h, out_w, out_h)
}

/// 将 BGRA 画面零分配写入调用方提供的 I420 目标缓冲，返回写入字节数。
pub fn bgra_to_i420_into(
    frame: &ScreenFrame,
    out_w: usize,
    out_h: usize,
    dst_stride: usize,
    dst_slice_height: usize,
    dst: &mut [u8],
) -> Option<usize> {
    if out_w < 2 || out_h < 2 || (out_w & 1) != 0 || (out_h & 1) != 0 {
        return None;
    }
    let src_w = frame.width as usize;
    let src_h = frame.height as usize;
    if src_w < out_w || src_h < out_h || frame.stride < out_w * 4 {
        return None;
    }
    let need_src = (out_h - 1).checked_mul(frame.stride)?.checked_add(out_w * 4)?;
    if frame.data.len() < need_src {
        return None;
    }
    let stride = dst_stride.max(out_w);
    let slice_h = dst_slice_height.max(out_h);
    let y_size = stride.checked_mul(slice_h)?;
    let uv_stride = stride.div_ceil(2);
    let uv_slice_h = slice_h.div_ceil(2);
    let uv_size = uv_stride.checked_mul(uv_slice_h)?;
    let total = y_size.checked_add(uv_size.checked_mul(2)?)?;
    if dst.len() < total {
        return None;
    }
    let (y_plane, rest) = dst[..total].split_at_mut(y_size);
    let (u_plane, v_plane) = rest.split_at_mut(uv_size);
    for row in 0..out_h {
        let src_row = &frame.data[row * frame.stride..row * frame.stride + out_w * 4];
        let dst_y = &mut y_plane[row * stride..row * stride + out_w];
        for (px, y_out) in src_row.chunks_exact(4).zip(dst_y.iter_mut()) {
            let b = i32::from(px[0]);
            let g = i32::from(px[1]);
            let r = i32::from(px[2]);
            *y_out = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(16, 235) as u8;
        }
    }
    let uv_w = out_w / 2;
    for row in (0..out_h).step_by(2) {
        let r0 = &frame.data[row * frame.stride..row * frame.stride + out_w * 4];
        let r1 = &frame.data[(row + 1) * frame.stride..(row + 1) * frame.stride + out_w * 4];
        let ur = &mut u_plane[(row / 2) * uv_stride..(row / 2) * uv_stride + uv_w];
        let vr = &mut v_plane[(row / 2) * uv_stride..(row / 2) * uv_stride + uv_w];
        for col in (0..out_w).step_by(2) {
            let p0 = col * 4;
            let p1 = p0 + 4;
            let b = (i32::from(r0[p0]) + i32::from(r0[p1]) + i32::from(r1[p0]) + i32::from(r1[p1]))
                >> 2;
            let g = (i32::from(r0[p0 + 1])
                + i32::from(r0[p1 + 1])
                + i32::from(r1[p0 + 1])
                + i32::from(r1[p1 + 1]))
                >> 2;
            let r = (i32::from(r0[p0 + 2])
                + i32::from(r0[p1 + 2])
                + i32::from(r1[p0 + 2])
                + i32::from(r1[p1 + 2]))
                >> 2;
            ur[col / 2] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
            vr[col / 2] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
        }
    }
    Some(total)
}

/// 将 BGRA 画面转换为按编码器硬件 `dst_stride` / `dst_slice_height` 对齐的全平面 I420。
pub fn bgra_to_i420_strided(
    frame: &ScreenFrame,
    out_w: usize,
    out_h: usize,
    dst_stride: usize,
    dst_slice_height: usize,
) -> Option<Vec<u8>> {
    let stride = dst_stride.max(out_w);
    let slice_h = dst_slice_height.max(out_h);
    let y_size = stride.checked_mul(slice_h)?;
    let uv_stride = stride.div_ceil(2);
    let uv_slice_h = slice_h.div_ceil(2);
    let uv_size = uv_stride.checked_mul(uv_slice_h)?;
    let mut out = vec![0u8; y_size.checked_add(uv_size.checked_mul(2)?)?];
    bgra_to_i420_into(frame, out_w, out_h, dst_stride, dst_slice_height, &mut out)?;
    Some(out)
}

#[cfg(target_os = "android")]
pub(crate) use native::{MediaCodecDecoder, MediaCodecEncoder};

#[cfg(target_os = "android")]
mod native {
    use std::ffi::{CStr, c_char, c_void};
    use std::sync::OnceLock;

    use rf_platform_api::{EncodedVideo, PlatformError, ScreenFrame, VideoDecoder, VideoEncoder};

    use super::{
        bgra_to_i420_into, bgra_to_nv12_into, i420_to_bgra, nv12_to_bgra, parse_sps_dimensions,
        split_nals,
    };

    type AMediaCodec = c_void;
    type AMediaFormat = c_void;
    type MediaStatus = i32;
    type GetRectFn = unsafe extern "C" fn(
        *mut AMediaFormat,
        *const c_char,
        *mut i32,
        *mut i32,
        *mut i32,
        *mut i32,
    ) -> bool;
    type GetInputFormatFn = unsafe extern "C" fn(*mut AMediaCodec) -> *mut AMediaFormat;

    const AMEDIA_OK: MediaStatus = 0;
    const AMEDIACODEC_CONFIGURE_FLAG_ENCODE: u32 = 1;
    const AMEDIACODEC_BUFFER_FLAG_KEY_FRAME: u32 = 1;
    const AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG: u32 = 2;
    const AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED: isize = -3;
    const AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED: isize = -2;
    const AMEDIACODEC_INFO_TRY_AGAIN_LATER: isize = -1;

    const COLOR_FORMAT_YUV420_PLANAR: i32 = 19; // I420
    const COLOR_FORMAT_YUV420_PACKED_PLANAR: i32 = 20; // I420 packed
    const COLOR_FORMAT_YUV420_SEMIPLANAR: i32 = 21; // NV12
    const COLOR_FORMAT_NV21: i32 = 17; // ImageFormat.NV21 (VU 交错)
    const RTLD_DEFAULT: *mut c_void = std::ptr::null_mut();

    #[repr(C)]
    #[derive(Default)]
    struct AMediaCodecBufferInfo {
        offset: i32,
        size: i32,
        presentation_time_us: i64,
        flags: u32,
    }

    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    /// API 28+ `AMediaFormat_getRect` 动态查找：在 minSdk 26 链接环境下安全兼容，
    /// 在 Android 9–15 / Meta Quest 3（API 34）上精准读取 NDK `crop` 裁剪矩形（修复 1080p 输出 1088px 导致的黑屏）。
    fn get_rect_fn() -> Option<GetRectFn> {
        static FN: OnceLock<Option<GetRectFn>> = OnceLock::new();
        *FN.get_or_init(|| {
            // SAFETY: RTLD_DEFAULT 与静态 NUL 结尾符号名均合法。
            let ptr = unsafe { dlsym(RTLD_DEFAULT, c"AMediaFormat_getRect".as_ptr()) };
            if ptr.is_null() {
                None
            } else {
                // SAFETY: libmediandk.so 中 AMediaFormat_getRect 的 C ABI 签名与 GetRectFn 完全一致。
                Some(unsafe { std::mem::transmute::<*mut c_void, GetRectFn>(ptr) })
            }
        })
    }

    /// API 28+ `AMediaCodec_getInputFormat` 动态查找：精确读取硬件编码器的 `stride` 与 `slice-height`，
    /// 避免高通骁龙 / Quest 3 XR2 硬件编码器 128 字节行对齐导致绿条花屏。
    fn get_input_format_fn() -> Option<GetInputFormatFn> {
        static FN: OnceLock<Option<GetInputFormatFn>> = OnceLock::new();
        *FN.get_or_init(|| {
            // SAFETY: RTLD_DEFAULT 与静态 NUL 结尾符号名均合法。
            let ptr = unsafe { dlsym(RTLD_DEFAULT, c"AMediaCodec_getInputFormat".as_ptr()) };
            if ptr.is_null() {
                None
            } else {
                // SAFETY: libmediandk.so 中 AMediaCodec_getInputFormat 的 C ABI 签名与 GetInputFormatFn 完全一致。
                Some(unsafe { std::mem::transmute::<*mut c_void, GetInputFormatFn>(ptr) })
            }
        })
    }

    #[link(name = "mediandk")]
    unsafe extern "C" {
        fn AMediaCodec_createDecoderByType(mime_type: *const c_char) -> *mut AMediaCodec;
        fn AMediaCodec_createEncoderByType(mime_type: *const c_char) -> *mut AMediaCodec;
        fn AMediaCodec_createCodecByName(name: *const c_char) -> *mut AMediaCodec;
        fn AMediaCodec_delete(codec: *mut AMediaCodec) -> MediaStatus;
        fn AMediaCodec_setParameters(
            codec: *mut AMediaCodec,
            params: *const AMediaFormat,
        ) -> MediaStatus;
        fn AMediaCodec_configure(
            codec: *mut AMediaCodec,
            format: *const AMediaFormat,
            surface: *mut c_void,
            crypto: *mut c_void,
            flags: u32,
        ) -> MediaStatus;
        fn AMediaCodec_start(codec: *mut AMediaCodec) -> MediaStatus;
        fn AMediaCodec_stop(codec: *mut AMediaCodec) -> MediaStatus;
        fn AMediaCodec_dequeueInputBuffer(codec: *mut AMediaCodec, timeout_us: i64) -> isize;
        fn AMediaCodec_getInputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            out_size: *mut usize,
        ) -> *mut u8;
        fn AMediaCodec_queueInputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            offset: usize,
            size: usize,
            time: u64,
            flags: u32,
        ) -> MediaStatus;
        fn AMediaCodec_dequeueOutputBuffer(
            codec: *mut AMediaCodec,
            info: *mut AMediaCodecBufferInfo,
            timeout_us: i64,
        ) -> isize;
        fn AMediaCodec_getOutputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            out_size: *mut usize,
        ) -> *mut u8;
        fn AMediaCodec_releaseOutputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            render: bool,
        ) -> MediaStatus;
        fn AMediaCodec_getOutputFormat(codec: *mut AMediaCodec) -> *mut AMediaFormat;

        fn AMediaFormat_new() -> *mut AMediaFormat;
        fn AMediaFormat_delete(format: *mut AMediaFormat) -> MediaStatus;
        fn AMediaFormat_setString(
            format: *mut AMediaFormat,
            name: *const c_char,
            value: *const c_char,
        );
        fn AMediaFormat_setInt32(format: *mut AMediaFormat, name: *const c_char, value: i32);
        fn AMediaFormat_setBuffer(
            format: *mut AMediaFormat,
            name: *const c_char,
            data: *const c_void,
            size: usize,
        );
        fn AMediaFormat_getInt32(
            format: *mut AMediaFormat,
            name: *const c_char,
            out: *mut i32,
        ) -> bool;
    }

    #[derive(Debug, Clone, Copy)]
    struct OutputSpec {
        width: usize,
        height: usize,
        stride: usize,
        slice_height: usize,
        crop_x: usize,
        crop_y: usize,
        color_format: i32,
    }

    impl Default for OutputSpec {
        fn default() -> Self {
            Self {
                width: 1920,
                height: 1080,
                stride: 1920,
                slice_height: 1080,
                crop_x: 0,
                crop_y: 0,
                color_format: COLOR_FORMAT_YUV420_SEMIPLANAR,
            }
        }
    }

    /// Android / Meta Quest / PICO 硬件 H.264 解码器（自动降级 `c2.android.avc.decoder` 兜底）。
    pub(crate) struct MediaCodecDecoder {
        codec: *mut AMediaCodec,
        sps: Option<Vec<u8>>,
        pps: Option<Vec<u8>>,
        sps_dims: Option<(usize, usize)>,
        spec: OutputSpec,
        pts_us: u64,
        use_software: bool,
        decoded_any: bool,
        convert_failures: u32,
    }

    impl std::fmt::Debug for MediaCodecDecoder {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MediaCodecDecoder")
                .field("configured", &(!self.codec.is_null()))
                .field("use_software", &self.use_software)
                .field("spec", &self.spec)
                .finish()
        }
    }

    // SAFETY: AMediaCodec 仅在持有 `&mut self` 的解码线程中顺序调用，且析构时独占销毁。
    unsafe impl Send for MediaCodecDecoder {}

    impl MediaCodecDecoder {
        pub(crate) fn new() -> Self {
            Self {
                codec: std::ptr::null_mut(),
                sps: None,
                pps: None,
                sps_dims: None,
                spec: OutputSpec::default(),
                pts_us: 0,
                use_software: false,
                decoded_any: false,
                convert_failures: 0,
            }
        }

        fn destroy(&mut self) {
            if !self.codec.is_null() {
                // SAFETY: codec 由 AMediaCodec_create* 创建且尚未释放。
                unsafe { AMediaCodec_stop(self.codec) };
                // SAFETY: stop 后释放同一 codec 实例并置空指针。
                unsafe { AMediaCodec_delete(self.codec) };
                self.codec = std::ptr::null_mut();
            }
        }

        fn try_open_codec(
            software_name: Option<&CStr>,
            color_format: Option<i32>,
            low_latency: bool,
            (init_w, init_h): (i32, i32),
            csd0: &[u8],
            csd1: &[u8],
        ) -> Option<*mut AMediaCodec> {
            let codec = match software_name {
                // SAFETY: 静态 NUL 结尾解码器名，返回新分配实例或空指针。
                Some(name) => unsafe { AMediaCodec_createCodecByName(name.as_ptr()) },
                // SAFETY: 静态 NUL 结尾 MIME 字符串，返回新分配实例或空指针。
                None => unsafe { AMediaCodec_createDecoderByType(c"video/avc".as_ptr()) },
            };
            if codec.is_null() {
                return None;
            }
            // SAFETY: 创建新的 AMediaFormat，本函数退出前确保 delete。
            let fmt = unsafe { AMediaFormat_new() };
            if fmt.is_null() {
                // SAFETY: codec 有效且尚未启动，直接释放。
                unsafe { AMediaCodec_delete(codec) };
                return None;
            }
            // SAFETY: fmt 有效，键值均为合法静态 NUL 字符串。
            unsafe { AMediaFormat_setString(fmt, c"mime".as_ptr(), c"video/avc".as_ptr()) };
            // SAFETY: fmt 有效，写入 SPS 解析出的实际分辨率。
            unsafe { AMediaFormat_setInt32(fmt, c"width".as_ptr(), init_w) };
            // SAFETY: 同上。
            unsafe { AMediaFormat_setInt32(fmt, c"height".as_ptr(), init_h) };
            if let Some(cf) = color_format {
                // SAFETY: fmt 有效，优先请求标准线性 NV12/I420 输出以避免高通 UBWC 压缩布局。
                unsafe { AMediaFormat_setInt32(fmt, c"color-format".as_ptr(), cf) };
            }
            if low_latency {
                // SAFETY: fmt 有效，请求低延迟解码（API 30+ 生效，不支持时由外层回退关闭）。
                unsafe { AMediaFormat_setInt32(fmt, c"low-latency".as_ptr(), 1) };
            }
            // SAFETY: csd0 在调用期间有效，AMediaFormat 内部会拷贝缓冲。
            unsafe {
                AMediaFormat_setBuffer(fmt, c"csd-0".as_ptr(), csd0.as_ptr().cast(), csd0.len());
            }
            // SAFETY: csd1 在调用期间有效。
            unsafe {
                AMediaFormat_setBuffer(fmt, c"csd-1".as_ptr(), csd1.as_ptr().cast(), csd1.len());
            }
            // SAFETY: codec 与 fmt 均有效，无 Surface / Crypto，flags=0 表示解码器。
            let cfg_rc = unsafe {
                AMediaCodec_configure(
                    codec,
                    fmt,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    0,
                )
            };
            // SAFETY: configure 已复制参数，释放 fmt。
            unsafe { AMediaFormat_delete(fmt) };
            if cfg_rc != AMEDIA_OK {
                // SAFETY: 配置失败时释放 codec。
                unsafe { AMediaCodec_delete(codec) };
                return None;
            }
            // SAFETY: codec 已成功配置。
            let start_rc = unsafe { AMediaCodec_start(codec) };
            if start_rc != AMEDIA_OK {
                // SAFETY: 启动失败时释放 codec。
                unsafe { AMediaCodec_delete(codec) };
                return None;
            }
            Some(codec)
        }

        fn ensure_started(&mut self) -> Result<bool, PlatformError> {
            if !self.codec.is_null() {
                return Ok(true);
            }
            let (Some(sps), Some(pps)) = (&self.sps, &self.pps) else {
                return Ok(false);
            };
            let (init_w, init_h) = self
                .sps_dims
                .map(|(w, h)| (w.clamp(64, 4096) as i32, h.clamp(64, 4096) as i32))
                .unwrap_or((1920, 1080));
            self.spec = OutputSpec {
                width: init_w as usize,
                height: init_h as usize,
                stride: init_w as usize,
                slice_height: init_h as usize,
                crop_x: 0,
                crop_y: 0,
                color_format: COLOR_FORMAT_YUV420_SEMIPLANAR,
            };

            let mut csd0 = Vec::with_capacity(4 + sps.len());
            csd0.extend_from_slice(&[0, 0, 0, 1]);
            csd0.extend_from_slice(sps);
            let mut csd1 = Vec::with_capacity(4 + pps.len());
            csd1.extend_from_slice(&[0, 0, 0, 1]);
            csd1.extend_from_slice(pps);

            // 分级尝试配置解码器：优先硬件线性 NV12 + 低延迟，逐级回退至标准硬件与软解 c2.android.avc.decoder。
            let attempts: &[(Option<&CStr>, Option<i32>, bool)] = if self.use_software {
                &[
                    (
                        Some(c"c2.android.avc.decoder"),
                        Some(COLOR_FORMAT_YUV420_SEMIPLANAR),
                        false,
                    ),
                    (
                        Some(c"c2.android.avc.decoder"),
                        Some(COLOR_FORMAT_YUV420_PLANAR),
                        false,
                    ),
                    (Some(c"c2.android.avc.decoder"), None, false),
                ]
            } else {
                &[
                    (None, Some(COLOR_FORMAT_YUV420_SEMIPLANAR), true),
                    (None, Some(COLOR_FORMAT_YUV420_SEMIPLANAR), false),
                    (None, Some(COLOR_FORMAT_YUV420_PLANAR), false),
                    (None, None, false),
                    (
                        Some(c"c2.android.avc.decoder"),
                        Some(COLOR_FORMAT_YUV420_SEMIPLANAR),
                        false,
                    ),
                    (
                        Some(c"c2.android.avc.decoder"),
                        Some(COLOR_FORMAT_YUV420_PLANAR),
                        false,
                    ),
                ]
            };

            let mut opened = None;
            for &(sw, cf, ll) in attempts {
                if let Some(codec) =
                    Self::try_open_codec(sw, cf, ll, (init_w, init_h), &csd0, &csd1)
                {
                    if sw.is_some() {
                        self.use_software = true;
                    }
                    opened = Some(codec);
                    break;
                }
            }
            let Some(codec) = opened else {
                return Err(PlatformError::Failed(
                    "Android MediaCodec 无法启动 video/avc 解码器".to_owned(),
                ));
            };
            self.codec = codec;
            self.convert_failures = 0;
            let _ = self.queue_bytes(&csd0, AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG);
            let _ = self.queue_bytes(&csd1, AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG);
            Ok(true)
        }

        fn drain_discard_outputs(&mut self) -> bool {
            let mut freed = false;
            for _ in 0..8 {
                let mut info = AMediaCodecBufferInfo::default();
                // SAFETY: codec 已启动，非阻塞取出已就绪输出缓冲以腾空解码器管线。
                let out_idx = unsafe { AMediaCodec_dequeueOutputBuffer(self.codec, &mut info, 0) };
                if out_idx == AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED {
                    self.refresh_output_format();
                    continue;
                }
                if out_idx == AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED {
                    continue;
                }
                if out_idx < 0 {
                    break;
                }
                // SAFETY: 归还本次取出的输出缓冲，避免解码器因输出队列满而死锁输入队列。
                unsafe { AMediaCodec_releaseOutputBuffer(self.codec, out_idx as usize, false) };
                freed = true;
            }
            freed
        }

        fn queue_bytes(&mut self, bytes: &[u8], flags: u32) -> Result<(), PlatformError> {
            // 先等待 8ms；若输入缓冲满，主动清空待取输出缓冲再重试，避免静默丢包破坏参考帧链。
            let mut idx = -1;
            for attempt in 0..3 {
                let timeout_us = if attempt == 0 { 8_000 } else { 4_000 };
                // SAFETY: codec 已启动；短超时获取空闲输入缓冲。
                idx = unsafe { AMediaCodec_dequeueInputBuffer(self.codec, timeout_us) };
                if idx >= 0 {
                    break;
                }
                let _ = self.drain_discard_outputs();
            }
            if idx < 0 {
                return Err(PlatformError::Failed(
                    "MediaCodec 输入缓冲超时，触发关键帧与软解恢复".to_owned(),
                ));
            }
            let idx = idx as usize;
            let mut cap = 0usize;
            // SAFETY: idx 来自刚刚成功的 dequeueInputBuffer。
            let ptr = unsafe { AMediaCodec_getInputBuffer(self.codec, idx, &mut cap) };
            if ptr.is_null() || cap < bytes.len() {
                return Err(PlatformError::Failed("MediaCodec 输入缓冲不足".to_owned()));
            }
            // SAFETY: ptr 指向长度为 cap 的可写输入缓冲，且 cap >= bytes.len()。
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len()) };
            self.pts_us = self.pts_us.saturating_add(16_667);
            // SAFETY: 将已填充字节提交给解码器队列。
            let rc = unsafe {
                AMediaCodec_queueInputBuffer(self.codec, idx, 0, bytes.len(), self.pts_us, flags)
            };
            if rc != AMEDIA_OK {
                return Err(PlatformError::Failed(format!(
                    "MediaCodec 提交输入帧失败（状态 {rc}）"
                )));
            }
            Ok(())
        }

        fn refresh_output_format(&mut self) {
            // SAFETY: codec 已启动，返回需调用方 delete 的 AMediaFormat。
            let fmt = unsafe { AMediaCodec_getOutputFormat(self.codec) };
            if fmt.is_null() {
                return;
            }
            let get_i32 = |key: &CStr| -> Option<i32> {
                let mut v = 0i32;
                // SAFETY: fmt 有效且 key 为静态 NUL 字符串。
                unsafe { AMediaFormat_getInt32(fmt, key.as_ptr(), &mut v) }.then_some(v)
            };
            let w = get_i32(c"width").unwrap_or(self.spec.width as i32).max(2) as usize;
            let h = get_i32(c"height").unwrap_or(self.spec.height as i32).max(2) as usize;
            let stride = get_i32(c"stride").unwrap_or(w as i32).max(w as i32) as usize;
            let slice_h = get_i32(c"slice-height")
                .unwrap_or(h as i32)
                .max(h as i32) as usize;
            let color = get_i32(c"color-format").unwrap_or(self.spec.color_format);
            // Android NDK (API 28+) 将 H.264 宏块裁剪矩形写入 `"crop"` Rect 键（如 1920x1088 -> 0,0,1919,1079），
            // 而非 4 个分离 int32 键；优先调用 AMediaFormat_getRect，再依次回退 crop-* 与 SPS 尺寸。
            let mut rect_crop = None;
            if let Some(get_rect) = get_rect_fn() {
                let (mut l, mut t, mut r, mut b) = (0i32, 0i32, 0i32, 0i32);
                // SAFETY: fmt 有效，key 为静态 NUL 字符串，4 个输出指针有效。
                if unsafe { get_rect(fmt, c"crop".as_ptr(), &mut l, &mut t, &mut r, &mut b) }
                    && l >= 0
                    && t >= 0
                    && r >= l
                    && b >= t
                {
                    let cw = ((r - l + 1) as usize).min(w);
                    let ch = ((b - t + 1) as usize).min(h);
                    rect_crop = Some((l as usize, t as usize, cw, ch));
                }
            }
            let (crop_x, crop_y, out_w, out_h) = if let Some(rc) = rect_crop {
                rc
            } else if let (Some(cr), Some(cb)) = (get_i32(c"crop-right"), get_i32(c"crop-bottom")) {
                let cl = get_i32(c"crop-left").unwrap_or(0).max(0);
                let ct = get_i32(c"crop-top").unwrap_or(0).max(0);
                let cw = if cr >= cl {
                    ((cr - cl + 1) as usize).min(w)
                } else {
                    w
                };
                let ch = if cb >= ct {
                    ((cb - ct + 1) as usize).min(h)
                } else {
                    h
                };
                (cl as usize, ct as usize, cw, ch)
            } else if let Some((sw, sh)) = self.sps_dims
                && sw <= w
                && sh <= h
            {
                (0, 0, sw, sh)
            } else {
                (0, 0, w, h)
            };
            // SAFETY: 释放上方 AMediaCodec_getOutputFormat 返回的对象。
            unsafe { AMediaFormat_delete(fmt) };
            self.spec = OutputSpec {
                width: out_w,
                height: out_h,
                stride,
                slice_height: slice_h,
                crop_x,
                crop_y,
                color_format: color,
            };
        }

        fn drain_output(&mut self) -> Result<Option<ScreenFrame>, PlatformError> {
            let mut latest = None;
            let max_iters = if self.decoded_any { 8 } else { 16 };
            for _ in 0..max_iters {
                let mut info = AMediaCodecBufferInfo::default();
                let wait = if latest.is_none() {
                    if self.decoded_any { 4_000 } else { 8_000 }
                } else {
                    0
                };
                // SAFETY: codec 已启动，轮询已解码完成帧（首次短等待，后续非阻塞）。
                let out_idx = unsafe { AMediaCodec_dequeueOutputBuffer(self.codec, &mut info, wait) };
                if out_idx == AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED {
                    self.refresh_output_format();
                    continue;
                }
                if out_idx == AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED {
                    continue;
                }
                if out_idx == AMEDIACODEC_INFO_TRY_AGAIN_LATER || out_idx < 0 {
                    break;
                }
                let idx = out_idx as usize;
                let mut out_cap = 0usize;
                // SAFETY: idx 来自本次成功的 dequeueOutputBuffer。
                let ptr = unsafe { AMediaCodec_getOutputBuffer(self.codec, idx, &mut out_cap) };
                if !ptr.is_null() && info.size > 0 {
                    let start = info.offset.max(0) as usize;
                    let end = start.saturating_add(info.size as usize).min(out_cap);
                    if end > start {
                        // SAFETY: start < end <= out_cap，偏移位于有效输出缓冲范围内。
                        let data_ptr = unsafe { ptr.add(start) };
                        // SAFETY: 输出缓冲在 releaseOutputBuffer 前有效且剩余长度至少为 end - start。
                        let slice = unsafe { std::slice::from_raw_parts(data_ptr, end - start) };
                        let s = self.spec;
                        let frame = match s.color_format {
                            COLOR_FORMAT_YUV420_PLANAR | COLOR_FORMAT_YUV420_PACKED_PLANAR => {
                                i420_to_bgra(
                                    slice,
                                    s.width,
                                    s.height,
                                    s.stride,
                                    s.slice_height,
                                    s.crop_x,
                                    s.crop_y,
                                )
                            }
                            COLOR_FORMAT_NV21 => nv12_to_bgra(
                                slice,
                                s.width,
                                s.height,
                                s.stride,
                                s.slice_height,
                                s.crop_x,
                                s.crop_y,
                                true,
                            ),
                            // 兼容 SEMIPLANAR(21) / PACKED_SEMIPLANAR(39) / QCOM / FLEXIBLE 及其他线性 NV12 变体。
                            _ => nv12_to_bgra(
                                slice,
                                s.width,
                                s.height,
                                s.stride,
                                s.slice_height,
                                s.crop_x,
                                s.crop_y,
                                false,
                            )
                            .or_else(|| {
                                i420_to_bgra(
                                    slice,
                                    s.width,
                                    s.height,
                                    s.stride,
                                    s.slice_height,
                                    s.crop_x,
                                    s.crop_y,
                                )
                            }),
                        };
                        if frame.is_some() {
                            self.decoded_any = true;
                            self.convert_failures = 0;
                            latest = frame;
                        } else {
                            self.convert_failures = self.convert_failures.saturating_add(1);
                        }
                    }
                }
                // SAFETY: 归还本次取出的输出缓冲（render=false，无 Surface）。
                unsafe { AMediaCodec_releaseOutputBuffer(self.codec, idx, false) };
                if self.convert_failures >= 3 && !self.use_software {
                    // 某些设备硬件解码器默认输出厂商专有压缩格式（如 UBWC），立即切换至标准软解兜底。
                    self.use_software = true;
                    self.destroy();
                    return Err(PlatformError::Failed(
                        "硬件解码输出格式不受支持，正在切换标准软件解码".to_owned(),
                    ));
                }
            }
            Ok(latest)
        }
    }

    impl Drop for MediaCodecDecoder {
        fn drop(&mut self) {
            self.destroy();
        }
    }

    impl VideoDecoder for MediaCodecDecoder {
        fn decode(&mut self, annex_b: &[u8]) -> Result<Option<ScreenFrame>, PlatformError> {
            let mut params_changed = false;
            let mut has_slice = false;
            for nal in split_nals(annex_b) {
                let kind = nal[0] & 0x1F;
                match kind {
                    7 => {
                        if self.sps.as_deref() != Some(nal) {
                            self.sps_dims =
                                parse_sps_dimensions(nal).map(|(w, h)| (w as usize, h as usize));
                            self.sps = Some(nal.to_vec());
                            params_changed = true;
                        }
                    }
                    8 => {
                        if self.pps.as_deref() != Some(nal) {
                            self.pps = Some(nal.to_vec());
                            params_changed = true;
                        }
                    }
                    1 | 5 => has_slice = true,
                    _ => {}
                }
            }
            if params_changed && !self.codec.is_null() {
                self.destroy();
            }
            if !self.ensure_started()? || !has_slice {
                return Ok(None);
            }
            self.queue_bytes(annex_b, 0)?;
            self.drain_output()
        }

        fn is_software(&self) -> bool {
            self.use_software
        }

        fn prefer_software(&mut self) -> bool {
            if self.use_software {
                return false;
            }
            self.use_software = true;
            self.destroy();
            true
        }

        fn reset_for_keyframe(&mut self) {
            self.destroy();
        }
    }

    /// Android / Meta Quest 硬件 H.264 视频编码器（NDK `libmediandk.so` `AMediaCodec`）。
    ///
    /// 优先硬件 `video/avc` NV12 低延迟编码，不支持时自动回退 I420 与 `c2.android.avc.encoder`；
    /// 自动缓存 SPS/PPS 并在每个 IDR 关键帧前附带，确保观看端中途接入立即可解码。
    pub(crate) struct MediaCodecEncoder {
        codec: *mut AMediaCodec,
        width: usize,
        height: usize,
        in_stride: usize,
        in_slice_height: usize,
        fps: u32,
        color_format: i32,
        pts_us: u64,
        csd: Vec<u8>,
    }

    impl std::fmt::Debug for MediaCodecEncoder {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MediaCodecEncoder")
                .field("width", &self.width)
                .field("height", &self.height)
                .field("fps", &self.fps)
                .field("color_format", &self.color_format)
                .finish()
        }
    }

    // SAFETY: AMediaCodec 仅在持有 `&mut self` 的编码线程中顺序访问，Drop 时独占释放。
    unsafe impl Send for MediaCodecEncoder {}

    impl MediaCodecEncoder {
        fn try_open(
            software_name: Option<&CStr>,
            color_format: i32,
            width: i32,
            height: i32,
            fps: i32,
            bitrate: i32,
            low_latency: bool,
        ) -> Option<*mut AMediaCodec> {
            let codec = match software_name {
                // SAFETY: 静态 NUL 结尾编码器名，返回新实例或 null。
                Some(name) => unsafe { AMediaCodec_createCodecByName(name.as_ptr()) },
                // SAFETY: 静态 NUL 结尾 MIME 类型。
                None => unsafe { AMediaCodec_createEncoderByType(c"video/avc".as_ptr()) },
            };
            if codec.is_null() {
                return None;
            }
            // SAFETY: 创建临时 AMediaFormat，退出前释放。
            let fmt = unsafe { AMediaFormat_new() };
            if fmt.is_null() {
                // SAFETY: codec 尚未启动，直接释放。
                unsafe { AMediaCodec_delete(codec) };
                return None;
            }
            // SAFETY: fmt 有效，键值均为静态 NUL 结尾 C 字符串。
            unsafe { AMediaFormat_setString(fmt, c"mime".as_ptr(), c"video/avc".as_ptr()) };
            // SAFETY: fmt 有效。
            unsafe { AMediaFormat_setInt32(fmt, c"width".as_ptr(), width) };
            // SAFETY: fmt 有效。
            unsafe { AMediaFormat_setInt32(fmt, c"height".as_ptr(), height) };
            // SAFETY: fmt 有效。
            unsafe { AMediaFormat_setInt32(fmt, c"color-format".as_ptr(), color_format) };
            // SAFETY: fmt 有效。
            unsafe { AMediaFormat_setInt32(fmt, c"bitrate".as_ptr(), bitrate) };
            // SAFETY: fmt 有效。
            unsafe { AMediaFormat_setInt32(fmt, c"frame-rate".as_ptr(), fps) };
            // SAFETY: fmt 有效，每 2 秒自动插入一个关键帧。
            unsafe { AMediaFormat_setInt32(fmt, c"i-frame-interval".as_ptr(), 2) };
            if low_latency {
                // SAFETY: fmt 有效，API 30+ 支持低延迟编码，不支持时由外层尝试回退关闭。
                unsafe { AMediaFormat_setInt32(fmt, c"low-latency".as_ptr(), 1) };
                // SAFETY: fmt 有效，设置实时调度优先级（0 = realtime）。
                unsafe { AMediaFormat_setInt32(fmt, c"priority".as_ptr(), 0) };
                // SAFETY: fmt 有效，提示硬件按目标帧率全速编码，减少首帧与队列排队延时。
                unsafe { AMediaFormat_setInt32(fmt, c"operating-rate".as_ptr(), fps) };
            }
            // SAFETY: codec 与 fmt 有效，flags = ENCODE。
            let cfg_rc = unsafe {
                AMediaCodec_configure(
                    codec,
                    fmt,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    AMEDIACODEC_CONFIGURE_FLAG_ENCODE,
                )
            };
            // SAFETY: configure 已复制参数，释放 fmt。
            unsafe { AMediaFormat_delete(fmt) };
            if cfg_rc != AMEDIA_OK {
                // SAFETY: 配置失败释放 codec。
                unsafe { AMediaCodec_delete(codec) };
                return None;
            }
            // SAFETY: codec 已配置完毕。
            let start_rc = unsafe { AMediaCodec_start(codec) };
            if start_rc != AMEDIA_OK {
                // SAFETY: 启动失败释放 codec。
                unsafe { AMediaCodec_delete(codec) };
                return None;
            }
            Some(codec)
        }

        fn query_input_layout(codec: *mut AMediaCodec, w: usize, h: usize) -> (usize, usize) {
            let Some(get_fmt) = get_input_format_fn() else {
                return (w, h);
            };
            // SAFETY: codec 已启动，get_input_format 返回需要 AMediaFormat_delete 释放的格式对象或 null。
            let fmt = unsafe { get_fmt(codec) };
            if fmt.is_null() {
                return (w, h);
            }
            let mut stride = 0i32;
            let mut slice_h = 0i32;
            // SAFETY: fmt 有效，键名为静态 NUL 结尾 C 字符串。
            let has_stride = unsafe { AMediaFormat_getInt32(fmt, c"stride".as_ptr(), &mut stride) };
            // SAFETY: fmt 有效，键名为静态 NUL 结尾 C 字符串。
            let has_slice =
                unsafe { AMediaFormat_getInt32(fmt, c"slice-height".as_ptr(), &mut slice_h) };
            // SAFETY: 释放由 AMediaCodec_getInputFormat 创建的格式对象。
            unsafe { AMediaFormat_delete(fmt) };
            let out_stride = if has_stride && stride >= w as i32 {
                stride as usize
            } else {
                w
            };
            let out_slice = if has_slice && slice_h >= h as i32 {
                slice_h as usize
            } else {
                h
            };
            (out_stride, out_slice)
        }

        pub(crate) fn new(
            width: u32,
            height: u32,
            fps: u32,
            bitrate: u32,
        ) -> Result<Self, PlatformError> {
            let w = (width & !1) as usize;
            let h = (height & !1) as usize;
            let long_edge = w.max(h);
            let short_edge = w.min(h);
            if w < 64 || h < 64 || long_edge > 3840 || short_edge > 2160 {
                return Err(PlatformError::Failed(format!(
                    "Android MediaCodec 不支持编码尺寸 {width}x{height}"
                )));
            }
            let fps_clamped = fps.clamp(15, 120);
            let br = bitrate.clamp(500_000, 40_000_000) as i32;
            let attempts: &[(Option<&CStr>, i32, bool)] = &[
                (None, COLOR_FORMAT_YUV420_SEMIPLANAR, true),
                (None, COLOR_FORMAT_YUV420_SEMIPLANAR, false),
                (None, COLOR_FORMAT_YUV420_PLANAR, false),
                (
                    Some(c"c2.android.avc.encoder"),
                    COLOR_FORMAT_YUV420_SEMIPLANAR,
                    false,
                ),
                (
                    Some(c"c2.android.avc.encoder"),
                    COLOR_FORMAT_YUV420_PLANAR,
                    false,
                ),
            ];
            for &(sw, cf, ll) in attempts {
                if let Some(codec) =
                    Self::try_open(sw, cf, w as i32, h as i32, fps_clamped as i32, br, ll)
                {
                    let (in_stride, in_slice_height) = Self::query_input_layout(codec, w, h);
                    return Ok(Self {
                        codec,
                        width: w,
                        height: h,
                        in_stride,
                        in_slice_height,
                        fps: fps_clamped,
                        color_format: cf,
                        pts_us: 0,
                        csd: Vec::new(),
                    });
                }
            }
            Err(PlatformError::Failed(
                "Android MediaCodec 无法启动 video/avc 编码器".to_owned(),
            ))
        }

        fn request_sync_frame(&self) {
            if self.codec.is_null() {
                return;
            }
            // SAFETY: 创建临时 AMediaFormat 携带 request-sync 参数。
            let params = unsafe { AMediaFormat_new() };
            if params.is_null() {
                return;
            }
            // SAFETY: params 有效。
            unsafe { AMediaFormat_setInt32(params, c"request-sync".as_ptr(), 0) };
            // SAFETY: codec 与 params 均有效。
            let _ = unsafe { AMediaCodec_setParameters(self.codec, params) };
            // SAFETY: 释放临时 params。
            unsafe { AMediaFormat_delete(params) };
        }
    }

    impl Drop for MediaCodecEncoder {
        fn drop(&mut self) {
            if !self.codec.is_null() {
                // SAFETY: codec 已启动且尚未释放。
                unsafe { AMediaCodec_stop(self.codec) };
                // SAFETY: stop 后释放同一编码器实例。
                unsafe { AMediaCodec_delete(self.codec) };
                self.codec = std::ptr::null_mut();
            }
        }
    }

    impl VideoEncoder for MediaCodecEncoder {
        fn encode(
            &mut self,
            frame: &ScreenFrame,
            force_keyframe: bool,
        ) -> Result<Option<EncodedVideo>, PlatformError> {
            if force_keyframe {
                self.request_sync_frame();
            }

            // SAFETY: codec 已启动，等待最多 10ms 取空闲输入缓冲。
            let in_idx = unsafe { AMediaCodec_dequeueInputBuffer(self.codec, 10_000) };
            if in_idx >= 0 {
                let idx = in_idx as usize;
                let mut cap = 0usize;
                // SAFETY: idx 来自刚刚成功的 dequeueInputBuffer。
                let ptr = unsafe { AMediaCodec_getInputBuffer(self.codec, idx, &mut cap) };
                if !ptr.is_null() && cap > 0 {
                    // SAFETY: ptr 来自刚刚成功的 AMediaCodec_getInputBuffer，在 queueInputBuffer 前独占可写 cap 字节。
                    let dst = unsafe { std::slice::from_raw_parts_mut(ptr, cap) };
                    let written = if self.color_format == COLOR_FORMAT_YUV420_PLANAR {
                        bgra_to_i420_into(
                            frame,
                            self.width,
                            self.height,
                            self.in_stride,
                            self.in_slice_height,
                            dst,
                        )
                        .or_else(|| {
                            bgra_to_i420_into(
                                frame,
                                self.width,
                                self.height,
                                self.width,
                                self.height,
                                dst,
                            )
                        })
                    } else {
                        bgra_to_nv12_into(
                            frame,
                            self.width,
                            self.height,
                            self.in_stride,
                            self.in_slice_height,
                            dst,
                        )
                        .or_else(|| {
                            bgra_to_nv12_into(
                                frame,
                                self.width,
                                self.height,
                                self.width,
                                self.height,
                                dst,
                            )
                        })
                    };
                    let Some(written_len) = written else {
                        return Err(PlatformError::Failed(
                            "输入画面尺寸与 MediaCodec 编码器缓冲不匹配".to_owned(),
                        ));
                    };
                    let step_us = (1_000_000u64 / u64::from(self.fps.max(1))).max(8_000);
                    self.pts_us = self.pts_us.saturating_add(step_us);
                    // SAFETY: 提交已直接写入 YUV 数据的输入缓冲。
                    let rc = unsafe {
                        AMediaCodec_queueInputBuffer(
                            self.codec,
                            idx,
                            0,
                            written_len,
                            self.pts_us,
                            0,
                        )
                    };
                    if rc != AMEDIA_OK {
                        return Err(PlatformError::Failed(format!(
                            "MediaCodec 编码提交失败（状态 {rc}）"
                        )));
                    }
                }
            }

            let mut out_data = Vec::new();
            let mut is_key = false;
            for iter in 0..8 {
                let mut info = AMediaCodecBufferInfo::default();
                let wait = if iter == 0 { 4_000 } else { 0 };
                // SAFETY: codec 已启动，取出编码后字节流。
                let out_idx = unsafe { AMediaCodec_dequeueOutputBuffer(self.codec, &mut info, wait) };
                if out_idx == AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED
                    || out_idx == AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED
                {
                    continue;
                }
                if out_idx == AMEDIACODEC_INFO_TRY_AGAIN_LATER || out_idx < 0 {
                    break;
                }
                let idx = out_idx as usize;
                let mut out_cap = 0usize;
                // SAFETY: idx 来自本次成功的 dequeueOutputBuffer。
                let ptr = unsafe { AMediaCodec_getOutputBuffer(self.codec, idx, &mut out_cap) };
                if !ptr.is_null() && info.size > 0 {
                    let start = info.offset.max(0) as usize;
                    let end = start.saturating_add(info.size as usize).min(out_cap);
                    if end > start {
                        // SAFETY: start < end <= out_cap。
                        let data_ptr = unsafe { ptr.add(start) };
                        // SAFETY: 在 releaseOutputBuffer 前切片有效。
                        let slice = unsafe { std::slice::from_raw_parts(data_ptr, end - start) };
                        if info.flags & AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG != 0 {
                            self.csd.clear();
                            self.csd.extend_from_slice(slice);
                        } else {
                            let has_idr = (info.flags & AMEDIACODEC_BUFFER_FLAG_KEY_FRAME != 0)
                                || split_nals(slice).iter().any(|n| (n[0] & 0x1F) == 5);
                            let has_sps = split_nals(slice).iter().any(|n| (n[0] & 0x1F) == 7);
                            if has_idr && !has_sps && !self.csd.is_empty() {
                                out_data.extend_from_slice(&self.csd);
                            }
                            out_data.extend_from_slice(slice);
                            if has_idr {
                                is_key = true;
                            }
                        }
                    }
                }
                // SAFETY: 归还输出缓冲。
                unsafe { AMediaCodec_releaseOutputBuffer(self.codec, idx, false) };
                if !out_data.is_empty() {
                    break;
                }
            }
            if out_data.is_empty() {
                Ok(None)
            } else {
                Ok(Some(EncodedVideo {
                    keyframe: is_key,
                    data: out_data,
                }))
            }
        }

        fn set_bitrate(&mut self, bitrate: u32) {
            if self.codec.is_null() {
                return;
            }
            // SAFETY: 创建临时 AMediaFormat 携带动态码率参数。
            let params = unsafe { AMediaFormat_new() };
            if params.is_null() {
                return;
            }
            let clamped = bitrate.clamp(500_000, 40_000_000) as i32;
            // SAFETY: params 有效。
            unsafe { AMediaFormat_setInt32(params, c"video-bitrate".as_ptr(), clamped) };
            // SAFETY: codec 与 params 均有效。
            let _ = unsafe { AMediaCodec_setParameters(self.codec, params) };
            // SAFETY: 释放临时 params。
            unsafe { AMediaFormat_delete(params) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_annex_b_nals() {
        let stream = [0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0xCE, 0, 0, 0, 1, 0x65, 0x88];
        let nals = split_nals(&stream);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x67, 0x42]);
        assert_eq!(nals[1], &[0x68, 0xCE]);
        assert_eq!(nals[2], &[0x65, 0x88]);
    }

    #[test]
    fn converts_nv12_and_i420_to_bgra() {
        // 2x2 白色像素（BT.601 limited range: Y=235, U=128, V=128 → BGR≈255,255,255,255）
        let nv12 = [235u8, 235, 235, 235, 128, 128];
        let f1 = nv12_to_bgra(&nv12, 2, 2, 2, 2, 0, 0, false).expect("nv12");
        assert_eq!((f1.width, f1.height, f1.stride), (2, 2, 8));
        assert_eq!(&f1.data[0..4], &[255, 255, 255, 255]);

        let i420 = [235u8, 235, 235, 235, 128, 128];
        let f2 = i420_to_bgra(&i420, 2, 2, 2, 2, 0, 0).expect("i420");
        assert_eq!(f2.data, f1.data);
    }

    #[test]
    fn parses_1080p_and_720p_h264_sps_dimensions() {
        // 标准 Baseline 1920x1080 SPS（120x68 宏块 + frame_crop_bottom_offset=4 -> 1088-8=1080）
        let sps_1080p: &[u8] = &[
            0x67, 0x42, 0xC0, 0x28, 0xD9, 0x00, 0x78, 0x02, 0x27, 0xE5, 0xC0, 0x44, 0x00, 0x00,
            0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xF0, 0x3C, 0x60, 0xC6, 0x58,
        ];
        assert_eq!(parse_sps_dimensions(sps_1080p), Some((1920, 1080)));
        // 标准 High 1280x720 SPS（80x45 宏块，无裁剪）
        let sps_720p: &[u8] = &[
            0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x10, 0x00, 0x00,
            0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x83, 0x19, 0x60,
        ];
        assert_eq!(parse_sps_dimensions(sps_720p), Some((1280, 720)));
        assert_eq!(parse_sps_dimensions(&[0x68, 0xCE, 0x38, 0x80]), None);
    }

    #[test]
    fn converts_bgra_to_nv12_and_i420_roundtrip() {
        // 4x4 白色 BGRA 画面转为 NV12 与 I420，再转回 BGRA 应保持亮白。
        let frame = ScreenFrame {
            width: 4,
            height: 4,
            stride: 16,
            data: vec![255u8; 4 * 4 * 4],
        };
        let nv12 = bgra_to_nv12(&frame, 4, 4).expect("nv12");
        assert_eq!(nv12.len(), 24);
        let back1 = nv12_to_bgra(&nv12, 4, 4, 4, 4, 0, 0, false).expect("back1");
        assert!(back1.data[0] >= 250 && back1.data[1] >= 250 && back1.data[2] >= 250);

        let i420 = bgra_to_i420(&frame, 4, 4).expect("i420");
        assert_eq!(i420.len(), 24);
        let back2 = i420_to_bgra(&i420, 4, 4, 4, 4, 0, 0).expect("back2");
        assert_eq!(back2.data, back1.data);

        // 带高通硬件 stride=16 / slice_height=8 对齐的 NV12 与 I420 往返验证。
        let nv12_pad = bgra_to_nv12_strided(&frame, 4, 4, 16, 8).expect("nv12 strided");
        assert_eq!(nv12_pad.len(), 16 * 8 + 16 * 2);
        let back3 = nv12_to_bgra(&nv12_pad, 4, 4, 16, 8, 0, 0, false).expect("back3");
        assert_eq!(back3.data, back1.data);

        let i420_pad = bgra_to_i420_strided(&frame, 4, 4, 16, 8).expect("i420 strided");
        assert_eq!(i420_pad.len(), 16 * 8 + 8 * 4 * 2);
        let back4 = i420_to_bgra(&i420_pad, 4, 4, 16, 8, 0, 0).expect("back4");
        assert_eq!(back4.data, back1.data);

        // 零分配直写缓冲验证与容量不足拒绝验证。
        let mut small = [0u8; 8];
        assert_eq!(bgra_to_nv12_into(&frame, 4, 4, 4, 4, &mut small), None);
        assert_eq!(bgra_to_i420_into(&frame, 4, 4, 4, 4, &mut small), None);
        let mut direct_nv12 = vec![0u8; nv12_pad.len() + 16];
        assert_eq!(
            bgra_to_nv12_into(&frame, 4, 4, 16, 8, &mut direct_nv12),
            Some(nv12_pad.len())
        );
        assert_eq!(&direct_nv12[..nv12_pad.len()], nv12_pad.as_slice());
        let mut direct_i420 = vec![0u8; i420_pad.len() + 16];
        assert_eq!(
            bgra_to_i420_into(&frame, 4, 4, 16, 8, &mut direct_i420),
            Some(i420_pad.len())
        );
        assert_eq!(&direct_i420[..i420_pad.len()], i420_pad.as_slice());
    }
}
