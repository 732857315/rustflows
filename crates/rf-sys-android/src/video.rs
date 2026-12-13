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

#[cfg(target_os = "android")]
pub(crate) use native::MediaCodecDecoder;

#[cfg(target_os = "android")]
mod native {
    use std::ffi::{CStr, c_char, c_void};

    use rf_platform_api::{PlatformError, ScreenFrame, VideoDecoder};

    use super::{i420_to_bgra, nv12_to_bgra, split_nals};

    type AMediaCodec = c_void;
    type AMediaFormat = c_void;
    type MediaStatus = i32;

    const AMEDIA_OK: MediaStatus = 0;
    const AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG: u32 = 2;
    const AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED: isize = -3;
    const AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED: isize = -2;
    const AMEDIACODEC_INFO_TRY_AGAIN_LATER: isize = -1;

    const COLOR_FORMAT_YUV420_PLANAR: i32 = 19; // I420
    const COLOR_FORMAT_YUV420_SEMIPLANAR: i32 = 21; // NV12
    const COLOR_FORMAT_QCOM_YUV420_SEMIPLANAR: i32 = 0x7FA3_0C00;
    const COLOR_FORMAT_YUV420_FLEXIBLE: i32 = 0x7F42_0888;
    const COLOR_FORMAT_NV21: i32 = 39;

    #[repr(C)]
    #[derive(Default)]
    struct AMediaCodecBufferInfo {
        offset: i32,
        size: i32,
        presentation_time_us: i64,
        flags: u32,
    }

    #[link(name = "mediandk")]
    unsafe extern "C" {
        fn AMediaCodec_createDecoderByType(mime_type: *const c_char) -> *mut AMediaCodec;
        fn AMediaCodec_delete(codec: *mut AMediaCodec) -> MediaStatus;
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

    /// Android / Meta Quest / PICO 硬件 H.264 解码器。
    pub(crate) struct MediaCodecDecoder {
        codec: *mut AMediaCodec,
        sps: Option<Vec<u8>>,
        pps: Option<Vec<u8>>,
        spec: OutputSpec,
        pts_us: u64,
    }

    impl std::fmt::Debug for MediaCodecDecoder {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MediaCodecDecoder")
                .field("configured", &(!self.codec.is_null()))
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
                spec: OutputSpec::default(),
                pts_us: 0,
            }
        }

        fn destroy(&mut self) {
            if !self.codec.is_null() {
                // SAFETY: codec 由 AMediaCodec_createDecoderByType 创建且尚未释放。
                unsafe { AMediaCodec_stop(self.codec) };
                // SAFETY: stop 后释放同一 codec 实例并置空指针。
                unsafe { AMediaCodec_delete(self.codec) };
                self.codec = std::ptr::null_mut();
            }
        }

        fn ensure_started(&mut self) -> Result<bool, PlatformError> {
            if !self.codec.is_null() {
                return Ok(true);
            }
            let (Some(sps), Some(pps)) = (&self.sps, &self.pps) else {
                return Ok(false);
            };
            // SAFETY: 静态 NUL 结尾 MIME 字符串，返回新分配的解码器实例或空指针。
            let codec = unsafe { AMediaCodec_createDecoderByType(c"video/avc".as_ptr()) };
            if codec.is_null() {
                return Err(PlatformError::Failed(
                    "Android MediaCodec 无法创建 video/avc 硬解器".to_owned(),
                ));
            }
            // SAFETY: 创建新的 AMediaFormat，本函数退出前确保 delete。
            let fmt = unsafe { AMediaFormat_new() };
            if fmt.is_null() {
                // SAFETY: codec 有效且尚未启动，直接释放。
                unsafe { AMediaCodec_delete(codec) };
                return Err(PlatformError::Failed("无法创建 AMediaFormat".to_owned()));
            }
            let mut csd0 = Vec::with_capacity(4 + sps.len());
            csd0.extend_from_slice(&[0, 0, 0, 1]);
            csd0.extend_from_slice(sps);
            let mut csd1 = Vec::with_capacity(4 + pps.len());
            csd1.extend_from_slice(&[0, 0, 0, 1]);
            csd1.extend_from_slice(pps);

            // SAFETY: fmt 有效，所有键名和值均为合法静态 NUL 字符串或有效切片。
            unsafe { AMediaFormat_setString(fmt, c"mime".as_ptr(), c"video/avc".as_ptr()) };
            // SAFETY: fmt 有效，提供初始分辨率上限（实际尺寸以输出格式为准）。
            unsafe { AMediaFormat_setInt32(fmt, c"width".as_ptr(), 1920) };
            // SAFETY: 同上。
            unsafe { AMediaFormat_setInt32(fmt, c"height".as_ptr(), 1080) };
            // SAFETY: 请求常见 YUV420 格式，便于直接读取输出像素缓冲。
            unsafe {
                AMediaFormat_setInt32(
                    fmt,
                    c"color-format".as_ptr(),
                    COLOR_FORMAT_YUV420_FLEXIBLE,
                );
            }
            // SAFETY: 请求低延迟解码（API 30+ 生效，旧版本安全忽略）。
            unsafe { AMediaFormat_setInt32(fmt, c"low-latency".as_ptr(), 1) };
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
                return Err(PlatformError::Failed(format!(
                    "MediaCodec 配置失败（状态 {cfg_rc}）"
                )));
            }
            // SAFETY: codec 已成功配置。
            let start_rc = unsafe { AMediaCodec_start(codec) };
            if start_rc != AMEDIA_OK {
                // SAFETY: 启动失败时释放 codec。
                unsafe { AMediaCodec_delete(codec) };
                return Err(PlatformError::Failed(format!(
                    "MediaCodec 启动失败（状态 {start_rc}）"
                )));
            }
            self.codec = codec;
            let _ = self.queue_bytes(&csd0, AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG);
            let _ = self.queue_bytes(&csd1, AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG);
            Ok(true)
        }

        fn queue_bytes(&mut self, bytes: &[u8], flags: u32) -> Result<(), PlatformError> {
            // SAFETY: codec 已启动；等待最多 10ms 取空闲输入缓冲。
            let idx = unsafe { AMediaCodec_dequeueInputBuffer(self.codec, 10_000) };
            if idx < 0 {
                return Ok(());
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
            let crop_left = get_i32(c"crop-left").unwrap_or(0).max(0) as usize;
            let crop_top = get_i32(c"crop-top").unwrap_or(0).max(0) as usize;
            let crop_right = get_i32(c"crop-right")
                .filter(|&r| r >= crop_left as i32)
                .map(|r| (r - crop_left as i32 + 1) as usize)
                .unwrap_or(w);
            let crop_bottom = get_i32(c"crop-bottom")
                .filter(|&b| b >= crop_top as i32)
                .map(|b| (b - crop_top as i32 + 1) as usize)
                .unwrap_or(h);
            // SAFETY: 释放上方 AMediaCodec_getOutputFormat 返回的对象。
            unsafe { AMediaFormat_delete(fmt) };
            self.spec = OutputSpec {
                width: crop_right.min(w),
                height: crop_bottom.min(h),
                stride,
                slice_height: slice_h,
                crop_x: crop_left,
                crop_y: crop_top,
                color_format: color,
            };
        }

        fn drain_output(&mut self) -> Option<ScreenFrame> {
            let mut latest = None;
            for _ in 0..8 {
                let mut info = AMediaCodecBufferInfo::default();
                // SAFETY: codec 已启动，轮询已解码完成帧（首次最多等 4ms，后续非阻塞）。
                let wait = if latest.is_none() { 4_000 } else { 0 };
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
                        // SAFETY: 输出缓冲在 releaseOutputBuffer 前有效且长度至少为 end。
                        let slice = unsafe { std::slice::from_raw_parts(ptr.add(start), end - start) };
                        let s = self.spec;
                        let frame = match s.color_format {
                            COLOR_FORMAT_YUV420_PLANAR => i420_to_bgra(
                                slice,
                                s.width,
                                s.height,
                                s.stride,
                                s.slice_height,
                                s.crop_x,
                                s.crop_y,
                            ),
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
                            COLOR_FORMAT_YUV420_SEMIPLANAR
                            | COLOR_FORMAT_QCOM_YUV420_SEMIPLANAR
                            | COLOR_FORMAT_YUV420_FLEXIBLE
                            | _ => nv12_to_bgra(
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
                            latest = frame;
                        }
                    }
                }
                // SAFETY: 归还本次取出的输出缓冲（render=false，无 Surface）。
                unsafe { AMediaCodec_releaseOutputBuffer(self.codec, idx, false) };
            }
            latest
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
            Ok(self.drain_output())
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
}
