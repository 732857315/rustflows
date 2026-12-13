//! iOS H.264 硬件解码（VideoToolbox），供 iPhone / iPad 高帧率观看远端桌面。

/// 拆分 Annex B 字节流中的 NAL 单元（支持 3 字节与 4 字节起始码）。
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (idx, &(_, payload_start)) in starts.iter().enumerate() {
        let end = starts
            .get(idx + 1)
            .map_or(data.len(), |&(next_start, _)| next_start);
        if payload_start < end {
            nals.push(&data[payload_start..end]);
        }
    }
    nals
}

#[cfg(target_os = "ios")]
pub(crate) use native::VtDecoder;

#[cfg(target_os = "ios")]
mod native {
    use std::ffi::{c_int, c_void};
    use std::sync::{Mutex, PoisonError};

    use rf_platform_api::{PlatformError, ScreenFrame, VideoDecoder};

    use super::split_annex_b;

    type CFTypeRef = *const c_void;

    const PIXEL_BGRA: u32 = 0x4247_5241; // 'BGRA'
    const NUMBER_SINT32: c_int = 3;
    const LOCK_READ_ONLY: u64 = 1;
    const BLOCK_ASSURE_MEMORY_NOW: u32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CMTime {
        value: i64,
        timescale: i32,
        flags: u32,
        epoch: i64,
    }

    type DecompressionCallback =
        unsafe extern "C" fn(*mut c_void, *mut c_void, i32, u32, *mut c_void, CMTime, CMTime);

    #[repr(C)]
    struct DecompressionCallbackRecord {
        callback: DecompressionCallback,
        refcon: *mut c_void,
    }

    #[link(name = "VideoToolbox", kind = "framework")]
    unsafe extern "C" {
        fn VTDecompressionSessionCreate(
            allocator: CFTypeRef,
            format: *mut c_void,
            decoder_spec: CFTypeRef,
            dest_attrs: CFTypeRef,
            callback: *const DecompressionCallbackRecord,
            out: *mut *mut c_void,
        ) -> i32;
        fn VTDecompressionSessionDecodeFrame(
            session: *mut c_void,
            sample: *mut c_void,
            flags: u32,
            source_refcon: *mut c_void,
            info: *mut u32,
        ) -> i32;
        fn VTDecompressionSessionWaitForAsynchronousFrames(session: *mut c_void) -> i32;
        fn VTDecompressionSessionInvalidate(session: *mut c_void);
    }

    #[link(name = "CoreMedia", kind = "framework")]
    unsafe extern "C" {
        fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
            allocator: CFTypeRef,
            count: usize,
            ptrs: *const *const u8,
            sizes: *const usize,
            nal_header_len: c_int,
            out: *mut *mut c_void,
        ) -> i32;
        fn CMBlockBufferCreateWithMemoryBlock(
            allocator: CFTypeRef,
            memory: *mut c_void,
            len: usize,
            block_allocator: CFTypeRef,
            custom_source: *const c_void,
            offset: usize,
            data_len: usize,
            flags: u32,
            out: *mut *mut c_void,
        ) -> i32;
        fn CMBlockBufferReplaceDataBytes(
            source: *const u8,
            dest: *mut c_void,
            offset: usize,
            len: usize,
        ) -> i32;
        fn CMSampleBufferCreateReady(
            allocator: CFTypeRef,
            data_buffer: *mut c_void,
            format: *mut c_void,
            num_samples: isize,
            num_timing: isize,
            timing: *const c_void,
            num_sizes: isize,
            sizes: *const usize,
            out: *mut *mut c_void,
        ) -> i32;
    }

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVPixelBufferLockBaseAddress(buf: *mut c_void, flags: u64) -> i32;
        fn CVPixelBufferUnlockBaseAddress(buf: *mut c_void, flags: u64) -> i32;
        fn CVPixelBufferGetBaseAddress(buf: *mut c_void) -> *const u8;
        fn CVPixelBufferGetBytesPerRow(buf: *mut c_void) -> usize;
        fn CVPixelBufferGetWidth(buf: *mut c_void) -> usize;
        fn CVPixelBufferGetHeight(buf: *mut c_void) -> usize;
        static kCVPixelBufferPixelFormatTypeKey: CFTypeRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFNumberCreate(allocator: CFTypeRef, kind: c_int, value: *const c_void) -> *mut c_void;
        fn CFDictionaryCreate(
            allocator: CFTypeRef,
            keys: *const CFTypeRef,
            values: *const CFTypeRef,
            count: isize,
            key_cb: *const c_void,
            val_cb: *const c_void,
        ) -> *mut c_void;
        fn CFRelease(cf: CFTypeRef);
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
    }

    fn release(cf: *mut c_void) {
        if !cf.is_null() {
            // SAFETY: cf 由调用方持有所有权。
            unsafe { CFRelease(cf.cast_const()) };
        }
    }

    fn failed(msg: &str, status: i32) -> PlatformError {
        PlatformError::Failed(format!("{msg}（OSStatus {status}）"))
    }

    unsafe extern "C" fn on_decoded(
        refcon: *mut c_void,
        _source: *mut c_void,
        status: i32,
        _flags: u32,
        image: *mut c_void,
        _pts: CMTime,
        _duration: CMTime,
    ) {
        if status != 0 || image.is_null() {
            return;
        }
        // SAFETY: refcon 指向 VtDecoder 拥有的输出槽，解码调用期间有效。
        let out = unsafe { &*refcon.cast::<Mutex<Option<ScreenFrame>>>() };
        // SAFETY: image 在回调期间有效，只读锁定。
        if unsafe { CVPixelBufferLockBaseAddress(image, LOCK_READ_ONLY) } != 0 {
            return;
        }
        // SAFETY: 像素缓冲区已锁定。
        let base = unsafe { CVPixelBufferGetBaseAddress(image) };
        // SAFETY: 像素缓冲区已锁定。
        let stride = unsafe { CVPixelBufferGetBytesPerRow(image) };
        // SAFETY: 像素缓冲区已锁定。
        let w = unsafe { CVPixelBufferGetWidth(image) };
        // SAFETY: 像素缓冲区已锁定。
        let h = unsafe { CVPixelBufferGetHeight(image) };
        if !base.is_null() && w > 0 && h > 0 && stride >= w * 4 {
            // SAFETY: 锁定期间 base 指向 stride × h 字节。
            let src = unsafe { std::slice::from_raw_parts(base, stride * h) };
            let mut data = Vec::with_capacity(w * h * 4);
            for r in 0..h {
                data.extend_from_slice(&src[r * stride..r * stride + w * 4]);
            }
            *out.lock().unwrap_or_else(PoisonError::into_inner) = Some(ScreenFrame {
                width: w as u32,
                height: h as u32,
                stride: w * 4,
                data,
            });
        }
        // SAFETY: 与上方锁定配对。
        unsafe { CVPixelBufferUnlockBaseAddress(image, LOCK_READ_ONLY) };
    }

    /// iOS VideoToolbox H.264 硬件解码器。
    pub(crate) struct VtDecoder {
        session: *mut c_void,
        format: *mut c_void,
        sps: Vec<u8>,
        pps: Vec<u8>,
        out: Box<Mutex<Option<ScreenFrame>>>,
        record: Box<DecompressionCallbackRecord>,
    }

    impl std::fmt::Debug for VtDecoder {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("VtDecoder").finish_non_exhaustive()
        }
    }

    // SAFETY: 会话只在拥有它的线程同步使用；输出槽受互斥锁保护。
    unsafe impl Send for VtDecoder {}

    impl VtDecoder {
        pub(crate) fn new() -> Self {
            let out: Box<Mutex<Option<ScreenFrame>>> = Box::default();
            let refcon = (&raw const *out).cast_mut().cast::<c_void>();
            Self {
                session: std::ptr::null_mut(),
                format: std::ptr::null_mut(),
                sps: Vec::new(),
                pps: Vec::new(),
                out,
                record: Box::new(DecompressionCallbackRecord {
                    callback: on_decoded,
                    refcon,
                }),
            }
        }

        fn reset_session(&mut self) {
            if !self.session.is_null() {
                // SAFETY: 会话有效，失效后不再触发回调。
                unsafe { VTDecompressionSessionInvalidate(self.session) };
                release(self.session);
                self.session = std::ptr::null_mut();
            }
            release(self.format);
            self.format = std::ptr::null_mut();
        }

        fn open(&mut self) -> Result<(), PlatformError> {
            self.reset_session();
            let ptrs = [self.sps.as_ptr(), self.pps.as_ptr()];
            let sizes = [self.sps.len(), self.pps.len()];
            // SAFETY: 参数集指针与长度有效。
            let st = unsafe {
                CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    std::ptr::null(),
                    2,
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    &raw mut self.format,
                )
            };
            if st != 0 || self.format.is_null() {
                return Err(failed("SPS/PPS 无效", st));
            }
            let bgra = PIXEL_BGRA as i32;
            // SAFETY: 传入有效 i32 指针创建 CFNumber。
            let fmt_num = unsafe { CFNumberCreate(std::ptr::null(), NUMBER_SINT32, (&raw const bgra).cast()) };
            // SAFETY: 读取 CoreVideo 导出的静态常量。
            let key = unsafe { kCVPixelBufferPixelFormatTypeKey };
            let keys = [key];
            let vals = [fmt_num.cast_const()];
            // SAFETY: 键与值数组长度为 1，使用标准 CFType 回调表。
            let attrs = unsafe {
                CFDictionaryCreate(
                    std::ptr::null(),
                    keys.as_ptr(),
                    vals.as_ptr(),
                    1,
                    &raw const kCFTypeDictionaryKeyCallBacks,
                    &raw const kCFTypeDictionaryValueCallBacks,
                )
            };
            release(fmt_num);
            // SAFETY: 回调记录与输出槽随本对象存活至会话失效之后。
            let st = unsafe {
                VTDecompressionSessionCreate(
                    std::ptr::null(),
                    self.format,
                    std::ptr::null(),
                    attrs.cast_const(),
                    &raw const *self.record,
                    &raw mut self.session,
                )
            };
            release(attrs);
            if st != 0 || self.session.is_null() {
                self.session = std::ptr::null_mut();
                return Err(failed("无法创建 iOS H.264 解码器", st));
            }
            Ok(())
        }
    }

    impl VideoDecoder for VtDecoder {
        fn decode(&mut self, annex_b: &[u8]) -> Result<Option<ScreenFrame>, PlatformError> {
            let mut avcc = Vec::with_capacity(annex_b.len() + 16);
            let (mut sps, mut pps) = (None, None);
            for nal in split_annex_b(annex_b) {
                match nal[0] & 0x1F {
                    7 => sps = Some(nal),
                    8 => pps = Some(nal),
                    _ => {
                        avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                        avcc.extend_from_slice(nal);
                    }
                }
            }
            if let (Some(s), Some(p)) = (sps, pps)
                && (s != self.sps.as_slice() || p != self.pps.as_slice() || self.session.is_null())
            {
                self.sps = s.to_vec();
                self.pps = p.to_vec();
                self.open()?;
            }
            if self.session.is_null() || avcc.is_empty() {
                return Ok(None);
            }
            let mut block = std::ptr::null_mut();
            // SAFETY: 由 CoreMedia 分配 avcc.len() 字节缓冲区。
            let st = unsafe {
                CMBlockBufferCreateWithMemoryBlock(
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    avcc.len(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    avcc.len(),
                    BLOCK_ASSURE_MEMORY_NOW,
                    &raw mut block,
                )
            };
            if st != 0 || block.is_null() {
                return Err(failed("无法分配解码缓冲区", st));
            }
            // SAFETY: block 拥有 avcc.len() 字节可写空间。
            unsafe { CMBlockBufferReplaceDataBytes(avcc.as_ptr(), block, 0, avcc.len()) };
            let size = avcc.len();
            let mut sample = std::ptr::null_mut();
            // SAFETY: block 与 format 有效，样本数为 1。
            let st = unsafe {
                CMSampleBufferCreateReady(
                    std::ptr::null(),
                    block,
                    self.format,
                    1,
                    0,
                    std::ptr::null(),
                    1,
                    &raw const size,
                    &raw mut sample,
                )
            };
            release(block);
            if st != 0 || sample.is_null() {
                return Err(failed("无法建立解码样本", st));
            }
            // SAFETY: session 与 sample 有效。
            let st = unsafe {
                VTDecompressionSessionDecodeFrame(
                    self.session,
                    sample,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            // SAFETY: 等待回调完成后再读取输出槽。
            unsafe { VTDecompressionSessionWaitForAsynchronousFrames(self.session) };
            release(sample);
            if st != 0 {
                return Err(failed("解码失败", st));
            }
            Ok(self
                .out
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take())
        }
    }

    impl Drop for VtDecoder {
        fn drop(&mut self) {
            self.reset_session();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let data = [0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0xCE, 0, 0, 0, 1, 0x65, 0x88];
        let nals = split_annex_b(&data);
        assert_eq!(nals, vec![&[0x67, 0x42][..], &[0x68, 0xCE][..], &[0x65, 0x88][..]]);
        assert!(split_annex_b(&[]).is_empty());
    }
}
