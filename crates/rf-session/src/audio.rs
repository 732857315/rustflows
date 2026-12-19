//! 实时远程音频流（`ChannelKind::Audio`，魔数 `b"RFAU"`，控制开关走 `ChannelKind::Data` 魔数 `b"RFAUC"`）。
//!
//! - 音频数据采用每帧独立 IMA-ADPCM 4:1 压缩（48 kHz 立体声约 392 kbps，支持无损 PCM 回退）；
//! - 连续静音帧自动跳过发送（静音门限），静止桌面零音频带宽；
//! - 发送端按需在收到 `encode_audio_set(true)` 后才打开采集设备，断连或 `false` 时立即释放设备；
//! - 接收端延迟打开 `PlatformBackend::audio_playback()`，避免未开启声音时占用系统音频会话。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_codec::{decode_ima_adpcm, encode_ima_adpcm, is_silent};
use rf_link::{ChannelKind, Link};
use rf_platform::{
    AUDIO_CHANNELS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE, AudioCapture, AudioPlayback,
    PlatformBackend,
};

const DATA_MAGIC: &[u8; 4] = b"RFAU";
const CTRL_MAGIC: &[u8; 5] = b"RFAUC";
const CODEC_PCM_S16LE: u8 = 0;
const CODEC_IMA_ADPCM: u8 = 1;
const SILENCE_THRESHOLD: i16 = 24;
const MAX_AUDIO_BACKLOG: usize = 4;

/// 编码音频开关控制消息（`ChannelKind::Data`）。
pub fn encode_audio_set(enabled: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(6);
    out.extend_from_slice(CTRL_MAGIC);
    out.push(u8::from(enabled));
    out
}

/// 解码音频开关控制消息。
pub fn decode_audio_set(payload: &[u8]) -> Option<bool> {
    let rest = payload.strip_prefix(CTRL_MAGIC.as_slice())?;
    (rest.len() == 1).then_some(rest[0] != 0)
}

/// 编码一条音频数据帧（`ChannelKind::Audio`）。
pub fn encode_audio_frame(
    sample_rate: u32,
    channels: u16,
    seq: u32,
    pcm: &[i16],
    compress: bool,
) -> Option<Vec<u8>> {
    let ch = usize::from(channels);
    if !(1..=2).contains(&ch) || pcm.is_empty() || !pcm.len().is_multiple_of(ch) {
        return None;
    }
    let frames = u16::try_from(pcm.len() / ch).ok()?;
    let (codec, body) = if compress {
        (CODEC_IMA_ADPCM, encode_ima_adpcm(pcm, channels))
    } else {
        let mut raw = Vec::with_capacity(pcm.len() * 2);
        for &s in pcm {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        (CODEC_PCM_S16LE, raw)
    };
    if body.is_empty() || body.len() > 60 * 1024 {
        return None;
    }
    let mut out = Vec::with_capacity(14 + body.len());
    out.extend_from_slice(DATA_MAGIC);
    out.push(codec);
    out.push(channels as u8);
    out.extend_from_slice(&sample_rate.to_be_bytes());
    out.extend_from_slice(&frames.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&body);
    Some(out)
}

/// 解码一条音频数据帧，返回 `(sample_rate, channels, seq, pcm_interleaved)`。
pub fn decode_audio_frame(payload: &[u8]) -> Option<(u32, u16, u32, Vec<i16>)> {
    let rest = payload.strip_prefix(DATA_MAGIC.as_slice())?;
    if rest.len() < 12 {
        return None;
    }
    let codec = rest[0];
    let channels = u16::from(rest[1]);
    if !(1..=2).contains(&channels) {
        return None;
    }
    let sample_rate = u32::from_be_bytes([rest[2], rest[3], rest[4], rest[5]]);
    let frames = usize::from(u16::from_be_bytes([rest[6], rest[7]]));
    let seq = u32::from_be_bytes([rest[8], rest[9], rest[10], rest[11]]);
    let body = &rest[12..];
    if frames == 0 || frames > 16_384 || !(8_000..=192_000).contains(&sample_rate) {
        return None;
    }
    let pcm = match codec {
        CODEC_IMA_ADPCM => decode_ima_adpcm(body, channels, frames)?,
        CODEC_PCM_S16LE => {
            let need = frames * usize::from(channels) * 2;
            if body.len() < need {
                return None;
            }
            body[..need]
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]))
                .collect()
        }
        _ => return None,
    };
    Some((sample_rate, channels, seq, pcm))
}

/// 判断是否属于 `RFAU` 音频数据帧。
pub fn is_audio_frame(payload: &[u8]) -> bool {
    payload.starts_with(DATA_MAGIC) && !payload.starts_with(CTRL_MAGIC)
}

/// 被控端音频采集推流器（丢弃即停止并释放采集设备）。
pub(crate) struct AudioStream {
    stop: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for AudioStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioStream")
            .field("enabled", &self.enabled.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl AudioStream {
    pub(crate) fn start(link: Arc<Link>) -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let enabled = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let enabled_bg = Arc::clone(&enabled);
        let thread = thread::Builder::new()
            .name("rf-audio-capture".to_owned())
            .spawn(move || run_capture(&link, &stop_bg, &enabled_bg))
            .ok()?;
        Some(Self {
            stop,
            enabled,
            thread: Some(thread),
        })
    }

    pub(crate) fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Release);
    }
}

impl Drop for AudioStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            crate::agent::join_bounded(t, Duration::from_millis(300));
        }
    }
}

fn run_capture(link: &Link, stop: &AtomicBool, enabled: &AtomicBool) {
    let mut cap: Option<Box<dyn AudioCapture>> = None;
    let mut pending: Vec<i16> = Vec::with_capacity(AUDIO_FRAME_SAMPLES * usize::from(AUDIO_CHANNELS) * 4);
    let mut seq = 0u32;
    let mut retry_at = Instant::now();
    let mut sample_rate = AUDIO_SAMPLE_RATE;
    let mut channels = AUDIO_CHANNELS;

    while !stop.load(Ordering::Acquire) && !link.is_closed() {
        if !enabled.load(Ordering::Acquire) {
            if cap.take().is_some() {
                pending.clear();
            }
            thread::sleep(Duration::from_millis(40));
            continue;
        }
        if cap.is_none() {
            if Instant::now() < retry_at {
                thread::sleep(Duration::from_millis(40));
                continue;
            }
            match rf_platform::platform_backend().audio_capture() {
                Ok(c) => {
                    let fmt = c.format();
                    sample_rate = fmt.sample_rate;
                    channels = fmt.channels.clamp(1, 2);
                    pending.clear();
                    cap = Some(c);
                }
                Err(_) => {
                    retry_at = Instant::now() + Duration::from_secs(2);
                    thread::sleep(Duration::from_millis(80));
                    continue;
                }
            }
        }
        let mut got = false;
        if let Some(c) = &mut cap {
            while let Some(chunk) = c.next_frame() {
                pending.extend_from_slice(&chunk);
                got = true;
                if pending.len() >= AUDIO_FRAME_SAMPLES * usize::from(channels) * 8 {
                    break;
                }
            }
        }
        let chunk_len = AUDIO_FRAME_SAMPLES * usize::from(channels);
        while pending.len() >= chunk_len {
            let frame: Vec<i16> = pending.drain(..chunk_len).collect();
            if is_silent(&frame, SILENCE_THRESHOLD) {
                seq = seq.wrapping_add(1);
                continue;
            }
            if link.bulk_backlog() >= MAX_AUDIO_BACKLOG {
                seq = seq.wrapping_add(1);
                continue;
            }
            if let Some(pkt) = encode_audio_frame(sample_rate, channels, seq, &frame, true) {
                let _ = link.send(ChannelKind::Audio, pkt);
            }
            seq = seq.wrapping_add(1);
        }
        if !got {
            thread::sleep(Duration::from_millis(6));
        }
    }
}

/// 控制端音频播放接收器（支持按需开关与延迟打开设备）。
pub struct AudioSink {
    enabled: bool,
    playback: Option<Box<dyn AudioPlayback>>,
    failed_until: Option<Instant>,
    pub frames: u64,
}

impl Default for AudioSink {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for AudioSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioSink")
            .field("enabled", &self.enabled)
            .field("open", &self.playback.is_some())
            .field("frames", &self.frames)
            .finish()
    }
}

impl AudioSink {
    pub fn new() -> Self {
        Self {
            enabled: false,
            playback: None,
            failed_until: None,
            frames: 0,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
        if !on {
            self.playback = None;
            self.failed_until = None;
        }
    }

    pub fn on_frame(&mut self, platform: &dyn PlatformBackend, payload: &[u8]) {
        if !self.enabled || !is_audio_frame(payload) {
            return;
        }
        let Some((_rate, channels, _seq, mut pcm)) = decode_audio_frame(payload) else {
            return;
        };
        if channels == 1 {
            let mut stereo = Vec::with_capacity(pcm.len() * 2);
            for s in pcm {
                stereo.push(s);
                stereo.push(s);
            }
            pcm = stereo;
        }
        if self.playback.is_none() {
            if self
                .failed_until
                .is_some_and(|t| Instant::now() < t)
            {
                return;
            }
            match platform.audio_playback() {
                Ok(pb) => self.playback = Some(pb),
                Err(_) => {
                    self.failed_until = Some(Instant::now() + Duration::from_secs(3));
                    return;
                }
            }
        }
        if let Some(pb) = &mut self.playback {
            if pb.write_pcm(&pcm).is_ok() {
                self.frames = self.frames.saturating_add(1);
            } else {
                self.playback = None;
                self.failed_until = Some(Instant::now() + Duration::from_secs(1));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_ctrl_and_frame_roundtrip() {
        assert_eq!(decode_audio_set(&encode_audio_set(true)), Some(true));
        assert_eq!(decode_audio_set(&encode_audio_set(false)), Some(false));
        assert!(!is_audio_frame(&encode_audio_set(true)));

        let pcm: Vec<i16> = (0..1920).map(|i| ((i * 37) % 10000) as i16).collect();
        let pkt = encode_audio_frame(48_000, 2, 42, &pcm, true).unwrap();
        assert!(is_audio_frame(&pkt));
        let (rate, ch, seq, dec) = decode_audio_frame(&pkt).unwrap();
        assert_eq!((rate, ch, seq, dec.len()), (48_000, 2, 42, pcm.len()));

        let raw = encode_audio_frame(48_000, 2, 7, &pcm, false).unwrap();
        let (_, _, seq2, dec2) = decode_audio_frame(&raw).unwrap();
        assert_eq!((seq2, dec2), (7, pcm));
    }
}
