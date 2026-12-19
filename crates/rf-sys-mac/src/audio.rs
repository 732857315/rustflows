//! macOS 低延迟音频播放（AudioToolbox `AudioQueue`）。
//!
//! - 播放：48 kHz 立体声交错 `i16` PCM，4 个 20 ms（3,840 字节）缓冲区循环入队，总队列 80 ms；
//!   共享环形缓冲上限 15,360 样本（约 160 ms），溢出时丢弃最旧样本，欠载时补零静音避免爆音。
//! - 线程与生命周期：向 `AudioQueueNewOutput` 传入 `NULL` RunLoop，由 AudioToolbox 内部线程触发回调；
//!   `user_data` 持有 `Arc<Shared>` 的原始引用计数，仅在 `Drop` 中先置 `stopping = true` 并调用
//!   `AudioQueueDispose(queue, 1)`（同步等待在途回调返回后才返回）后再通过 `Arc::from_raw` 回收。
//! - 采集：不在未经授权时静默打开麦克风；系统输出环回采集需 CoreAudio Process Tap 或
//!   ScreenCaptureKit 音频，本模块暂不提供。

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rf_platform_api::{
    AUDIO_CHANNELS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE, AudioPlayback, PlatformError,
};

/// 单个 20 ms 帧的交错 `i16` 样本总数（960 × 2 = 1,920）。
const FRAME_SAMPLES: usize = AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS as usize;
/// 单个 20 ms 帧的字节数（1,920 × 2 = 3,840）。
const FRAME_BYTES: usize = FRAME_SAMPLES * size_of::<i16>();
const FRAME_BYTES_U32: u32 = FRAME_BYTES as u32;
/// 预分配并循环复用的 AudioQueue 缓冲区数量（4 × 20 ms = 80 ms）。
const BUFFER_COUNT: usize = 4;
/// 内部环形缓冲上限（样本数，约 160 ms @ 48 kHz 立体声）。
const MAX_BUFFERED_SAMPLES: usize = 15_360;

/// `'lpcm'` (`kAudioFormatLinearPCM`).
const K_AUDIO_FORMAT_LINEAR_PCM: u32 = 0x6C70_636D;
/// `kLinearPCMFormatFlagIsSignedInteger` (4) | `kLinearPCMFormatFlagIsPacked` (8).
const K_PCM_FORMAT_FLAGS: u32 = 12;

type AudioQueueRef = *mut c_void;
type AudioQueueOutputCallback = unsafe extern "C" fn(
    in_user_data: *mut c_void,
    in_aq: AudioQueueRef,
    in_buf: *mut AudioQueueBuffer,
);

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
struct AudioStreamBasicDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioQueueBuffer {
    audio_data_bytes_capacity: u32,
    audio_data: *mut c_void,
    audio_data_byte_size: u32,
    _user_data: *mut c_void,
    _packet_description_capacity: u32,
    _packet_descriptions: *mut c_void,
    _packet_description_count: u32,
}

const PCM_FORMAT: AudioStreamBasicDescription = AudioStreamBasicDescription {
    sample_rate: AUDIO_SAMPLE_RATE as f64,
    format_id: K_AUDIO_FORMAT_LINEAR_PCM,
    format_flags: K_PCM_FORMAT_FLAGS,
    bytes_per_packet: 4,
    frames_per_packet: 1,
    bytes_per_frame: 4,
    channels_per_frame: AUDIO_CHANNELS as u32,
    bits_per_channel: 16,
    reserved: 0,
};

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueNewOutput(
        in_format: *const AudioStreamBasicDescription,
        in_callback_proc: AudioQueueOutputCallback,
        in_user_data: *mut c_void,
        in_callback_run_loop: *const c_void,
        in_callback_run_loop_mode: *const c_void,
        in_flags: u32,
        out_aq: *mut AudioQueueRef,
    ) -> i32;
    fn AudioQueueAllocateBuffer(
        in_aq: AudioQueueRef,
        in_buffer_byte_size: u32,
        out_buffer: *mut *mut AudioQueueBuffer,
    ) -> i32;
    fn AudioQueueEnqueueBuffer(
        in_aq: AudioQueueRef,
        in_buffer: *mut AudioQueueBuffer,
        in_num_packet_descs: u32,
        in_packet_descs: *const c_void,
    ) -> i32;
    fn AudioQueueStart(in_aq: AudioQueueRef, in_start_time: *const c_void) -> i32;
    fn AudioQueueDispose(in_aq: AudioQueueRef, in_immediate: u8) -> i32;
}

struct Shared {
    ring: Mutex<VecDeque<i16>>,
    stopping: AtomicBool,
}

fn push_bounded(ring: &mut VecDeque<i16>, samples: &[i16], cap: usize) {
    if samples.len() >= cap {
        ring.clear();
        ring.extend(&samples[samples.len() - cap..]);
        return;
    }
    let overflow = ring.len().saturating_add(samples.len()).saturating_sub(cap);
    if overflow > 0 {
        ring.drain(..overflow);
    }
    ring.extend(samples);
}

fn pop_frame(ring: &mut VecDeque<i16>, out: &mut [i16; FRAME_SAMPLES]) {
    out.fill(0);
    let count = ring.len().min(out.len());
    for slot in &mut out[..count] {
        if let Some(sample) = ring.pop_front() {
            *slot = sample;
        }
    }
}

/// AudioQueue 输出回调：从共享环形缓冲取出最多一帧 PCM，欠载补零后重新入队。
unsafe extern "C" fn on_output_buffer(
    in_user_data: *mut c_void,
    in_aq: AudioQueueRef,
    in_buf: *mut AudioQueueBuffer,
) {
    if in_user_data.is_null() || in_aq.is_null() || in_buf.is_null() {
        return;
    }
    // SAFETY: in_user_data 由 Arc::into_raw 创建；Drop 先调用 AudioQueueDispose(..., 1)
    // 同步等待所有在途回调退出后才回收该引用计数，因此在回调期间始终有效。
    let shared = unsafe { &*in_user_data.cast::<Shared>() };
    if shared.stopping.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: in_buf 已判空，回调期间由 AudioToolbox 独占交由本函数访问。
    let data = unsafe { (*in_buf).audio_data };
    // SAFETY: in_buf 已判空且在回调期间有效。
    let capacity = unsafe { (*in_buf).audio_data_bytes_capacity };
    if data.is_null() || (capacity as usize) < FRAME_BYTES {
        return;
    }
    let mut pcm = [0i16; FRAME_SAMPLES];
    {
        let mut ring = shared.ring.lock().unwrap_or_else(PoisonError::into_inner);
        pop_frame(&mut ring, &mut pcm);
    }
    // SAFETY: pcm 与 data 指向互不重叠的有效内存，长度均至少为 FRAME_BYTES 字节；
    // 按字节复制避免对底层缓冲区施加额外对齐要求。
    unsafe {
        ptr::copy_nonoverlapping(pcm.as_ptr().cast::<u8>(), data.cast::<u8>(), FRAME_BYTES);
    }
    // SAFETY: in_buf 已判空且尚未重新入队，由本回调独占写入。
    unsafe {
        (*in_buf).audio_data_byte_size = FRAME_BYTES_U32;
    }
    if shared.stopping.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: in_aq 与 in_buf 均有效，且已写入 FRAME_BYTES_U32 字节 PCM 数据。
    unsafe {
        AudioQueueEnqueueBuffer(in_aq, in_buf, 0, ptr::null());
    }
}

fn failed(what: &str, status: i32) -> PlatformError {
    PlatformError::Failed(format!("{what}（OSStatus {status}）"))
}

/// 基于 macOS AudioToolbox `AudioQueue` 的实时立体声 PCM 播放器。
pub(crate) struct MacAudioPlayback {
    queue: AudioQueueRef,
    shared: Arc<Shared>,
    user_data: *const Shared,
}

impl std::fmt::Debug for MacAudioPlayback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacAudioPlayback").finish_non_exhaustive()
    }
}

// SAFETY: AudioQueueRef 由 AudioToolbox 内部同步，允许跨线程移动；
// 共享状态通过 Arc<Mutex<_>> 与 AtomicBool 同步，user_data 仅在 Drop 中回收。
unsafe impl Send for MacAudioPlayback {}

impl MacAudioPlayback {
    /// 打开默认输出设备的 48 kHz 立体声 `i16` PCM 播放队列。
    pub(crate) fn new() -> Result<Self, PlatformError> {
        let shared = Arc::new(Shared {
            ring: Mutex::new(VecDeque::with_capacity(MAX_BUFFERED_SAMPLES)),
            stopping: AtomicBool::new(false),
        });
        let user_data = Arc::into_raw(Arc::clone(&shared));
        let format = PCM_FORMAT;
        let mut queue: AudioQueueRef = ptr::null_mut();
        // SAFETY: format 为有效本地变量，in_callback_run_loop 为空表示使用 AudioToolbox 内部线程，
        // user_data 的强引用计数在 AudioQueueDispose 返回前不会释放（失败分支见下方，成功见 Drop）。
        let st = unsafe {
            AudioQueueNewOutput(
                &raw const format,
                on_output_buffer,
                user_data.cast_mut().cast::<c_void>(),
                ptr::null(),
                ptr::null(),
                0,
                &raw mut queue,
            )
        };
        if st != 0 || queue.is_null() {
            // SAFETY: AudioQueueNewOutput 未创建队列，回调不会被调用，此处归还刚转出的引用计数。
            let _ = unsafe { Arc::from_raw(user_data) };
            return Err(failed("无法创建 macOS 音频输出队列", st));
        }

        // 先构造 Self，确保后续任一步失败时都由 Drop 统一释放队列、已分配缓冲区与 user_data。
        let playback = Self {
            queue,
            shared,
            user_data,
        };

        for _ in 0..BUFFER_COUNT {
            let mut buf: *mut AudioQueueBuffer = ptr::null_mut();
            // SAFETY: playback.queue 为有效的 AudioQueue 句柄。
            let st =
                unsafe { AudioQueueAllocateBuffer(playback.queue, FRAME_BYTES_U32, &raw mut buf) };
            if st != 0 || buf.is_null() {
                return Err(failed("无法分配 macOS 音频缓冲区", st));
            }
            // SAFETY: buf 已成功分配且尚未入队。
            let data = unsafe { (*buf).audio_data };
            if data.is_null() {
                return Err(PlatformError::Failed(
                    "macOS 音频缓冲区数据指针为空".to_owned(),
                ));
            }
            // SAFETY: data 指向刚分配的 FRAME_BYTES 字节可写内存，预填静音。
            unsafe {
                ptr::write_bytes(data.cast::<u8>(), 0, FRAME_BYTES);
            }
            // SAFETY: buf 尚未入队，由当前线程独占写入。
            unsafe {
                (*buf).audio_data_byte_size = FRAME_BYTES_U32;
            }
            // SAFETY: playback.queue 与 buf 均有效，已填入静音帧。
            let st = unsafe { AudioQueueEnqueueBuffer(playback.queue, buf, 0, ptr::null()) };
            if st != 0 {
                return Err(failed("无法预填充 macOS 音频缓冲区", st));
            }
        }

        // SAFETY: playback.queue 有效且已预填充缓冲区，NULL 表示立即启动。
        let st = unsafe { AudioQueueStart(playback.queue, ptr::null()) };
        if st != 0 {
            return Err(failed("无法启动 macOS 音频输出队列", st));
        }

        Ok(playback)
    }
}

impl AudioPlayback for MacAudioPlayback {
    fn write_pcm(&mut self, samples: &[i16]) -> Result<(), PlatformError> {
        if samples.is_empty() {
            return Ok(());
        }
        let mut ring = self
            .shared
            .ring
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        push_bounded(&mut ring, samples, MAX_BUFFERED_SAMPLES);
        Ok(())
    }
}

impl Drop for MacAudioPlayback {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::Release);
        // SAFETY: self.queue 有效且不在 AudioQueue 回调线程中销毁；
        // inImmediate = 1 同步等待所有在途回调返回后才返回，并自动释放关联缓冲区。
        unsafe {
            AudioQueueDispose(self.queue, 1);
        }
        // SAFETY: AudioQueueDispose 已返回，不会再有任何回调读取 user_data，
        // 此处安全回收 new() 中通过 Arc::into_raw 转出的唯一原始引用计数。
        let _ = unsafe { Arc::from_raw(self.user_data) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asbd_layout_matches_core_audio_abi() {
        assert_eq!(size_of::<AudioStreamBasicDescription>(), 40);
        assert_eq!(align_of::<AudioStreamBasicDescription>(), 8);
        assert_eq!(size_of::<AudioQueueBuffer>(), 56);
        assert_eq!(align_of::<AudioQueueBuffer>(), 8);
        assert_eq!(FRAME_SAMPLES, 1_920);
        assert_eq!(FRAME_BYTES, 3_840);
        assert_eq!(PCM_FORMAT.format_id, 0x6C70_636D);
        assert_eq!(PCM_FORMAT.format_flags, 12);
        assert_eq!(PCM_FORMAT.sample_rate.to_bits(), 48_000.0_f64.to_bits());
        assert_eq!(PCM_FORMAT.bytes_per_frame, 4);
        assert_eq!(PCM_FORMAT.bytes_per_packet, 4);
        assert_eq!(PCM_FORMAT.frames_per_packet, 1);
        assert_eq!(PCM_FORMAT.channels_per_frame, 2);
        assert_eq!(PCM_FORMAT.bits_per_channel, 16);
    }

    #[test]
    fn ring_buffer_drops_oldest_on_overflow_and_pads_silence_on_underrun() {
        let mut ring = VecDeque::new();
        push_bounded(&mut ring, &[1, 2, 3, 4], 4);
        push_bounded(&mut ring, &[5, 6], 4);
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), vec![3, 4, 5, 6]);

        push_bounded(&mut ring, &[10, 11, 12, 13, 14, 15], 4);
        assert_eq!(
            ring.iter().copied().collect::<Vec<_>>(),
            vec![12, 13, 14, 15]
        );

        let mut frame = [99i16; FRAME_SAMPLES];
        pop_frame(&mut ring, &mut frame);
        assert_eq!(&frame[..4], &[12, 13, 14, 15]);
        assert!(frame[4..].iter().all(|&s| s == 0));
        assert!(ring.is_empty());
    }
}
