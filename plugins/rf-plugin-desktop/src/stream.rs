//! 被控端推流：采集显示器画面，用图块编码发送变化的部分。
//!
//! - 在独立线程中运行，会话结束（[`DesktopStream`] 被丢弃）或连接关闭时停止；
//! - 连接拥塞时发送方拒绝视频包，编码器把未送达的图块留到下一帧，因此只会降低帧率，不会出错；
//! - 控制端可以请求切换显示器（数据通道消息 [`encode_select`]），切换后重新发送完整画面。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_codec::tiles::{BgraRef, TileEncoder};
use rf_link::{ChannelKind, Link};
use rf_platform::{PlatformError, ScreenStream};
use rf_session::{Screen, ViewStream};

/// 采集一块显示器：显示器编号与最大宽度。
pub(crate) type Capture =
    Arc<dyn Fn(u32, u32) -> Result<Box<dyn ScreenStream>, PlatformError> + Send + Sync>;

/// 画面最大宽度（逻辑像素）。
const MAX_WIDTH: u32 = 1920;
/// 每个视频包的目标大小。
const PACKET: usize = 256 * 1024;
/// 两次检查新画面之间的间隔（约 60 次每秒；实际帧率由采集决定）。
const POLL: Duration = Duration::from_millis(16);

const SELECT_MAGIC: &[u8; 6] = b"RFDSEL";

/// 控制端请求切换到某块显示器。
pub(crate) fn encode_select(display: u32) -> Vec<u8> {
    let mut out = SELECT_MAGIC.to_vec();
    out.extend_from_slice(&display.to_be_bytes());
    out
}

pub(crate) fn decode_select(bytes: &[u8]) -> Option<u32> {
    let rest = bytes.strip_prefix(SELECT_MAGIC.as_slice())?;
    let b: [u8; 4] = rest.try_into().ok()?;
    Some(u32::from_be_bytes(b))
}

/// 正在推送的画面。
pub(crate) struct DesktopStream {
    stop: Arc<AtomicBool>,
    selected: Arc<AtomicU32>,
    displays: Vec<u32>,
    thread: Option<JoinHandle<()>>,
}

impl ViewStream for DesktopStream {
    fn on_data(&mut self, payload: &[u8]) {
        // 只接受本机真实存在的显示器。
        if let Some(d) = decode_select(payload)
            && self.displays.contains(&d)
        {
            self.selected.store(d, Ordering::SeqCst);
        }
    }
}

impl Drop for DesktopStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 开始推送：默认主显示器。
pub(crate) fn start(
    link: Arc<Link>,
    displays: &[Screen],
    capture: Capture,
) -> Result<Box<dyn ViewStream>, String> {
    let first = displays
        .iter()
        .find(|s| s.primary)
        .or_else(|| displays.first())
        .map(|s| s.id)
        .ok_or("没有可共享的显示器")?;
    let stop = Arc::new(AtomicBool::new(false));
    let selected = Arc::new(AtomicU32::new(first));
    let (flag, sel) = (stop.clone(), selected.clone());
    let thread = thread::Builder::new()
        .name("rf-desktop-stream".to_owned())
        .spawn(move || run(&link, &flag, &sel, &capture))
        .map_err(|e| e.to_string())?;
    Ok(Box::new(DesktopStream {
        stop,
        selected,
        displays: displays.iter().map(|s| s.id).collect(),
        thread: Some(thread),
    }))
}

fn run(link: &Link, stop: &AtomicBool, selected: &AtomicU32, capture: &Capture) {
    let mut encoder = TileEncoder::new();
    let mut current: Option<(u32, Box<dyn ScreenStream>)> = None;
    let mut last_frame: Option<rf_platform::ScreenFrame> = None;
    let mut retry_at = Instant::now();
    // 有新画面，或上一帧有图块因拥塞没有送达时才编码；静止画面不做任何比较。
    let mut pending = false;
    while !stop.load(Ordering::SeqCst) && !link.is_closed() {
        let want = selected.load(Ordering::SeqCst);
        if current.as_ref().is_none_or(|(d, _)| *d != want) && Instant::now() >= retry_at {
            current = None;
            last_frame = None;
            match capture(want, MAX_WIDTH) {
                Ok(s) => {
                    current = Some((want, s));
                    encoder.reset();
                }
                // 权限或显示器暂时不可用：稍后重试，不结束会话。
                Err(_) => retry_at = Instant::now() + Duration::from_secs(1),
            }
        }
        if let Some((_, s)) = &mut current
            && let Some(f) = s.latest()
        {
            last_frame = Some(f);
            pending = true;
        }
        if pending && let Some(f) = &last_frame {
            let stats = encoder.encode(
                BgraRef {
                    width: f.width,
                    height: f.height,
                    stride: f.stride,
                    data: &f.data,
                },
                PACKET,
                |p| link.send(ChannelKind::Video, p).is_ok(),
            );
            pending = stats.backlogged;
        }
        thread::sleep(if pending { POLL * 2 } else { POLL });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_message_roundtrip() {
        assert_eq!(decode_select(&encode_select(69_734_406)), Some(69_734_406));
        assert_eq!(decode_select(b"RFDSEL\x00"), None);
        assert_eq!(decode_select(b"nope"), None);
    }
}
