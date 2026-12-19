//! H.264 硬件编解码（VideoToolbox）。
//!
//! - 编码：实时模式、无 B 帧（不重排）、按平均码率控制，关键帧间隔 10 秒，也可按需强制关键帧；
//!   VideoToolbox 输出 AVCC（4 字节长度前缀），这里转成通用的 Annex B 字节流，关键帧前附 SPS/PPS；
//! - 解码：从 Annex B 中取出 SPS/PPS 建立（或更新）解码会话，其余 NAL 转回 AVCC 解码，输出 BGRA；
//! - 编码与解码都以同步方式使用：每次调用结束前等到回调完成，回调只在调用期间访问输出缓冲区。

use std::ffi::{c_int, c_void};
use std::sync::{Mutex, PoisonError};

use rf_platform_api::{EncodedVideo, PlatformError, ScreenFrame, VideoDecoder, VideoEncoder};

type CFTypeRef = *const c_void;

const CODEC_H264: u32 = 0x6176_6331; // 'avc1'
const PIXEL_BGRA: u32 = 0x4247_5241; // 'BGRA'
const NUMBER_SINT32: c_int = 3;
const NUMBER_SINT64: c_int = 4;
const NUMBER_DOUBLE: c_int = 13;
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

const TIME_INVALID: CMTime = CMTime {
    value: 0,
    timescale: 0,
    flags: 0,
    epoch: 0,
};

type CompressionCallback = unsafe extern "C" fn(*mut c_void, *mut c_void, i32, u32, *mut c_void);
type DecompressionCallback =
    unsafe extern "C" fn(*mut c_void, *mut c_void, i32, u32, *mut c_void, CMTime, CMTime);

#[repr(C)]
struct DecompressionCallbackRecord {
    callback: DecompressionCallback,
    refcon: *mut c_void,
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    fn VTCompressionSessionCreate(
        allocator: CFTypeRef,
        width: i32,
        height: i32,
        codec: u32,
        encoder_spec: CFTypeRef,
        source_attrs: CFTypeRef,
        compressed_allocator: CFTypeRef,
        callback: CompressionCallback,
        refcon: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn VTSessionSetProperty(session: *mut c_void, key: CFTypeRef, value: CFTypeRef) -> i32;
    fn VTCompressionSessionPrepareToEncodeFrames(session: *mut c_void) -> i32;
    fn VTCompressionSessionEncodeFrame(
        session: *mut c_void,
        image: *mut c_void,
        pts: CMTime,
        duration: CMTime,
        frame_props: CFTypeRef,
        source_refcon: *mut c_void,
        info: *mut u32,
    ) -> i32;
    fn VTCompressionSessionCompleteFrames(session: *mut c_void, until: CMTime) -> i32;
    fn VTCompressionSessionInvalidate(session: *mut c_void);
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
    static kVTCompressionPropertyKey_RealTime: CFTypeRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFTypeRef;
    static kVTProfileLevel_H264_Main_AutoLevel: CFTypeRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFTypeRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFTypeRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFTypeRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFTypeRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFTypeRef;
    static kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: CFTypeRef;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMSampleBufferGetDataBuffer(sample: *mut c_void) -> *mut c_void;
    fn CMSampleBufferGetFormatDescription(sample: *mut c_void) -> *mut c_void;
    fn CMSampleBufferGetSampleAttachmentsArray(sample: *mut c_void, create: u8) -> CFTypeRef;
    fn CMBlockBufferGetDataLength(block: *mut c_void) -> usize;
    fn CMBlockBufferCopyDataBytes(
        block: *mut c_void,
        offset: usize,
        len: usize,
        dest: *mut u8,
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
        block: *mut c_void,
        offset: usize,
        len: usize,
    ) -> i32;
    fn CMSampleBufferCreateReady(
        allocator: CFTypeRef,
        data: *mut c_void,
        format: *mut c_void,
        samples: isize,
        timing_count: isize,
        timing: *const c_void,
        size_count: isize,
        sizes: *const usize,
        out: *mut *mut c_void,
    ) -> i32;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        format: *mut c_void,
        index: usize,
        ptr: *mut *const u8,
        size: *mut usize,
        count: *mut usize,
        nal_header_len: *mut c_int,
    ) -> i32;
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFTypeRef,
        count: usize,
        pointers: *const *const u8,
        sizes: *const usize,
        nal_header_len: c_int,
        out: *mut *mut c_void,
    ) -> i32;
    static kCMSampleAttachmentKey_NotSync: CFTypeRef;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferCreateWithBytes(
        allocator: CFTypeRef,
        width: usize,
        height: usize,
        format: u32,
        base: *mut c_void,
        bytes_per_row: usize,
        release: *const c_void,
        release_refcon: *mut c_void,
        attrs: CFTypeRef,
        out: *mut *mut c_void,
    ) -> i32;
    fn CVPixelBufferLockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(buffer: *mut c_void) -> *const u8;
    fn CVPixelBufferGetBytesPerRow(buffer: *mut c_void) -> usize;
    fn CVPixelBufferGetWidth(buffer: *mut c_void) -> usize;
    fn CVPixelBufferGetHeight(buffer: *mut c_void) -> usize;
    static kCVPixelBufferPixelFormatTypeKey: CFTypeRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFNumberCreate(allocator: CFTypeRef, kind: c_int, value: *const c_void) -> CFTypeRef;
    fn CFDictionaryCreate(
        allocator: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFTypeRef;
    fn CFDictionaryGetValue(dict: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn CFArrayGetCount(array: CFTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFTypeRef, index: isize) -> CFTypeRef;
    fn CFBooleanGetValue(boolean: CFTypeRef) -> u8;
    fn CFRelease(cf: CFTypeRef);
    static kCFBooleanTrue: CFTypeRef;
    static kCFBooleanFalse: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
}

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// AVCC（4 字节大端长度前缀）转 Annex B。长度不合法时返回 None。
pub(crate) fn avcc_to_annex_b(avcc: &[u8], out: &mut Vec<u8>) -> Option<()> {
    let mut at = 0;
    while at < avcc.len() {
        let len_bytes: [u8; 4] = avcc.get(at..at + 4)?.try_into().ok()?;
        let len = u32::from_be_bytes(len_bytes) as usize;
        let nal = avcc.get(at + 4..at + 4 + len)?;
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(nal);
        at += 4 + len;
    }
    Some(())
}

/// 按起始码（00 00 01 或 00 00 00 01）切分 Annex B 字节流。
pub(crate) fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map_or(data.len(), |n| n - 3);
        // 4 字节起始码的前导 0 不属于上一个 NAL。
        while end > s && data[end - 1] == 0 && starts.get(k + 1).is_some() {
            end -= 1;
        }
        if end > s {
            nals.push(&data[s..end]);
        }
    }
    nals
}

fn number(kind: c_int, value: *const c_void) -> CFTypeRef {
    // SAFETY: value 指向与 kind 对应类型的数值。
    unsafe { CFNumberCreate(std::ptr::null(), kind, value) }
}

fn dictionary(keys: &[CFTypeRef], values: &[CFTypeRef]) -> CFTypeRef {
    // SAFETY: 键值数组长度相同且都是有效的 CF 对象；回调表为 CoreFoundation 标准表。
    unsafe {
        CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            keys.len() as isize,
            (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
            (&raw const kCFTypeDictionaryValueCallBacks).cast(),
        )
    }
}

fn release(cf: CFTypeRef) {
    if !cf.is_null() {
        // SAFETY: cf 由 Create 系列函数创建，调用方保证只释放一次。
        unsafe { CFRelease(cf) };
    }
}

fn failed(what: &str, status: i32) -> PlatformError {
    PlatformError::Failed(format!("{what}（{status}）"))
}

/// 编码回调：把一个输出样本转成 Annex B 追加到输出列表。
unsafe extern "C" fn on_encoded(
    refcon: *mut c_void,
    _source: *mut c_void,
    status: i32,
    _flags: u32,
    sample: *mut c_void,
) {
    if status != 0 || sample.is_null() {
        return;
    }
    // SAFETY: refcon 指向 VtEncoder 拥有的输出列表，编码调用期间有效。
    let out = unsafe { &*refcon.cast::<Mutex<Vec<EncodedVideo>>>() };
    // SAFETY: sample 在回调期间有效。
    let attachments = unsafe { CMSampleBufferGetSampleAttachmentsArray(sample, 0) };
    let mut keyframe = true;
    // SAFETY: attachments 非空时为 CFArray。
    if !attachments.is_null() && unsafe { CFArrayGetCount(attachments) } > 0 {
        // SAFETY: 下标 0 有效。
        let dict = unsafe { CFArrayGetValueAtIndex(attachments, 0) };
        // SAFETY: 读取 CoreMedia 导出的常量。
        let key = unsafe { kCMSampleAttachmentKey_NotSync };
        // SAFETY: dict 为 CFDictionary。
        let not_sync = unsafe { CFDictionaryGetValue(dict, key) };
        // SAFETY: not_sync 非空时为 CFBoolean。
        if !not_sync.is_null() && unsafe { CFBooleanGetValue(not_sync) } != 0 {
            keyframe = false;
        }
    }
    let mut data = Vec::new();
    if keyframe {
        // SAFETY: sample 有效。
        let format = unsafe { CMSampleBufferGetFormatDescription(sample) };
        let mut count = 0usize;
        // SAFETY: 只取参数集数量；其他输出指针可为空。
        let st = unsafe {
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                format,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut count,
                std::ptr::null_mut(),
            )
        };
        if st == 0 {
            for i in 0..count {
                let (mut ptr, mut size) = (std::ptr::null(), 0usize);
                // SAFETY: i < count；输出的指针指向格式描述内部，格式描述在回调期间有效。
                let st = unsafe {
                    CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        format,
                        i,
                        &raw mut ptr,
                        &raw mut size,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                };
                if st == 0 && !ptr.is_null() {
                    data.extend_from_slice(&START_CODE);
                    // SAFETY: ptr 指向 size 字节的参数集。
                    data.extend_from_slice(unsafe { std::slice::from_raw_parts(ptr, size) });
                }
            }
        }
    }
    // SAFETY: sample 有效。
    let block = unsafe { CMSampleBufferGetDataBuffer(sample) };
    if block.is_null() {
        return;
    }
    // SAFETY: block 有效。
    let len = unsafe { CMBlockBufferGetDataLength(block) };
    let mut avcc = vec![0u8; len];
    // SAFETY: avcc 有 len 字节可写。
    if unsafe { CMBlockBufferCopyDataBytes(block, 0, len, avcc.as_mut_ptr()) } != 0 {
        return;
    }
    if avcc_to_annex_b(&avcc, &mut data).is_some() {
        out.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(EncodedVideo { keyframe, data });
    }
}

/// VideoToolbox H.264 编码器。
pub(crate) struct VtEncoder {
    session: *mut c_void,
    out: Box<Mutex<Vec<EncodedVideo>>>,
    width: u32,
    height: u32,
    fps: i32,
    index: i64,
}

impl std::fmt::Debug for VtEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VtEncoder")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

// SAFETY: 会话只在拥有它的线程上同步使用；输出列表通过互斥锁访问。
unsafe impl Send for VtEncoder {}

impl VtEncoder {
    pub(crate) fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self, PlatformError> {
        if width < 16 || height < 16 || width > 8192 || height > 8192 {
            return Err(PlatformError::Failed(format!(
                "不支持的尺寸 {width}×{height}"
            )));
        }
        let out: Box<Mutex<Vec<EncodedVideo>>> = Box::default();
        // SAFETY: 读取 VideoToolbox 导出的常量。
        let hw_key = unsafe { kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder };
        // SAFETY: 读取 CoreFoundation 导出的常量。
        let yes = unsafe { kCFBooleanTrue };
        let spec = dictionary(&[hw_key], &[yes]);
        let mut session = std::ptr::null_mut();
        let refcon = (&raw const *out).cast_mut().cast::<c_void>();
        // SAFETY: 参数有效；回调与 refcon 在会话失效前一直有效（见 Drop）。
        let st = unsafe {
            VTCompressionSessionCreate(
                std::ptr::null(),
                width as i32,
                height as i32,
                CODEC_H264,
                spec,
                std::ptr::null(),
                std::ptr::null(),
                on_encoded,
                refcon,
                &raw mut session,
            )
        };
        release(spec);
        if st != 0 || session.is_null() {
            return Err(failed("无法创建 H.264 编码器", st));
        }
        let enc = Self {
            session,
            out,
            width,
            height,
            fps: fps.clamp(1, 120) as i32,
            index: 0,
        };
        let fps_f = f64::from(enc.fps);
        let key_interval = enc.fps * 10;
        let rate = i64::from(bitrate.max(100_000));
        // SAFETY: 读取 CoreFoundation 导出的常量。
        let no = unsafe { kCFBooleanFalse };
        let fps_num = number(NUMBER_DOUBLE, (&raw const fps_f).cast());
        let key_num = number(NUMBER_SINT32, (&raw const key_interval).cast());
        let rate_num = number(NUMBER_SINT64, (&raw const rate).cast());
        // SAFETY: 读取 VideoToolbox 导出的常量（下同）。
        let props = unsafe {
            [
                (kVTCompressionPropertyKey_RealTime, yes),
                (
                    kVTCompressionPropertyKey_ProfileLevel,
                    kVTProfileLevel_H264_Main_AutoLevel,
                ),
                (kVTCompressionPropertyKey_AllowFrameReordering, no),
                (kVTCompressionPropertyKey_MaxKeyFrameInterval, key_num),
                (kVTCompressionPropertyKey_AverageBitRate, rate_num),
                (kVTCompressionPropertyKey_ExpectedFrameRate, fps_num),
            ]
        };
        for (k, v) in props {
            // SAFETY: 会话有效；键值为 VideoToolbox 常量与 CF 对象。个别属性不支持时忽略。
            unsafe { VTSessionSetProperty(enc.session, k, v) };
        }
        for n in [fps_num, key_num, rate_num] {
            release(n);
        }
        // SAFETY: 会话有效。
        unsafe { VTCompressionSessionPrepareToEncodeFrames(enc.session) };
        Ok(enc)
    }
}

impl VideoEncoder for VtEncoder {
    fn encode(
        &mut self,
        frame: &ScreenFrame,
        force_keyframe: bool,
    ) -> Result<Option<EncodedVideo>, PlatformError> {
        if (frame.width, frame.height) != (self.width, self.height)
            || frame.stride < frame.width as usize * 4
            || frame.data.len() < frame.stride * frame.height as usize
        {
            return Err(PlatformError::Failed("画面尺寸与编码器不符".to_owned()));
        }
        let mut pixels = std::ptr::null_mut();
        // SAFETY: 包装 frame 的像素而不复制；本函数返回前等待编码完成，期间 frame 不变。
        let st = unsafe {
            CVPixelBufferCreateWithBytes(
                std::ptr::null(),
                frame.width as usize,
                frame.height as usize,
                PIXEL_BGRA,
                frame.data.as_ptr().cast_mut().cast(),
                frame.stride,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                &raw mut pixels,
            )
        };
        if st != 0 || pixels.is_null() {
            return Err(failed("无法包装画面", st));
        }
        let props = if force_keyframe {
            // SAFETY: 读取 VideoToolbox 与 CoreFoundation 导出的常量。
            let (k, v) = unsafe { (kVTEncodeFrameOptionKey_ForceKeyFrame, kCFBooleanTrue) };
            dictionary(&[k], &[v])
        } else {
            std::ptr::null()
        };
        let pts = CMTime {
            value: self.index,
            timescale: self.fps,
            flags: 1,
            epoch: 0,
        };
        self.index += 1;
        // SAFETY: 会话与像素缓冲区有效。
        let st = unsafe {
            VTCompressionSessionEncodeFrame(
                self.session,
                pixels,
                pts,
                TIME_INVALID,
                props,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        // SAFETY: 等待全部帧编码完成，之后不再访问 frame 的像素。
        unsafe { VTCompressionSessionCompleteFrames(self.session, TIME_INVALID) };
        release(props);
        release(pixels);
        if st != 0 {
            return Err(failed("编码失败", st));
        }
        let mut outs =
            std::mem::take(&mut *self.out.lock().unwrap_or_else(PoisonError::into_inner));
        Ok(match outs.len() {
            0 => None,
            1 => outs.pop(),
            _ => Some(EncodedVideo {
                keyframe: outs.iter().any(|e| e.keyframe),
                data: outs.into_iter().flat_map(|e| e.data).collect(),
            }),
        })
    }

    fn set_bitrate(&mut self, bitrate: u32) {
        let rate = i64::from(bitrate.max(100_000));
        let rate_num = number(NUMBER_SINT64, (&raw const rate).cast());
        if rate_num.is_null() {
            return;
        }
        // SAFETY: 读取 VideoToolbox 导出的常量。
        let key = unsafe { kVTCompressionPropertyKey_AverageBitRate };
        // SAFETY: session 在整个 VtEncoder 生命周期内有效，key 为 VideoToolbox 常量，rate_num 为有效 CFNumber。
        unsafe { VTSessionSetProperty(self.session, key, rate_num) };
        release(rate_num);
    }
}

impl Drop for VtEncoder {
    fn drop(&mut self) {
        // SAFETY: 会话有效；失效后不再回调，之后 out 才随本对象释放。
        unsafe { VTCompressionSessionInvalidate(self.session) };
        release(self.session);
    }
}

/// 解码回调：把输出画面复制为紧凑 BGRA。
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
    // SAFETY: image 为回调期间有效的像素缓冲区，只读锁定。
    if unsafe { CVPixelBufferLockBaseAddress(image, LOCK_READ_ONLY) } != 0 {
        return;
    }
    // SAFETY: 已锁定（下同）。
    let base = unsafe { CVPixelBufferGetBaseAddress(image) };
    // SAFETY: 同上。
    let stride = unsafe { CVPixelBufferGetBytesPerRow(image) };
    // SAFETY: 同上。
    let w = unsafe { CVPixelBufferGetWidth(image) };
    // SAFETY: 同上。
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
    // SAFETY: 与上面的锁定配对。
    unsafe { CVPixelBufferUnlockBaseAddress(image, LOCK_READ_ONLY) };
}

/// VideoToolbox H.264 解码器。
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

// SAFETY: 会话只在拥有它的线程上同步使用；输出槽通过互斥锁访问。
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
            // SAFETY: 会话有效；失效后不再回调。
            unsafe { VTDecompressionSessionInvalidate(self.session) };
            release(self.session);
            self.session = std::ptr::null_mut();
        }
        release(self.format);
        self.format = std::ptr::null_mut();
    }

    /// 用当前的 SPS/PPS 建立解码会话。
    fn open(&mut self) -> Result<(), PlatformError> {
        self.reset_session();
        let ptrs = [self.sps.as_ptr(), self.pps.as_ptr()];
        let sizes = [self.sps.len(), self.pps.len()];
        // SAFETY: 两个参数集指针与长度有效。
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
        let fmt_num = number(NUMBER_SINT32, (&raw const bgra).cast());
        // SAFETY: 读取 CoreVideo 导出的常量。
        let key = unsafe { kCVPixelBufferPixelFormatTypeKey };
        let attrs = dictionary(&[key], &[fmt_num]);
        release(fmt_num);
        // SAFETY: 参数有效；回调记录与输出槽在会话失效前一直有效（同属本对象）。
        let st = unsafe {
            VTDecompressionSessionCreate(
                std::ptr::null(),
                self.format,
                std::ptr::null(),
                attrs,
                &raw const *self.record,
                &raw mut self.session,
            )
        };
        release(attrs);
        if st != 0 || self.session.is_null() {
            self.session = std::ptr::null_mut();
            return Err(failed("无法创建 H.264 解码器", st));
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
        // SAFETY: 由 CoreMedia 分配 avcc.len() 字节。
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
        // SAFETY: block 有 avcc.len() 字节。
        unsafe { CMBlockBufferReplaceDataBytes(avcc.as_ptr(), block, 0, avcc.len()) };
        let size = avcc.len();
        let mut sample = std::ptr::null_mut();
        // SAFETY: block 与格式描述有效；一个样本，大小为 size。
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
        // SAFETY: 会话与样本有效。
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_conversion_roundtrip() {
        let avcc = [0, 0, 0, 2, 0x67, 0xAA, 0, 0, 0, 3, 0x65, 0, 0x01];
        let mut annex = Vec::new();
        avcc_to_annex_b(&avcc, &mut annex).unwrap();
        assert_eq!(annex, [0, 0, 0, 1, 0x67, 0xAA, 0, 0, 0, 1, 0x65, 0, 0x01]);
        let nals = split_annex_b(&annex);
        assert_eq!(nals, vec![&[0x67, 0xAA][..], &[0x65, 0, 0x01][..]]);
        // 3 字节起始码
        assert_eq!(
            split_annex_b(&[0, 0, 1, 0x68, 0x11]),
            vec![&[0x68, 0x11][..]]
        );
        // 长度越界
        assert!(avcc_to_annex_b(&[0, 0, 0, 9, 1], &mut Vec::new()).is_none());
    }

    fn picture(w: u32, h: u32, t: u32) -> ScreenFrame {
        let mut data = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                // 平滑的渐变加一个移动的方块，便于检查解码结果。
                let in_box = (x + t * 8) % w < 64 && y > 40 && y < 104;
                let v = if in_box { 250 } else { ((x + y) % 200) as u8 };
                data[i..i + 4].copy_from_slice(&[v, (y % 256) as u8, (x % 256) as u8, 255]);
            }
        }
        ScreenFrame {
            width: w,
            height: h,
            stride: (w * 4) as usize,
            data,
        }
    }

    /// 硬件（或系统软件）H.264 编码后再解码，画面应接近原图。
    #[test]
    fn videotoolbox_encode_decode_roundtrip() {
        let (w, h) = (320, 192);
        let mut enc = VtEncoder::new(w, h, 30, 4_000_000).unwrap();
        let mut dec = VtDecoder::new();
        let mut decoded = 0;
        let mut first_key = None;
        for t in 0..10 {
            let f = picture(w, h, t);
            let Some(e) = enc.encode(&f, t == 0).unwrap() else {
                continue;
            };
            first_key.get_or_insert(e.keyframe);
            if let Some(out) = dec.decode(&e.data).unwrap() {
                assert_eq!((out.width, out.height), (w, h));
                // 平均绝对误差很小（有损编码）。
                let err: u64 = out
                    .data
                    .iter()
                    .zip(&f.data)
                    .step_by(7)
                    .map(|(a, b)| u64::from(a.abs_diff(*b)))
                    .sum();
                let mean = err as f64 / (out.data.len() / 7) as f64;
                assert!(mean < 12.0, "解码误差过大：{mean}");
                decoded += 1;
            }
        }
        assert_eq!(first_key, Some(true), "第一帧应为关键帧");
        assert!(decoded >= 8, "只解码出 {decoded} 帧");
    }
}
