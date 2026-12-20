//! Android / Meta Quest / PICO 低延迟音频播放（NDK `libaaudio.so` `AAudio`，API 26+）。
//!
//! - 纯 C ABI 绑定，无需任何 Java/Kotlin 胶水或额外第三方依赖；
//! - 48 kHz 立体声交错 `i16` PCM，内部使用有界环形缓冲区（约 120ms 上限），队列溢出时丢弃最旧帧以维持低延迟；
//! - 实时音频回调线程仅做 `try_lock`，绝不在音频线程上阻塞或分配内存；
//! - 环形缓冲区在全平台编译，便于在桌面主机运行完整单元测试。

use std::collections::VecDeque;

/// 48 kHz × 2 声道 × 120 ms ≈ 11,520 个 `i16` 样本上限，既吸收网络抖动又防止延迟堆积。
pub const MAX_RING_SAMPLES: usize = 48_000 * 2 * 120 / 1000;

/// 交错 `i16` PCM 有界环形缓冲（用于连接网络解码线程与 AAudio 实时回调线程）。
#[derive(Debug)]
pub struct PcmRingBuffer {
    buf: VecDeque<i16>,
    capacity: usize,
}

impl Default for PcmRingBuffer {
    fn default() -> Self {
        Self::with_capacity(MAX_RING_SAMPLES)
    }
}

impl PcmRingBuffer {
    /// 创建指定样本容量（对齐为偶数以保持立体声帧完整性）的环形缓冲。
    pub fn with_capacity(capacity: usize) -> Self {
        let cap = (capacity.max(2)) & !1;
        Self {
            buf: VecDeque::with_capacity(cap),
            capacity: cap,
        }
    }

    /// 写入交错立体声 `i16` PCM 样本；超出容量时按完整立体声帧丢弃最旧样本，避免延迟累积。
    pub fn push(&mut self, samples: &[i16]) {
        let usable = samples.len() & !1;
        if usable == 0 {
            return;
        }
        let slice = if usable > self.capacity {
            &samples[usable - self.capacity..usable]
        } else {
            &samples[..usable]
        };
        let overflow = self
            .buf
            .len()
            .saturating_add(slice.len())
            .saturating_sub(self.capacity);
        if overflow > 0 {
            let drop_n = ((overflow + 1) & !1).min(self.buf.len());
            self.buf.drain(..drop_n);
        }
        self.buf.extend(slice.iter().copied());
    }

    /// 填充目标输出缓冲区；不足部分补零静音，返回实际读取的样本数。
    pub fn pop_into(&mut self, out: &mut [i16]) -> usize {
        let mut n = 0;
        while n < out.len() {
            let Some(sample) = self.buf.pop_front() else {
                break;
            };
            out[n] = sample;
            n += 1;
        }
        if n < out.len() {
            out[n..].fill(0);
        }
        n
    }

    /// 当前缓冲中的样本数。
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// 缓冲是否为空。
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

#[cfg(target_os = "android")]
pub(crate) use native::{open_capture, open_playback, push_captured_pcm};

#[cfg(target_os = "android")]
mod native {
    use std::ffi::c_void;
    use std::sync::{Arc, Mutex, PoisonError};

    use rf_platform_api::{
        AUDIO_CHANNELS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE, AudioCapture, AudioPlayback,
        PlatformError,
    };

    use super::PcmRingBuffer;

    static CAPTURE_RING: std::sync::OnceLock<Mutex<PcmRingBuffer>> = std::sync::OnceLock::new();

    fn capture_ring() -> &'static Mutex<PcmRingBuffer> {
        CAPTURE_RING.get_or_init(|| Mutex::new(PcmRingBuffer::default()))
    }

    /// 由 `RustFlowsCaptureService` 的 `AudioPlaybackCaptureConfiguration` 采集线程推入 48 kHz 立体声 PCM。
    pub(crate) fn push_captured_pcm(samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        let mut guard = capture_ring().lock().unwrap_or_else(PoisonError::into_inner);
        guard.push(samples);
    }

    #[derive(Debug)]
    struct AndroidAudioCapture {
        chunk: Vec<i16>,
    }

    impl AudioCapture for AndroidAudioCapture {
        fn next_frame(&mut self) -> Option<Vec<i16>> {
            let want = AUDIO_FRAME_SAMPLES * usize::from(AUDIO_CHANNELS);
            let mut guard = capture_ring().lock().unwrap_or_else(PoisonError::into_inner);
            if guard.len() < want {
                return None;
            }
            self.chunk.resize(want, 0);
            let read = guard.pop_into(&mut self.chunk);
            if read == 0 {
                None
            } else {
                Some(self.chunk[..read].to_vec())
            }
        }
    }

    pub(crate) fn open_capture() -> Result<Box<dyn AudioCapture>, PlatformError> {
        if !crate::host::is_audio_capturing() {
            return Err(PlatformError::Failed(
                "尚未开启 Android 屏幕与系统音频共享（需 Android 10+ 且授予麦克风/音频捕获权限）"
                    .to_owned(),
            ));
        }
        Ok(Box::new(AndroidAudioCapture {
            chunk: Vec::with_capacity(AUDIO_FRAME_SAMPLES * usize::from(AUDIO_CHANNELS)),
        }))
    }

    #[repr(C)]
    struct AAudioStreamBuilder {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct AAudioStream {
        _private: [u8; 0],
    }

    type AAudioResult = i32;
    type AAudioCallbackResult = i32;
    type AAudioDataCallback = unsafe extern "C" fn(
        stream: *mut AAudioStream,
        user_data: *mut c_void,
        audio_data: *mut c_void,
        num_frames: i32,
    ) -> AAudioCallbackResult;

    const AAUDIO_OK: AAudioResult = 0;
    const AAUDIO_DIRECTION_OUTPUT: i32 = 0;
    const AAUDIO_FORMAT_PCM_I16: i32 = 1;
    const AAUDIO_SHARING_MODE_SHARED: i32 = 1;
    const AAUDIO_PERFORMANCE_MODE_NONE: i32 = 10;
    const AAUDIO_PERFORMANCE_MODE_LOW_LATENCY: i32 = 12;
    const AAUDIO_CALLBACK_RESULT_CONTINUE: AAudioCallbackResult = 0;

    #[link(name = "aaudio")]
    unsafe extern "C" {
        fn AAudio_createStreamBuilder(builder: *mut *mut AAudioStreamBuilder) -> AAudioResult;
        fn AAudioStreamBuilder_delete(builder: *mut AAudioStreamBuilder) -> AAudioResult;
        fn AAudioStreamBuilder_setDirection(builder: *mut AAudioStreamBuilder, direction: i32);
        fn AAudioStreamBuilder_setSampleRate(builder: *mut AAudioStreamBuilder, sample_rate: i32);
        fn AAudioStreamBuilder_setChannelCount(
            builder: *mut AAudioStreamBuilder,
            channel_count: i32,
        );
        fn AAudioStreamBuilder_setFormat(builder: *mut AAudioStreamBuilder, format: i32);
        fn AAudioStreamBuilder_setSharingMode(builder: *mut AAudioStreamBuilder, mode: i32);
        fn AAudioStreamBuilder_setPerformanceMode(builder: *mut AAudioStreamBuilder, mode: i32);
        fn AAudioStreamBuilder_setDataCallback(
            builder: *mut AAudioStreamBuilder,
            callback: Option<AAudioDataCallback>,
            user_data: *mut c_void,
        );
        fn AAudioStreamBuilder_openStream(
            builder: *mut AAudioStreamBuilder,
            stream: *mut *mut AAudioStream,
        ) -> AAudioResult;
        fn AAudioStream_requestStart(stream: *mut AAudioStream) -> AAudioResult;
        fn AAudioStream_requestStop(stream: *mut AAudioStream) -> AAudioResult;
        fn AAudioStream_close(stream: *mut AAudioStream) -> AAudioResult;
    }

    unsafe extern "C" fn data_callback(
        _stream: *mut AAudioStream,
        user_data: *mut c_void,
        audio_data: *mut c_void,
        num_frames: i32,
    ) -> AAudioCallbackResult {
        if user_data.is_null() || audio_data.is_null() || num_frames <= 0 {
            return AAUDIO_CALLBACK_RESULT_CONTINUE;
        }
        let sample_count = (num_frames as usize).saturating_mul(usize::from(AUDIO_CHANNELS));
        // SAFETY: AAudio 保证 audio_data 指向至少 num_frames * channels 个连续 i16 样本的可写内存。
        let out = unsafe { std::slice::from_raw_parts_mut(audio_data.cast::<i16>(), sample_count) };
        // SAFETY: user_data 是 AAudioPlayback 存活期间有效（Drop 中先 close 流再释放）的 Arc<Mutex<PcmRingBuffer>> 裸指针。
        let ring = unsafe { &*(user_data.cast::<Mutex<PcmRingBuffer>>()) };
        if let Ok(mut guard) = ring.try_lock() {
            let _ = guard.pop_into(out);
        } else {
            out.fill(0);
        }
        AAUDIO_CALLBACK_RESULT_CONTINUE
    }

    struct AAudioPlayback {
        stream: *mut AAudioStream,
        ring: Arc<Mutex<PcmRingBuffer>>,
        callback_user_data: *const Mutex<PcmRingBuffer>,
    }

    impl std::fmt::Debug for AAudioPlayback {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("AAudioPlayback")
                .field("active", &(!self.stream.is_null()))
                .finish_non_exhaustive()
        }
    }

    // SAFETY: stream 句柄仅在 Drop 中停止并关闭，write_pcm 仅访问线程安全的 Arc<Mutex<PcmRingBuffer>>。
    unsafe impl Send for AAudioPlayback {}

    impl AudioPlayback for AAudioPlayback {
        fn write_pcm(&mut self, samples: &[i16]) -> Result<(), PlatformError> {
            let mut guard = self.ring.lock().unwrap_or_else(PoisonError::into_inner);
            guard.push(samples);
            Ok(())
        }
    }

    impl Drop for AAudioPlayback {
        fn drop(&mut self) {
            if !self.stream.is_null() {
                // SAFETY: stream 为当前活跃的 AAudioStream 句柄。
                unsafe { AAudioStream_requestStop(self.stream) };
                // SAFETY: 关闭 AAudioStream 后内核保证不再调用 data_callback。
                unsafe { AAudioStream_close(self.stream) };
                self.stream = std::ptr::null_mut();
            }
            if !self.callback_user_data.is_null() {
                // SAFETY: 与 open_with_mode 中的 Arc::into_raw 配对，且此时 AAudioStream 已关闭不再访问该指针。
                let _ = unsafe { Arc::from_raw(self.callback_user_data) };
                self.callback_user_data = std::ptr::null();
            }
        }
    }

    fn open_with_mode(perf_mode: i32) -> Result<AAudioPlayback, AAudioResult> {
        let mut builder: *mut AAudioStreamBuilder = std::ptr::null_mut();
        // SAFETY: 传入有效的 builder 指针输出地址。
        let rc = unsafe { AAudio_createStreamBuilder(&mut builder) };
        if rc != AAUDIO_OK || builder.is_null() {
            return Err(rc);
        }
        let ring = Arc::new(Mutex::new(PcmRingBuffer::default()));
        let raw_ring = Arc::into_raw(Arc::clone(&ring));

        // SAFETY: builder 刚刚创建成功且尚未释放。
        unsafe { AAudioStreamBuilder_setDirection(builder, AAUDIO_DIRECTION_OUTPUT) };
        // SAFETY: 同上。
        unsafe { AAudioStreamBuilder_setSampleRate(builder, AUDIO_SAMPLE_RATE as i32) };
        // SAFETY: 同上。
        unsafe { AAudioStreamBuilder_setChannelCount(builder, i32::from(AUDIO_CHANNELS)) };
        // SAFETY: 同上。
        unsafe { AAudioStreamBuilder_setFormat(builder, AAUDIO_FORMAT_PCM_I16) };
        // SAFETY: 同上。
        unsafe { AAudioStreamBuilder_setSharingMode(builder, AAUDIO_SHARING_MODE_SHARED) };
        // SAFETY: 同上。
        unsafe { AAudioStreamBuilder_setPerformanceMode(builder, perf_mode) };
        // SAFETY: raw_ring 引用计数已通过 Arc::into_raw 保活，直到流关闭后才在 Drop/错误路径收回。
        unsafe {
            AAudioStreamBuilder_setDataCallback(
                builder,
                Some(data_callback),
                raw_ring.cast_mut().cast::<c_void>(),
            )
        };

        let mut stream: *mut AAudioStream = std::ptr::null_mut();
        // SAFETY: builder 已配置完毕，stream 为有效输出地址。
        let open_rc = unsafe { AAudioStreamBuilder_openStream(builder, &mut stream) };
        // SAFETY: 无论 openStream 是否成功都必须释放 builder。
        unsafe { AAudioStreamBuilder_delete(builder) };
        if open_rc != AAUDIO_OK || stream.is_null() {
            // SAFETY: openStream 失败，流未创建，立即收回 raw_ring 引用。
            let _ = unsafe { Arc::from_raw(raw_ring) };
            return Err(open_rc);
        }
        // SAFETY: stream 已成功打开。
        let start_rc = unsafe { AAudioStream_requestStart(stream) };
        if start_rc != AAUDIO_OK {
            // SAFETY: 启动失败，先关闭流再收回 raw_ring。
            unsafe { AAudioStream_close(stream) };
            // SAFETY: 流已关闭，收回 raw_ring 引用。
            let _ = unsafe { Arc::from_raw(raw_ring) };
            return Err(start_rc);
        }
        Ok(AAudioPlayback {
            stream,
            ring,
            callback_user_data: raw_ring,
        })
    }

    pub(crate) fn open_playback() -> Result<Box<dyn AudioPlayback>, PlatformError> {
        match open_with_mode(AAUDIO_PERFORMANCE_MODE_LOW_LATENCY)
            .or_else(|_| open_with_mode(AAUDIO_PERFORMANCE_MODE_NONE))
        {
            Ok(p) => Ok(Box::new(p)),
            Err(code) => Err(PlatformError::Failed(format!(
                "Android AAudio 音频输出启动失败（错误码 {code}）"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_fifo_and_silence_fill() {
        let mut ring = PcmRingBuffer::with_capacity(8);
        ring.push(&[1, 2, 3, 4]);
        assert_eq!(ring.len(), 4);
        let mut out = [99i16; 6];
        let read = ring.pop_into(&mut out);
        assert_eq!(read, 4);
        assert_eq!(out, [1, 2, 3, 4, 0, 0]);
        assert!(ring.is_empty());
    }

    #[test]
    fn ring_buffer_drops_oldest_stereo_frames_on_overflow() {
        let mut ring = PcmRingBuffer::with_capacity(6);
        ring.push(&[10, 11, 20, 21]);
        ring.push(&[30, 31, 40, 41]);
        assert_eq!(ring.len(), 6);
        let mut out = [0i16; 6];
        assert_eq!(ring.pop_into(&mut out), 6);
        assert_eq!(out, [20, 21, 30, 31, 40, 41]);
    }

    #[test]
    fn ring_buffer_oversized_push_keeps_tail_only() {
        let mut ring = PcmRingBuffer::with_capacity(4);
        ring.push(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let mut out = [0i16; 4];
        assert_eq!(ring.pop_into(&mut out), 4);
        assert_eq!(out, [5, 6, 7, 8]);
    }
}
