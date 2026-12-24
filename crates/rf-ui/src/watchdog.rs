//! 零锁 GUI 主线程卡死看门狗。
//!
//! 主线程进入关键回调（`tick_host`、`view`、`redraw`、`sync_overlay`、`window_event` 等）时仅写原子变量，
//! 正常运行时零分配、零锁、零磁盘 IO；若主线程在同一非空闲阶段连续停留超过 3 秒，
//! 后台线程立即将阶段名、耗时与插件面包屑追加写入 `hang-trace.log` 以便精确定位。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const STALL_THRESHOLDS_MS: [u64; 3] = [3_000, 10_000, 30_000];
#[cfg(target_os = "windows")]
const LOOP_STALL_THRESHOLDS_MS: [u64; 3] = [5_000, 15_000, 45_000];
/// 忽略超过 120 秒的单次心跳间隔，避免系统休眠/睡眠唤醒误报。
#[cfg(target_os = "windows")]
const LOOP_SLEEP_CUTOFF_MS: u64 = 120_000;
const POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Phase {
    Idle = 0,
    Resumed = 1,
    UserEvent = 2,
    TickHost = 3,
    HostView = 4,
    SyncOverlay = 5,
    WindowEvent = 6,
    RedrawGetTexture = 7,
    RedrawRender = 8,
    RedrawPresent = 9,
    RedrawConfigure = 10,
}

impl Phase {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Resumed,
            2 => Self::UserEvent,
            3 => Self::TickHost,
            4 => Self::HostView,
            5 => Self::SyncOverlay,
            6 => Self::WindowEvent,
            7 => Self::RedrawGetTexture,
            8 => Self::RedrawRender,
            9 => Self::RedrawPresent,
            10 => Self::RedrawConfigure,
            _ => Self::Idle,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Resumed => "resumed",
            Self::UserEvent => "user_event",
            Self::TickHost => "tick_host",
            Self::HostView => "host_view",
            Self::SyncOverlay => "sync_overlay",
            Self::WindowEvent => "window_event",
            Self::RedrawGetTexture => "redraw_get_texture",
            Self::RedrawRender => "redraw_render",
            Self::RedrawPresent => "redraw_present",
            Self::RedrawConfigure => "redraw_configure",
        }
    }
}

struct State {
    epoch: Instant,
    phase: AtomicU8,
    entered_ms: AtomicU64,
    last_beat_ms: AtomicU64,
    last_event: AtomicU8,
    seq: AtomicU64,
    stop: AtomicBool,
    stop_mu: Mutex<bool>,
    stop_cv: Condvar,
    gpu_info: OnceLock<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum LastEvent {
    None = 0,
    Resumed = 1,
    NewEvents = 2,
    UserEvent = 3,
    ResizedZero = 4,
    ResizedNonZero = 5,
    FocusedTrue = 6,
    FocusedFalse = 7,
    Moved = 8,
    OccludedTrue = 9,
    OccludedFalse = 10,
    RedrawRequested = 11,
    CursorLeft = 12,
    Pointer = 13,
    Keyboard = 14,
    ScaleChanged = 15,
    OtherWindow = 16,
}

impl LastEvent {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Resumed,
            2 => Self::NewEvents,
            3 => Self::UserEvent,
            4 => Self::ResizedZero,
            5 => Self::ResizedNonZero,
            6 => Self::FocusedTrue,
            7 => Self::FocusedFalse,
            8 => Self::Moved,
            9 => Self::OccludedTrue,
            10 => Self::OccludedFalse,
            11 => Self::RedrawRequested,
            12 => Self::CursorLeft,
            13 => Self::Pointer,
            14 => Self::Keyboard,
            15 => Self::ScaleChanged,
            16 => Self::OtherWindow,
            _ => Self::None,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Resumed => "resumed",
            Self::NewEvents => "new_events",
            Self::UserEvent => "user_event",
            Self::ResizedZero => "resized_0x0",
            Self::ResizedNonZero => "resized",
            Self::FocusedTrue => "focused_true",
            Self::FocusedFalse => "focused_false",
            Self::Moved => "moved",
            Self::OccludedTrue => "occluded_true",
            Self::OccludedFalse => "occluded_false",
            Self::RedrawRequested => "redraw",
            Self::CursorLeft => "cursor_left",
            Self::Pointer => "pointer",
            Self::Keyboard => "keyboard",
            Self::ScaleChanged => "scale_changed",
            Self::OtherWindow => "window_other",
        }
    }
}

impl State {
    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }
}

pub(crate) struct Watchdog {
    state: Arc<State>,
    version: String,
    thread: Option<JoinHandle<()>>,
}

pub(crate) struct WatchdogHandle {
    state: Arc<State>,
}

pub(crate) struct PhaseGuard {
    state: Arc<State>,
    prev_phase: u8,
    prev_entered: u64,
}

impl Drop for PhaseGuard {
    fn drop(&mut self) {
        self.state
            .entered_ms
            .store(self.prev_entered, Ordering::Relaxed);
        self.state.phase.store(self.prev_phase, Ordering::Release);
        self.state.seq.fetch_add(1, Ordering::Release);
    }
}

impl WatchdogHandle {
    pub(crate) fn beat(&self, ev: LastEvent) {
        self.state.last_event.store(ev as u8, Ordering::Relaxed);
        self.state
            .last_beat_ms
            .store(self.state.now_ms().max(1), Ordering::Relaxed);
    }

    pub(crate) fn set_gpu_info(&self, info: String) {
        let _ = self.state.gpu_info.set(info);
    }

    pub(crate) fn enter(&self, phase: Phase) -> PhaseGuard {
        let now = self.state.now_ms();
        let prev_phase = self.state.phase.swap(phase as u8, Ordering::AcqRel);
        let prev_entered = self.state.entered_ms.swap(now, Ordering::Relaxed);
        self.state.seq.fetch_add(1, Ordering::Release);
        PhaseGuard {
            state: self.state.clone(),
            prev_phase,
            prev_entered,
        }
    }
}

impl Watchdog {
    pub(crate) fn start(version: String) -> Self {
        let state = Arc::new(State {
            epoch: Instant::now(),
            phase: AtomicU8::new(Phase::Idle as u8),
            entered_ms: AtomicU64::new(0),
            last_beat_ms: AtomicU64::new(0),
            last_event: AtomicU8::new(LastEvent::None as u8),
            seq: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            stop_mu: Mutex::new(false),
            stop_cv: Condvar::new(),
            gpu_info: OnceLock::new(),
        });
        let bg = state.clone();
        let ver = version.clone();
        let thread = thread::Builder::new()
            .name("rf-ui-watchdog".to_owned())
            .spawn(move || monitor_loop(&bg, &ver))
            .ok();
        Self {
            state,
            version,
            thread,
        }
    }

    pub(crate) fn handle(&self) -> WatchdogHandle {
        let _ = &self.version;
        WatchdogHandle {
            state: self.state.clone(),
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        {
            let mut stopped = self
                .state
                .stop_mu
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *stopped = true;
            self.state.stop_cv.notify_all();
        }
        if let Some(t) = self.thread.take() {
            let deadline = Instant::now() + Duration::from_millis(600);
            while !t.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

fn log_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RUSTFLOWS_DATA_DIR") {
        return Some(PathBuf::from(dir).join("hang-trace.log"));
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .map(|a| PathBuf::from(a).join("RustFlows").join("hang-trace.log"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| {
            PathBuf::from(h)
                .join("Library/Application Support/RustFlows")
                .join("hang-trace.log")
        })
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            return Some(PathBuf::from(xdg).join("rustflows").join("hang-trace.log"));
        }
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(".config/rustflows/hang-trace.log"))
    }
}

fn append_line(line: &str) {
    let Some(path) = log_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{line}");
        let _ = file.flush();
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn monitor_loop(state: &State, version: &str) {
    let mut stalled_seq: Option<(u64, u8, usize)> = None;
    #[cfg(target_os = "windows")]
    let mut loop_stall: Option<(u64, usize)> = None;
    while !state.stop.load(Ordering::Acquire) {
        {
            let guard = state
                .stop_mu
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !*guard {
                let _ = state.stop_cv.wait_timeout(guard, POLL_INTERVAL);
            }
        }
        if state.stop.load(Ordering::Acquire) {
            break;
        }
        let seq = state.seq.load(Ordering::Acquire);
        let phase_raw = state.phase.load(Ordering::Acquire);
        let entered = state.entered_ms.load(Ordering::Relaxed);
        let phase = Phase::from_u8(phase_raw);

        if phase == Phase::Idle {
            if let Some((_, prev_phase, _)) = stalled_seq.take() {
                append_line(&format!(
                    "[unix={}] {version} GUI_RECOVERED from={}",
                    unix_secs(),
                    Phase::from_u8(prev_phase).name()
                ));
            }
            #[cfg(target_os = "windows")]
            {
                let beat = state.last_beat_ms.load(Ordering::Relaxed);
                let silent = if beat > 0 {
                    state.now_ms().saturating_sub(beat)
                } else {
                    0
                };
                if (5_000..LOOP_SLEEP_CUTOFF_MS).contains(&silent) {
                    let level = LOOP_STALL_THRESHOLDS_MS
                        .iter()
                        .filter(|&&t| silent >= t)
                        .count();
                    let should_log = match loop_stall {
                        Some((b, prev)) if b == beat => level > prev,
                        _ => true,
                    };
                    if should_log {
                        let ev = LastEvent::from_u8(state.last_event.load(Ordering::Relaxed)).name();
                        let gpu = state.gpu_info.get().map_or("unknown", String::as_str);
                        let sample = rf_ui_core::sample_stall_detail()
                            .map(|s| format!(" {s}"))
                            .unwrap_or_default();
                        append_line(&format!(
                            "[unix={}] {version} GUI_LOOP_STALL {}ms phase=idle ev={ev} beat={} seq={} gpu=\"{gpu}\"{sample}",
                            unix_secs(),
                            silent,
                            beat,
                            seq
                        ));
                        loop_stall = Some((beat, level));
                    }
                } else if let Some((stalled_beat, _)) = loop_stall
                    && beat != stalled_beat
                {
                    loop_stall = None;
                    append_line(&format!(
                        "[unix={}] {version} GUI_LOOP_RECOVERED beat={}",
                        unix_secs(),
                        beat
                    ));
                }
            }
            continue;
        }
        #[cfg(target_os = "windows")]
        {
            loop_stall = None;
        }

        let elapsed = state.now_ms().saturating_sub(entered);
        let level = STALL_THRESHOLDS_MS
            .iter()
            .filter(|&&t| elapsed >= t)
            .count();
        if level == 0 {
            if let Some((_, prev_phase, _)) = stalled_seq.take() {
                append_line(&format!(
                    "[unix={}] {version} GUI_RECOVERED from={}",
                    unix_secs(),
                    Phase::from_u8(prev_phase).name()
                ));
            }
            continue;
        }

        let should_log = match stalled_seq {
            Some((s, _, prev_level)) if s == seq => level > prev_level,
            _ => true,
        };
        if should_log {
            let crumb = rf_ui_core::hang_breadcrumb();
            let ev = LastEvent::from_u8(state.last_event.load(Ordering::Relaxed)).name();
            let gpu = state.gpu_info.get().map_or("unknown", String::as_str);
            let sample = rf_ui_core::sample_stall_detail()
                .map(|s| format!(" {s}"))
                .unwrap_or_default();
            append_line(&format!(
                "[unix={}] {version} GUI_STALL {}ms phase={} ev={ev} crumb={} seq={} gpu=\"{gpu}\"{sample}",
                unix_secs(),
                elapsed,
                phase.name(),
                crumb,
                seq
            ));
            stalled_seq = Some((seq, phase_raw, level));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_phase_guard_restores_previous_phase() {
        let wd = Watchdog::start("v-test".to_owned());
        let h = wd.handle();
        assert_eq!(wd.state.phase.load(Ordering::Acquire), Phase::Idle as u8);
        {
            let _outer = h.enter(Phase::UserEvent);
            assert_eq!(
                wd.state.phase.load(Ordering::Acquire),
                Phase::UserEvent as u8
            );
            {
                let _inner = h.enter(Phase::TickHost);
                assert_eq!(
                    wd.state.phase.load(Ordering::Acquire),
                    Phase::TickHost as u8
                );
            }
            assert_eq!(
                wd.state.phase.load(Ordering::Acquire),
                Phase::UserEvent as u8
            );
        }
        assert_eq!(wd.state.phase.load(Ordering::Acquire), Phase::Idle as u8);
    }
}
