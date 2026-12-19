//! 面向 AI / SI 视觉测试与 UI 自动化的确定性截屏裁剪、感知哈希（dHash）与帧差分析。
//!
//! 用于 `screen_capture` 与 `screen_wait`（等待画面变化或稳定），彻底取代脆弱的固定 `sleep`。

use sha2::{Digest, Sha256};

/// 原始 RGBA8888 截屏帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFrame {
    /// 像素宽。
    pub width: u32,
    /// 像素高。
    pub height: u32,
    /// 行主序 RGBA8888 字节（长度 = `width * height * 4`）。
    pub rgba: Vec<u8>,
}

impl CapturedFrame {
    /// 按矩形区域安全裁剪（自动钳位到帧边界）。
    pub fn crop(&self, x: u32, y: u32, w: u32, h: u32) -> Self {
        if self.width == 0 || self.height == 0 || w == 0 || h == 0 {
            return self.clone();
        }
        let x0 = x.min(self.width.saturating_sub(1));
        let y0 = y.min(self.height.saturating_sub(1));
        let cw = w.min(self.width.saturating_sub(x0)).max(1);
        let ch = h.min(self.height.saturating_sub(y0)).max(1);
        let mut out = vec![0u8; (cw as usize) * (ch as usize) * 4];
        for row in 0..ch {
            let src_start = (((y0 + row) as usize) * (self.width as usize) + (x0 as usize)) * 4;
            let dst_start = (row as usize) * (cw as usize) * 4;
            let len = (cw as usize) * 4;
            if src_start + len <= self.rgba.len() {
                out[dst_start..dst_start + len]
                    .copy_from_slice(&self.rgba[src_start..src_start + len]);
            }
        }
        Self {
            width: cw,
            height: ch,
            rgba: out,
        }
    }

    /// 编码为无损 PNG 字节。
    pub fn encode_png(&self) -> Result<Vec<u8>, String> {
        let mut buf = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut buf, self.width, self.height);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc
                .write_header()
                .map_err(|e| format!("PNG 帧头编码失败：{e}"))?;
            writer
                .write_image_data(&self.rgba)
                .map_err(|e| format!("PNG 像素编码失败：{e}"))?;
        }
        Ok(buf)
    }

    /// 计算原始 RGBA 像素的 SHA-256 十六进制指纹。
    pub fn sha256_hex(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.width.to_le_bytes());
        h.update(self.height.to_le_bytes());
        h.update(&self.rgba);
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    /// 计算 64 位感知差异哈希（9×8 灰度降采样相邻像素比较），对 H.264/JPEG 轻度量化噪点鲁棒。
    pub fn dhash_64(&self) -> u64 {
        if self.width == 0 || self.height == 0 || self.rgba.len() < 4 {
            return 0;
        }
        let mut lum = [[0u16; 9]; 8];
        for (ry, row) in lum.iter_mut().enumerate() {
            let sy = ((ry as u64 * u64::from(self.height)) / 8).min(u64::from(self.height - 1)) as u32;
            for (rx, cell) in row.iter_mut().enumerate() {
                let sx = ((rx as u64 * u64::from(self.width)) / 9).min(u64::from(self.width - 1)) as u32;
                let idx = ((sy as usize) * (self.width as usize) + (sx as usize)) * 4;
                if idx + 3 <= self.rgba.len() {
                    let r = u16::from(self.rgba[idx]);
                    let g = u16::from(self.rgba[idx + 1]);
                    let b = u16::from(self.rgba[idx + 2]);
                    *cell = (r * 77 + g * 150 + b * 29) >> 8;
                }
            }
        }
        let mut bits = 0u64;
        let mut shift = 0u32;
        for row in &lum {
            for col in 0..8 {
                if row[col] < row[col + 1] {
                    bits |= 1u64 << shift;
                }
                shift += 1;
            }
        }
        bits
    }
}

/// 两个 64 位感知哈希之间的汉明距离（`0..=64`，越小越相似）。
pub const fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// 计算两帧之间变化像素的比例（`0.0..=1.0`，单通道差值 > `channel_threshold` 视为变化）。
pub fn pixel_diff_ratio(a: &CapturedFrame, b: &CapturedFrame, channel_threshold: u8) -> f64 {
    if a.width != b.width || a.height != b.height || a.rgba.len() != b.rgba.len() {
        return 1.0;
    }
    let total_pixels = (a.width as usize).saturating_mul(a.height as usize);
    if total_pixels == 0 {
        return 0.0;
    }
    // 抽样步长（大图下仍保持毫秒级耗时且精度 > 99.5%）。
    let step = (total_pixels / 16_384).max(1);
    let mut sampled = 0usize;
    let mut changed = 0usize;
    let mut px = 0usize;
    while px < total_pixels {
        let i = px * 4;
        let dr = a.rgba[i].abs_diff(b.rgba[i]);
        let dg = a.rgba[i + 1].abs_diff(b.rgba[i + 1]);
        let db = a.rgba[i + 2].abs_diff(b.rgba[i + 2]);
        if dr > channel_threshold || dg > channel_threshold || db > channel_threshold {
            changed += 1;
        }
        sampled += 1;
        px += step;
    }
    (changed as f64) / (sampled.max(1) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_dhash_and_diff_detect_ui_change() {
        let mut f1 = CapturedFrame {
            width: 32,
            height: 32,
            rgba: vec![20; 32 * 32 * 4],
        };
        for y in 0..32usize {
            for x in 0..32usize {
                let i = (y * 32 + x) * 4;
                f1.rgba[i] = (x * 8) as u8;
                f1.rgba[i + 3] = 255;
            }
        }
        let mut f2 = f1.clone();
        assert_eq!(hamming_distance(f1.dhash_64(), f2.dhash_64()), 0);
        assert!(pixel_diff_ratio(&f1, &f2, 8) < 0.001);

        // 修改右半边颜色模拟弹窗出现。
        for y in 0..32usize {
            for x in 16..32usize {
                let i = (y * 32 + x) * 4;
                f2.rgba[i] = 240;
                f2.rgba[i + 1] = 240;
                f2.rgba[i + 2] = 240;
            }
        }
        assert!(pixel_diff_ratio(&f1, &f2, 8) > 0.45);
        let cropped = f2.crop(16, 0, 16, 16);
        assert_eq!((cropped.width, cropped.height), (16, 16));
        assert!(cropped.encode_png().is_ok());
    }
}
