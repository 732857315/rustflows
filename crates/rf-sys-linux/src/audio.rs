//! Linux 实时音频环回采集与播放（PipeWire / PulseAudio）。
//!
//! 通过参数数组直接调用系统音频命令行工具（不经过 shell，无 glibc 动态库依赖，
//! 因此在无图形服务器或 musl 静态构建下均可安全降级）：
//! - 采集：优先 `parec`（`--device=@DEFAULT_MONITOR@`，同时兼容原生 PulseAudio 与 `pipewire-pulse`），
//!   其次 `pw-cat`（`-P stream.capture.sink=true`）；
//! - 播放：优先 `pacat`，其次 `pw-cat`，由独立写线程通过条件变量消费有界队列，避免 `write_pcm` 阻塞。

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use rf_platform_api::{
    AUDIO_CHANNELS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE, AudioCapture, AudioFormat,
    AudioPlayback, PlatformError,
};

const _: () = assert!(AUDIO_SAMPLE_RATE == 48_000 && AUDIO_CHANNELS == 2);

/// 单个 20 ms 帧的交错 `i16` 样本总数（960 × 2 = 1,920）。
const FRAME_SAMPLES: usize = AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS as usize;
/// 单个 20 ms 帧的字节数（1,920 × 2 = 3,840）。
const FRAME_BYTES: usize = FRAME_SAMPLES * size_of::<i16>();
/// 采集缓冲队列上限（12 × 20 ms = 240 ms）。
const MAX_CAPTURE_FRAMES: usize = 12;
/// 播放环形缓冲上限（样本数，约 160 ms @ 48 kHz 立体声）。
const MAX_PLAYBACK_SAMPLES: usize = 15_360;

const PAREC_ARGS: &[&str] = &[
    "--raw",
    "--format=s16le",
    "--rate=48000",
    "--channels=2",
    "--device=@DEFAULT_MONITOR@",
    "--latency-msec=20",
];
const PW_RECORD_ARGS: &[&str] = &[
    "--record",
    "--raw",
    "--rate",
    "48000",
    "--channels",
    "2",
    "--format",
    "s16",
    "-P",
    "stream.capture.sink=true",
    "-",
];
const PACAT_ARGS: &[&str] = &[
    "--playback",
    "--raw",
    "--format=s16le",
    "--rate=48000",
    "--channels=2",
    "--latency-msec=20",
];
const PW_PLAYBACK_ARGS: &[&str] = &[
    "--playback",
    "--raw",
    "--rate",
    "48000",
    "--channels",
    "2",
    "--format",
    "s16",
    "-",
];

pub(crate) fn find_cmd(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if let Ok(meta) = std::fs::metadata(&candidate)
            && meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
        {
            return Some(candidate);
        }
    }
    None
}

/// 当前环境是否存在可用的音频环回采集工具。
pub(crate) fn capture_available() -> bool {
    find_cmd("parec").is_some() || find_cmd("pw-cat").is_some()
}

/// 当前环境是否存在可用的音频播放工具。
pub(crate) fn playback_available() -> bool {
    find_cmd("pacat").is_some() || find_cmd("pw-cat").is_some()
}

fn spawn_first(
    candidates: &[(&str, &[&str])],
    pipe_stdin: bool,
    pipe_stdout: bool,
) -> Result<Child, PlatformError> {
    let mut found_any = false;
    let mut last_err = None;
    for &(program, args) in candidates {
        let Some(path) = find_cmd(program) else {
            continue;
        };
        found_any = true;
        let mut cmd = Command::new(&path);
        cmd.args(args)
            .stdin(if pipe_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(if pipe_stdout {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::null());
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(e) => last_err = Some(format!("无法启动 {program}：{e}")),
        }
    }
    if !found_any {
        return Err(PlatformError::Unsupported);
    }
    Err(PlatformError::Failed(
        last_err.unwrap_or_else(|| "无法启动 Linux 音频子进程".to_owned()),
    ))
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

/// Linux 系统输出环回音频采集（48 kHz 立体声 `i16` PCM）。
pub(crate) struct LinuxAudioCapture {
    queue: Arc<Mutex<VecDeque<Vec<i16>>>>,
    stop: Arc<AtomicBool>,
    child: Option<Child>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for LinuxAudioCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinuxAudioCapture").finish_non_exhaustive()
    }
}

impl LinuxAudioCapture {
    /// 启动系统默认输出监视器的环回采集。
    pub(crate) fn start() -> Result<Self, PlatformError> {
        let mut child = spawn_first(
            &[("parec", PAREC_ARGS), ("pw-cat", PW_RECORD_ARGS)],
            false,
            true,
        )?;
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PlatformError::Failed(
                "无法获取音频采集标准输出管道".to_owned(),
            ));
        };

        let queue = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_CAPTURE_FRAMES)));
        let stop = Arc::new(AtomicBool::new(false));
        let q_bg = Arc::clone(&queue);
        let stop_bg = Arc::clone(&stop);

        let handle = match thread::Builder::new()
            .name("rf-audio-cap".to_owned())
            .spawn(move || {
                let mut raw = [0u8; FRAME_BYTES];
                while !stop_bg.load(Ordering::Acquire) {
                    if stdout.read_exact(&mut raw).is_err() {
                        break;
                    }
                    let mut frame = Vec::with_capacity(FRAME_SAMPLES);
                    for chunk in raw.chunks_exact(2) {
                        frame.push(i16::from_le_bytes([chunk[0], chunk[1]]));
                    }
                    let mut q = q_bg.lock().unwrap_or_else(PoisonError::into_inner);
                    while q.len() >= MAX_CAPTURE_FRAMES {
                        q.pop_front();
                    }
                    q.push_back(frame);
                }
            }) {
            Ok(h) => h,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PlatformError::Failed(format!("无法创建音频采集线程：{e}")));
            }
        };

        Ok(Self {
            queue,
            stop,
            child: Some(child),
            thread: Some(handle),
        })
    }
}

impl AudioCapture for LinuxAudioCapture {
    fn format(&self) -> AudioFormat {
        AudioFormat {
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: AUDIO_CHANNELS,
        }
    }

    fn next_frame(&mut self) -> Option<Vec<i16>> {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }
}

impl Drop for LinuxAudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(ref mut child) = self.child {
            let _ = child.kill();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
    }
}

struct PlaybackState {
    samples: VecDeque<i16>,
    stopping: bool,
    dead: bool,
}

struct PlaybackShared {
    state: Mutex<PlaybackState>,
    wake: Condvar,
}

/// Linux 低延迟音频播放（48 kHz 立体声 `i16` PCM）。
pub(crate) struct LinuxAudioPlayback {
    shared: Arc<PlaybackShared>,
    child: Option<Child>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for LinuxAudioPlayback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinuxAudioPlayback").finish_non_exhaustive()
    }
}

impl LinuxAudioPlayback {
    /// 启动实时音频播放子进程与后台写线程。
    pub(crate) fn start() -> Result<Self, PlatformError> {
        let mut child = spawn_first(
            &[("pacat", PACAT_ARGS), ("pw-cat", PW_PLAYBACK_ARGS)],
            true,
            false,
        )?;
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PlatformError::Failed(
                "无法获取音频播放标准输入管道".to_owned(),
            ));
        };

        let shared = Arc::new(PlaybackShared {
            state: Mutex::new(PlaybackState {
                samples: VecDeque::with_capacity(MAX_PLAYBACK_SAMPLES),
                stopping: false,
                dead: false,
            }),
            wake: Condvar::new(),
        });
        let shared_bg = Arc::clone(&shared);

        let handle = match thread::Builder::new()
            .name("rf-audio-play".to_owned())
            .spawn(move || {
                let mut bytes = Vec::with_capacity(FRAME_BYTES * 2);
                loop {
                    bytes.clear();
                    {
                        let mut state = shared_bg
                            .state
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        while state.samples.is_empty() && !state.stopping {
                            state = shared_bg
                                .wake
                                .wait(state)
                                .unwrap_or_else(PoisonError::into_inner);
                        }
                        if state.stopping {
                            break;
                        }
                        let count = state.samples.len().min(FRAME_SAMPLES * 2);
                        for _ in 0..count {
                            if let Some(sample) = state.samples.pop_front() {
                                bytes.extend_from_slice(&sample.to_le_bytes());
                            }
                        }
                    }
                    if !bytes.is_empty() && stdin.write_all(&bytes).is_err() {
                        let mut state = shared_bg
                            .state
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        state.dead = true;
                        break;
                    }
                }
            }) {
            Ok(h) => h,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PlatformError::Failed(format!("无法创建音频播放线程：{e}")));
            }
        };

        Ok(Self {
            shared,
            child: Some(child),
            thread: Some(handle),
        })
    }
}

impl AudioPlayback for LinuxAudioPlayback {
    fn write_pcm(&mut self, samples: &[i16]) -> Result<(), PlatformError> {
        if samples.is_empty() {
            return Ok(());
        }
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.dead {
            return Err(PlatformError::Failed("Linux 音频播放进程已退出".to_owned()));
        }
        push_bounded(&mut state.samples, samples, MAX_PLAYBACK_SAMPLES);
        self.shared.wake.notify_one();
        Ok(())
    }
}

impl Drop for LinuxAudioPlayback {
    fn drop(&mut self) {
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.stopping = true;
            state.samples.clear();
            self.shared.wake.notify_all();
        }
        if let Some(ref mut child) = self.child {
            let _ = child.kill();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_ring_caps_at_limit() {
        let mut ring = VecDeque::new();
        let chunk = vec![7i16; 10_000];
        push_bounded(&mut ring, &chunk, MAX_PLAYBACK_SAMPLES);
        let newer = vec![9i16; 10_000];
        push_bounded(&mut ring, &newer, MAX_PLAYBACK_SAMPLES);
        assert_eq!(ring.len(), MAX_PLAYBACK_SAMPLES);
        assert_eq!(ring.front().copied(), Some(7));
        assert_eq!(ring.back().copied(), Some(9));
    }
}
