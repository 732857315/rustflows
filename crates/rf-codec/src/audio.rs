//! 纯 Rust 零依赖低延迟音频编解码（每帧独立 IMA-ADPCM 4:1 压缩与静音门限）。
//!
//! 48 kHz 立体声 16-bit PCM 原始码率为 1.536 Mbps，经 IMA-ADPCM 压缩后降至约 392 kbps
//! （每 20 ms 帧 = 960 立体声样本，编码后约 968 字节，远低于 `ChannelKind::Audio` 64 KiB 上限），
//! 且每帧自带左右声道初始预测器与步长索引（无跨帧依赖，丢包不漂移、零算法延迟）。

const INDEX_TABLE: [i8; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

const STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

/// 判断交错 PCM 样本帧是否基本静音（低于给定峰值阈值时跳过网络发送以节省带宽）。
pub fn is_silent(samples: &[i16], peak_threshold: i16) -> bool {
    let thresh = i32::from(peak_threshold).abs();
    samples.iter().all(|&s| i32::from(s).abs() <= thresh)
}

#[derive(Clone, Copy)]
struct ImaState {
    predictor: i32,
    index: i32,
}

impl ImaState {
    fn encode_nibble(&mut self, sample: i16) -> u8 {
        let step = STEP_TABLE[self.index as usize];
        let mut diff = i32::from(sample) - self.predictor;
        let mut nibble = 0u8;
        if diff < 0 {
            nibble = 8;
            diff = -diff;
        }
        let mut delta = step >> 3;
        if diff >= step {
            nibble |= 4;
            diff -= step;
            delta += step;
        }
        let half = step >> 1;
        if diff >= half {
            nibble |= 2;
            diff -= half;
            delta += half;
        }
        let quarter = step >> 2;
        if diff >= quarter {
            nibble |= 1;
            delta += quarter;
        }
        if nibble & 8 != 0 {
            self.predictor = (self.predictor - delta).max(-32768);
        } else {
            self.predictor = (self.predictor + delta).min(32767);
        }
        self.index = (self.index + i32::from(INDEX_TABLE[usize::from(nibble)])).clamp(0, 88);
        nibble
    }

    fn decode_nibble(&mut self, nibble: u8) -> i16 {
        let nibble = nibble & 0x0F;
        let step = STEP_TABLE[self.index as usize];
        let mut delta = step >> 3;
        if nibble & 4 != 0 {
            delta += step;
        }
        if nibble & 2 != 0 {
            delta += step >> 1;
        }
        if nibble & 1 != 0 {
            delta += step >> 2;
        }
        if nibble & 8 != 0 {
            self.predictor = (self.predictor - delta).max(-32768);
        } else {
            self.predictor = (self.predictor + delta).min(32767);
        }
        self.index = (self.index + i32::from(INDEX_TABLE[usize::from(nibble)])).clamp(0, 88);
        self.predictor as i16
    }
}

/// 将单声道或立体声交错 PCM（`i16`）编码为单帧独立的 IMA-ADPCM 字节流。
///
/// 布局：每声道 4 字节头（`predictor: i16 LE`、`index: u8`、`reserved: u8`），
/// 随后为交错打包的 4-bit nibble（低 4 位在前），最多支持 2 声道。
pub fn encode_ima_adpcm(samples: &[i16], channels: u16) -> Vec<u8> {
    let ch = usize::from(channels);
    if !(1..=2).contains(&ch) || samples.len() < ch || !samples.len().is_multiple_of(ch) {
        return Vec::new();
    }
    let frames = samples.len() / ch;
    let remaining_samples = (frames - 1) * ch;
    let mut out = Vec::with_capacity(ch * 4 + remaining_samples.div_ceil(2));
    let mut states = [ImaState {
        predictor: 0,
        index: 0,
    }; 2];
    for c in 0..ch {
        let first = samples[c];
        // 根据首两个样本差值估算初始步长，减小帧首瞬态失真。
        let init_idx = if frames > 1 {
            let d = (i32::from(samples[ch + c]) - i32::from(first)).abs();
            STEP_TABLE
                .iter()
                .position(|&s| s >= d)
                .unwrap_or(STEP_TABLE.len() - 1) as i32
        } else {
            0
        };
        states[c] = ImaState {
            predictor: i32::from(first),
            index: init_idx,
        };
        out.extend_from_slice(&first.to_le_bytes());
        out.push(init_idx as u8);
        out.push(0);
    }
    let mut pending: Option<u8> = None;
    for f in 1..frames {
        for c in 0..ch {
            let nib = states[c].encode_nibble(samples[f * ch + c]);
            match pending.take() {
                None => pending = Some(nib),
                Some(lo) => out.push(lo | (nib << 4)),
            }
        }
    }
    if let Some(lo) = pending {
        out.push(lo);
    }
    out
}

/// 解码由 [`encode_ima_adpcm`] 生成的单帧字节流（`frames` 为每声道样本帧数）。
pub fn decode_ima_adpcm(data: &[u8], channels: u16, frames: usize) -> Option<Vec<i16>> {
    let ch = usize::from(channels);
    if !(1..=2).contains(&ch) || frames == 0 || frames > 16_384 {
        return None;
    }
    let header_len = ch * 4;
    let remaining_samples = (frames - 1) * ch;
    let payload_len = remaining_samples.div_ceil(2);
    if data.len() < header_len + payload_len {
        return None;
    }
    let mut states = [ImaState {
        predictor: 0,
        index: 0,
    }; 2];
    let mut out = Vec::with_capacity(frames * ch);
    for (c, state) in states.iter_mut().enumerate().take(ch) {
        let base = c * 4;
        let pred = i16::from_le_bytes([data[base], data[base + 1]]);
        let idx = i32::from(data[base + 2]).min(88);
        *state = ImaState {
            predictor: i32::from(pred),
            index: idx,
        };
        out.push(pred);
    }
    let body = &data[header_len..header_len + payload_len];
    let mut nibble_pos = 0usize;
    for _ in 1..frames {
        for state in states.iter_mut().take(ch) {
            let byte = body[nibble_pos / 2];
            let nib = if nibble_pos.is_multiple_of(2) {
                byte & 0x0F
            } else {
                byte >> 4
            };
            nibble_pos += 1;
            out.push(state.decode_nibble(nib));
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_sine_roundtrip_and_compression_ratio() {
        let frames = 960usize;
        let mut pcm = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f64 / 48_000.0;
            let l = ((t * 440.0 * std::f64::consts::TAU).sin() * 16_000.0) as i16;
            let r = ((t * 880.0 * std::f64::consts::TAU).sin() * 12_000.0) as i16;
            pcm.push(l);
            pcm.push(r);
        }
        let encoded = encode_ima_adpcm(&pcm, 2);
        assert!(encoded.len() < pcm.len() * 2 / 3);
        let decoded = decode_ima_adpcm(&encoded, 2, frames).unwrap();
        assert_eq!(decoded.len(), pcm.len());
        let mse: f64 = pcm
            .iter()
            .zip(&decoded)
            .map(|(&a, &b)| {
                let d = f64::from(a) - f64::from(b);
                d * d
            })
            .sum::<f64>()
            / pcm.len() as f64;
        let rms_err = mse.sqrt();
        assert!(rms_err < 350.0, "rms_err too high: {rms_err}");
    }

    #[test]
    fn silence_gate_works() {
        assert!(is_silent(&[0, 1, -2, 3, -3], 4));
        assert!(!is_silent(&[0, 0, 120, 0], 16));
    }
}
