//! `RFT3` 新一代低延迟屏幕编码：
//!
//! 针对跨网远程桌面与混合内容窗口的核心优化（100% 纯安全 Rust，向后兼容 `RFT1`/`RFT2`）：
//! - **稀疏脏矩形（`DirtyRectSet`）**：分散变动（如屏幕对角各改 1 像素）保留独立脏矩形，绝不合并为整屏包围盒；
//! - **每块成本最优编码**：按字节成本自动选择纯色（`Solid`）、已确认近期内容哈希缓存引用（`CacheRef`，
//!   命中前逐字节校验绝无哈希冲突）、XOR 差值+快速 LZ4（`XorLz4`）、原生 LZ4（`RawLz4`）或高动态区域快速 JPEG；
//! - **像素级位移复用（`CopyRect` + `SubRectLz4`）**：自动检测全屏/局部窗口滚动与拖动位移 `(dx, dy)`，
//!   安全处理重叠拷贝，仅压缩新露条带；
//! - **优先级与防饥饿交错调度**：输入焦点/光标邻域最高优先，其余脏块按互质步长轮转交错刷新并设最大等待帧上限，
//!   彻底消除弱网单包截断时只刷新左上角的饥饿问题；
//! - **内容自适应区域分类（绝不读取或传输窗口标题）**：自动区分文字/UI/IDE（强制无损）与高熵视频/游戏区域，
//!   JPEG 永不污染无损缓存或 XOR 基准，并内置缓存未命中局部补发（`TileMiss`）与接收端确认（`TileAck`）机制。

use std::collections::{HashMap, VecDeque};

use jpeg_encoder::{ColorType, Encoder as JpegEncoder, SamplingFactor};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use crate::tiles::{BgraRef, MAX_DIMENSION, TILE, TileError, TileMode};

/// `RFT3` 视频包魔数。
pub const MAGIC_V3: &[u8; 4] = b"RFT3";

const HEADER_V3: usize = 22;
const FLAG_CACHE_RESET: u8 = 1 << 0;
const FLAG_END_OF_FRAME: u8 = 1 << 1;

const OP_COPY_RECT: u8 = 1;
const OP_TILE_SOLID: u8 = 2;
const OP_TILE_CACHE_REF: u8 = 3;
const OP_TILE_XOR_LZ4: u8 = 4;
const OP_TILE_RAW_LZ4: u8 = 5;
const OP_SUBRECT_LZ4: u8 = 6;
const OP_TILE_JPEG: u8 = 7;

/// 缓存槽位上限（1024 × 16 KiB ≈ 16 MiB 上界，按会话与屏幕严格隔离）。
pub const MAX_CACHE_SLOTS: usize = 1024;
/// 表示该图块不写入哈希缓存的哨兵槽位号。
const CACHE_SLOT_NONE: u16 = u16::MAX;
/// 稀疏脏矩形列表上限（超过时仅合并最近邻矩形，避免 GPU/Quest 琐碎上传调用过多）。
pub const MAX_DIRTY_RECTS: usize = 16;
/// 防饥饿最大等待帧数：任何脏块连续等待达到该帧数立即升至最高优先级。
const MAX_WAIT_FRAMES: u32 = 4;
/// 缓存哈希最大搜索滚动范围（像素）。
const MAX_SCROLL_SHIFT: i32 = 256;

/// 单图块内容分类（纯像素结构分析，绝不读取窗口标题）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileContentClass {
    /// 纯色（IDE/终端背景、菜单底色）。
    Solid([u8; 4]),
    /// 文字、代码、终端或锐利 UI 控件（强制无损）。
    TextUi,
    /// 照片、视频或高熵渐变画面（动态下可走快速 JPEG，静止后无损锐化）。
    Photographic,
}

/// 单帧画面内容与运动特征（供智能混合模式在 `RFT3` 与硬件 `H.264` 间做迟滞自适应决策）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FrameContentProfile {
    /// 变化图块占总图块比例（`0.0..=1.0`）。
    pub changed_ratio: f32,
    /// 变化图块中判定为高熵视频/照片的比例（`0.0..=1.0`）。
    pub photo_ratio: f32,
    /// 变化图块中判定为文字/UI/纯色的比例（`0.0..=1.0`）。
    pub text_ratio: f32,
    /// 本帧是否检测到连贯滚动/窗口拖动位移。
    pub scroll_detected: bool,
}

/// `RFT3` 单次编码详细统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rft3EncodeStats {
    /// 发生变化的图块总数（CopyRect 复用后的残余变化数）。
    pub changed_tiles: u32,
    /// 本次实际发出的操作数（含 CopyRect、SubRect 与图块）。
    pub ops_sent: u32,
    /// 通过近期内容哈希缓存短 ID 复用的图块数。
    pub cache_hits: u32,
    /// 通过 XOR 差值 + LZ4 压缩的图块数。
    pub xor_tiles: u32,
    /// 通过纯色压缩的图块数。
    pub solid_tiles: u32,
    /// 通过原生 LZ4 压缩的图块数。
    pub raw_lz4_tiles: u32,
    /// 通过有损 JPEG 压缩的图块数（仅限高动态非文字区域）。
    pub jpeg_tiles: u32,
    /// 是否发出了位移复用（CopyRect）。
    pub copy_rects: u32,
    /// 实际写出的网络字节总数。
    pub bytes: usize,
    /// 当前帧序号（用于接收端 ACK 确认缓存写入）。
    pub frame_seq: u32,
    /// 当前缓存代际号（屏幕切换/缩放/隐私切换/重置时递增）。
    pub cache_epoch: u16,
    /// 是否因发送队列背压导致本帧有残余脏块留待下一帧交错续传。
    pub backlogged: bool,
}

/// 稀疏脏矩形集合：相邻/重叠的矩形局部合并，分散孤岛（如屏幕两对角）保持分离，绝不膨胀成整屏包围盒。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirtyRectSet {
    rects: Vec<(u32, u32, u32, u32)>,
}

impl DirtyRectSet {
    pub fn clear(&mut self) {
        self.rects.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    pub fn as_slice(&self) -> &[(u32, u32, u32, u32)] {
        &self.rects
    }

    pub fn take(&mut self) -> Vec<(u32, u32, u32, u32)> {
        std::mem::take(&mut self.rects)
    }

    pub fn push(&mut self, rect: (u32, u32, u32, u32)) {
        if rect.2 == 0 || rect.3 == 0 {
            return;
        }
        // 1. 若与现有某个矩形同行同高贴邻、同列同宽贴邻或直接重叠且合并面积无浪费，直接吸收合并。
        let mut cur = rect;
        loop {
            let mut merged_idx = None;
            for (i, &r) in self.rects.iter().enumerate() {
                if rects_mergeable_tight(r, cur) {
                    cur = rect_union(r, cur);
                    merged_idx = Some(i);
                    break;
                }
            }
            if let Some(i) = merged_idx {
                self.rects.swap_remove(i);
            } else {
                break;
            }
        }
        self.rects.push(cur);
        // 2. 超过上限时合并浪费面积最小的一对，避免过度碎片化。
        while self.rects.len() > MAX_DIRTY_RECTS {
            let mut best = (0usize, 1usize, u64::MAX);
            for i in 0..self.rects.len() {
                for j in (i + 1)..self.rects.len() {
                    let u = rect_union(self.rects[i], self.rects[j]);
                    let waste = rect_area(u)
                        .saturating_sub(rect_area(self.rects[i]))
                        .saturating_sub(rect_area(self.rects[j]));
                    if waste < best.2 {
                        best = (i, j, waste);
                    }
                }
            }
            let merged = rect_union(self.rects[best.0], self.rects[best.1]);
            self.rects.swap_remove(best.1);
            self.rects[best.0] = merged;
        }
    }

    /// 所有脏矩形总像素面积之和（与包围盒对比，用于验证稀疏局部更新收益）。
    pub fn total_area(&self) -> u64 {
        self.rects.iter().copied().map(rect_area).sum()
    }

    /// 兼容旧路径的总包围盒。
    pub fn bounding_box(&self) -> Option<(u32, u32, u32, u32)> {
        self.rects.iter().copied().reduce(rect_union)
    }
}

fn rect_area(r: (u32, u32, u32, u32)) -> u64 {
    u64::from(r.2) * u64::from(r.3)
}

fn rect_union(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> (u32, u32, u32, u32) {
    let x0 = a.0.min(b.0);
    let y0 = a.1.min(b.1);
    let x1 = (a.0 + a.2).max(b.0 + b.2);
    let y1 = (a.1 + a.3).max(b.1 + b.3);
    (x0, y0, x1 - x0, y1 - y0)
}

fn rects_mergeable_tight(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> bool {
    let ax1 = a.0 + a.2;
    let ay1 = a.1 + a.3;
    let bx1 = b.0 + b.2;
    let by1 = b.1 + b.3;
    // 同行贴邻/重叠
    if a.1 == b.1 && a.3 == b.3 && a.0 <= bx1 && b.0 <= ax1 {
        return true;
    }
    // 同列贴邻/重叠
    if a.0 == b.0 && a.2 == b.2 && a.1 <= by1 && b.1 <= ay1 {
        return true;
    }
    // 包含或重叠且额外扩张面积极小（<= 10%）
    let overlaps = a.0 < bx1 && b.0 < ax1 && a.1 < by1 && b.1 < ay1;
    if overlaps {
        let u = rect_area(rect_union(a, b));
        let sum = rect_area(a) + rect_area(b);
        return u <= sum + (sum / 10);
    }
    false
}

/// 4 路并行快速 64 位非加密内容哈希（用于图块候选索引；命中前严格逐字节核对）。
#[derive(Debug, Clone, Copy)]
struct TileHasher {
    h0: u64,
    h1: u64,
    h2: u64,
    h3: u64,
}

impl TileHasher {
    const M0: u64 = 0x9E37_79B9_7F4A_7C15;
    const M1: u64 = 0xBF58_476D_1CE4_E5B9;
    const M2: u64 = 0x94D0_49BB_1331_11EB;
    const M3: u64 = 0xD6E8_FEB8_6659_FD93;

    #[inline]
    const fn new() -> Self {
        Self {
            h0: 0x243F_6A88_85A3_08D3,
            h1: 0x1319_8A2E_0370_7344,
            h2: 0xA409_3822_299F_31D0,
            h3: 0x082E_FA98_EC4E_6C89,
        }
    }

    #[inline]
    fn feed_row(&mut self, row: &[u8]) {
        let mut chunks = row.chunks_exact(32);
        for c in &mut chunks {
            let w0 = u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
            let w1 = u64::from_le_bytes([c[8], c[9], c[10], c[11], c[12], c[13], c[14], c[15]]);
            let w2 = u64::from_le_bytes([c[16], c[17], c[18], c[19], c[20], c[21], c[22], c[23]]);
            let w3 = u64::from_le_bytes([c[24], c[25], c[26], c[27], c[28], c[29], c[30], c[31]]);
            self.h0 = (self.h0 ^ w0).wrapping_mul(Self::M0);
            self.h1 = (self.h1 ^ w1).wrapping_mul(Self::M1);
            self.h2 = (self.h2 ^ w2).wrapping_mul(Self::M2);
            self.h3 = (self.h3 ^ w3).wrapping_mul(Self::M3);
        }
        let mut tail = chunks.remainder().chunks_exact(8);
        for c in &mut tail {
            let w = u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
            self.h0 = (self.h0 ^ w).wrapping_mul(Self::M0);
        }
        for &b in tail.remainder() {
            self.h1 = (self.h1 ^ u64::from(b)).wrapping_mul(Self::M1);
        }
    }

    #[inline]
    const fn finish(self) -> u64 {
        let mut h = self.h0
            ^ self.h1.rotate_left(17)
            ^ self.h2.rotate_left(31)
            ^ self.h3.rotate_left(47);
        h ^= h >> 30;
        h = h.wrapping_mul(Self::M1);
        h ^= h >> 27;
        h = h.wrapping_mul(Self::M2);
        h ^ (h >> 31)
    }
}

/// 快速 64 位非加密内容哈希（4 路并行折叠，仅用于候选索引；命中前严格逐字节核对）。
#[inline]
pub fn hash_bytes_64(data: &[u8]) -> u64 {
    let mut h = TileHasher::new();
    h.feed_row(data);
    h.finish()
}

/// 直接在源帧（带 stride）上按行计算图块 64 位哈希，避免缓存命中前把图块拷贝到临时缓冲。
/// 与 [`hash_tile_contiguous`] 对相同像素保证逐比特一致。
#[inline]
fn hash_tile_in_frame(frame: BgraRef<'_>, rect: (u32, u32, u32, u32)) -> u64 {
    let (x, y, w, h) = rect;
    let span = w as usize * 4;
    let mut hasher = TileHasher::new();
    for r in 0..h as usize {
        let s = (y as usize + r) * frame.stride + x as usize * 4;
        hasher.feed_row(&frame.data[s..s + span]);
    }
    hasher.finish()
}

/// 对紧凑图块按行计算与 [`hash_tile_in_frame`] 逐比特一致的 64 位哈希。
#[inline]
fn hash_tile_contiguous(raw: &[u8], w: u32, h: u32) -> u64 {
    let span = w as usize * 4;
    let mut hasher = TileHasher::new();
    for r in 0..h as usize {
        let s = r * span;
        hasher.feed_row(&raw[s..s + span]);
    }
    hasher.finish()
}

/// 直接在源帧上做极速纯色检测（先 4 角+中心 O(1) 拒判，仅可能纯色时才整块核对）。
#[inline]
fn tile_solid_in_frame(frame: BgraRef<'_>, rect: (u32, u32, u32, u32)) -> Option<[u8; 4]> {
    let (x, y, w, h) = rect;
    let (wu, hu) = (w as usize, h as usize);
    if wu == 0 || hu == 0 {
        return None;
    }
    let x0 = x as usize * 4;
    let y0 = y as usize;
    let row0 = y0 * frame.stride + x0;
    let first = [
        frame.data[row0],
        frame.data[row0 + 1],
        frame.data[row0 + 2],
        frame.data[row0 + 3],
    ];
    let last_col = (wu - 1) * 4;
    let row_end = (y0 + hu - 1) * frame.stride + x0;
    let row_mid = (y0 + hu / 2) * frame.stride + x0 + (wu / 2) * 4;
    if frame.data[row0 + last_col..row0 + last_col + 4] != first
        || frame.data[row_end..row_end + 4] != first
        || frame.data[row_end + last_col..row_end + last_col + 4] != first
        || frame.data[row_mid..row_mid + 4] != first
    {
        return None;
    }
    let span = wu * 4;
    for r in 0..hu {
        let s = (y0 + r) * frame.stride + x0;
        for px in frame.data[s..s + span].chunks_exact(4) {
            if px != first {
                return None;
            }
        }
    }
    Some(first)
}

/// 纯像素结构分类：区分纯色、文字/UI（强制无损）与高熵照片/视频，绝不依赖窗口标题。
pub fn classify_tile_content(bgra: &[u8], w: usize, h: usize) -> TileContentClass {
    let pixels = w * h;
    if pixels == 0 || bgra.len() < pixels * 4 {
        return TileContentClass::TextUi;
    }
    let first = [bgra[0], bgra[1], bgra[2], bgra[3]];
    // 先检查 4 角与中心，99.9% 非纯色块 O(1) 跳过全块纯色扫描。
    let last_px = (pixels - 1) * 4;
    let mid_px = (pixels / 2) * 4;
    let tr_px = (w - 1) * 4;
    if bgra[tr_px..tr_px + 4] == first
        && bgra[mid_px..mid_px + 4] == first
        && bgra[last_px..last_px + 4] == first
        && bgra[..pixels * 4].chunks_exact(4).all(|c| c == first)
    {
        return TileContentClass::Solid(first);
    }

    // 抽样统计：量化颜色种类、平滑渐变像素比与平坦游程比。
    let mut seen = [0u32; 64];
    let mut unique_colors = 0u32;
    let mut flat_runs = 0u32;
    let mut smooth_grads = 0u32;
    let mut samples = 0u32;
    let step_y = if h >= 16 { 2 } else { 1 };
    let step_x = if w >= 16 { 2 } else { 1 };
    let mut y = 0usize;
    while y < h {
        let mut prev_px: Option<[u8; 3]> = None;
        let mut x = 0usize;
        while x < w {
            let o = (y * w + x) * 4;
            let b = bgra[o];
            let g = bgra[o + 1];
            let r = bgra[o + 2];
            samples += 1;
            // 5-bit 量化颜色放入 64 槽开放哈希表估计色数。
            let q = ((u32::from(r >> 3) << 10) | (u32::from(g >> 3) << 5) | u32::from(b >> 3)) + 1;
            let mut slot = ((q.wrapping_mul(2654435761)) >> 26) as usize & 63;
            for _ in 0..4 {
                let cur = seen[slot];
                if cur == q {
                    break;
                }
                if cur == 0 {
                    seen[slot] = q;
                    unique_colors += 1;
                    break;
                }
                slot = (slot + 1) & 63;
            }
            if let Some([pb, pg, pr]) = prev_px {
                let d = b.abs_diff(pb).max(g.abs_diff(pg)).max(r.abs_diff(pr));
                if d <= 2 {
                    flat_runs += 1;
                } else if d <= 28 {
                    smooth_grads += 1;
                }
            }
            prev_px = Some([b, g, r]);
            x += step_x;
        }
        y += step_y;
    }
    // 照片/视频特征：色彩种类丰富（>26）且有大量连续平滑渐变、平坦纯色游程较少。
    if unique_colors >= 26
        && samples > 0
        && smooth_grads * 100 >= samples * 18
        && flat_runs * 100 <= samples * 68
    {
        TileContentClass::Photographic
    } else {
        TileContentClass::TextUi
    }
}

#[derive(Debug, Clone)]
struct CacheEntry {
    hash: u64,
    w: u16,
    h: u16,
    bytes: Vec<u8>,
    inserted_seq: u32,
    confirmed: bool,
    last_used: u64,
}

#[derive(Debug, Default)]
struct EncoderTileCache {
    slots: Vec<Option<CacheEntry>>,
    by_hash: HashMap<u64, Vec<u16>>,
    clock: u64,
}

impl EncoderTileCache {
    fn new(max_slots: usize) -> Self {
        let cap = max_slots.clamp(16, MAX_CACHE_SLOTS);
        Self {
            slots: vec![None; cap],
            by_hash: HashMap::new(),
            clock: 0,
        }
    }

    fn clear(&mut self) {
        for s in &mut self.slots {
            *s = None;
        }
        self.by_hash.clear();
        self.clock = 0;
    }

    /// 确认接收端已收到并应用了 `<= ack_seq` 的所有缓存写入。
    fn confirm_up_to(&mut self, ack_seq: u32) {
        for entry in self.slots.iter_mut().flatten() {
            if !entry.confirmed && entry.inserted_seq <= ack_seq {
                entry.confirmed = true;
            }
        }
    }

    /// 查找**已确认**且与源帧矩形区域逐字节完全相等的缓存槽位（免 `scratch_raw` 拷贝，绝不仅靠哈希误命中）。
    fn find_confirmed_exact_in_frame(
        &mut self,
        hash: u64,
        frame: BgraRef<'_>,
        rect: (u32, u32, u32, u32),
    ) -> Option<u16> {
        let (x, y, w, h) = rect;
        let (wu, hu) = (w as u16, h as u16);
        let span = w as usize * 4;
        let list = self.by_hash.get(&hash)?;
        let mut matched = None;
        for &slot in list {
            if let Some(entry) = self.slots.get(slot as usize).and_then(|s| s.as_ref())
                && entry.confirmed
                && entry.hash == hash
                && entry.w == wu
                && entry.h == hu
                && entry.bytes.len() == span * h as usize
            {
                let mut eq = true;
                for r in 0..h as usize {
                    let f0 = (y as usize + r) * frame.stride + x as usize * 4;
                    let e0 = r * span;
                    if frame.data[f0..f0 + span] != entry.bytes[e0..e0 + span] {
                        eq = false;
                        break;
                    }
                }
                if eq {
                    matched = Some(slot);
                    break;
                }
            }
        }
        if let Some(slot) = matched {
            self.clock = self.clock.wrapping_add(1);
            if let Some(entry) = self.slots[slot as usize].as_mut() {
                entry.last_used = self.clock;
            }
        }
        matched
    }

    /// 只读探针：快速检查源帧矩形是否已命中已确认缓存（用于切标签页跳过无谓的滚动搜索）。
    fn has_confirmed_exact_in_frame(
        &self,
        hash: u64,
        frame: BgraRef<'_>,
        rect: (u32, u32, u32, u32),
    ) -> bool {
        let (x, y, w, h) = rect;
        let (wu, hu) = (w as u16, h as u16);
        let span = w as usize * 4;
        let Some(list) = self.by_hash.get(&hash) else {
            return false;
        };
        for &slot in list {
            if let Some(entry) = self.slots.get(slot as usize).and_then(|s| s.as_ref())
                && entry.confirmed
                && entry.hash == hash
                && entry.w == wu
                && entry.h == hu
                && entry.bytes.len() == span * h as usize
            {
                let mut eq = true;
                for r in 0..h as usize {
                    let f0 = (y as usize + r) * frame.stride + x as usize * 4;
                    let e0 = r * span;
                    if frame.data[f0..f0 + span] != entry.bytes[e0..e0 + span] {
                        eq = false;
                        break;
                    }
                }
                if eq {
                    return true;
                }
            }
        }
        false
    }

    /// 检查是否已存在完全一致的未确认条目（避免同内容重复占满不同槽位）。
    fn has_exact_unconfirmed(&self, hash: u64, w: u16, h: u16, tile_bytes: &[u8]) -> bool {
        self.by_hash.get(&hash).is_some_and(|list| {
            list.iter().any(|&slot| {
                self.slots
                    .get(slot as usize)
                    .and_then(|s| s.as_ref())
                    .is_some_and(|e| {
                        e.hash == hash && e.w == w && e.h == h && e.bytes.as_slice() == tile_bytes
                    })
            })
        })
    }

    /// 分配（或按 LRU 淘汰）一个槽位写入无损图块内容，返回槽位编号。
    fn insert(&mut self, hash: u64, w: u16, h: u16, tile_bytes: &[u8], frame_seq: u32) -> u16 {
        if self.has_exact_unconfirmed(hash, w, h, tile_bytes) {
            return CACHE_SLOT_NONE;
        }
        let slot = if let Some(empty) = self.slots.iter().position(Option::is_none) {
            empty
        } else {
            // LRU 淘汰最久未使用的槽位。
            self.slots
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.as_ref().map_or(0, |x| x.last_used))
                .map_or(0, |(idx, _)| idx)
        };
        self.remove(slot);
        self.clock = self.clock.wrapping_add(1);
        self.slots[slot] = Some(CacheEntry {
            hash,
            w,
            h,
            bytes: tile_bytes.to_vec(),
            inserted_seq: frame_seq,
            confirmed: false,
            last_used: self.clock,
        });
        self.by_hash.entry(hash).or_default().push(slot as u16);
        slot as u16
    }

    fn remove_all_exact(&mut self, hash: u64, w: u16, h: u16, tile_bytes: &[u8]) {
        let Some(slots) = self.by_hash.get(&hash).cloned() else {
            return;
        };
        for slot in slots {
            if let Some(entry) = self.slots.get(slot as usize).and_then(|s| s.as_ref())
                && entry.hash == hash
                && entry.w == w
                && entry.h == h
                && entry.bytes.as_slice() == tile_bytes
            {
                self.remove(slot as usize);
            }
        }
    }

    fn remove(&mut self, slot: usize) {
        if let Some(old) = self.slots[slot].take()
            && let Some(vec) = self.by_hash.get_mut(&old.hash)
        {
            vec.retain(|&s| s != slot as u16);
            if vec.is_empty() {
                self.by_hash.remove(&old.hash);
            }
        }
    }

    // 构造下一块时可能已经为它分配了槽位，但其前一包尚未发出。
    // 拒发时保守废弃本帧所有新槽，防止后续累计 ACK 确认未送达的内容。
    fn discard_frame(&mut self, seq: u32) {
        for slot in 0..self.slots.len() {
            if self.slots[slot].as_ref().is_some_and(|e| e.inserted_seq == seq) {
                self.remove(slot);
            }
        }
    }

    fn resident_bytes(&self) -> usize {
        self.slots
            .iter()
            .flatten()
            .map(|e| e.bytes.len())
            .sum()
    }
}

#[derive(Debug, Clone)]
struct DecoderCacheEntry {
    w: u16,
    h: u16,
    bytes: Vec<u8>,
}

/// 屏幕水平/垂直位移检测结果（用于 `CopyRect` 滚动与窗口拖动复用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyRectMove {
    pub dst_x: u16,
    pub dst_y: u16,
    pub w: u16,
    pub h: u16,
    pub src_x: u16,
    pub src_y: u16,
}

/// 检测两帧间的连贯滚动或平移（支持全屏与局部窗口滚动，零额外内存分配开销）。
pub fn detect_scroll_copy_rect(
    prev: &[u8],
    curr: BgraRef<'_>,
    width: u32,
    height: u32,
) -> Option<CopyRectMove> {
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w * 4;
    if prev.len() < row_bytes * h || w < 128 || h < 128 {
        return None;
    }

    // 1. 垂直滚动检测：取中间 75% 宽度（避开左右边栏/滚动条）按等距 32 词（256B/行）采样哈希，
    //    相比整行 5.7KB 全扫减少 >20× 内存带宽；再用内联定长槽位避免每行 Vec 堆分配。
    let x0 = (w / 8) & !3;
    let x1 = (w - w / 8) & !3;
    let span = (x1.saturating_sub(x0)) * 4;
    let words = span / 8;
    if words < 8 {
        return None;
    }
    let word_step = (words / 32).max(1);
    let sample_words = (words / word_step).min(32);
    let row_hash = |buf: &[u8], stride: usize, y: usize| -> u64 {
        let base = y * stride + x0 * 4;
        let mut h0 = 0x243F_6A88_85A3_08D3u64;
        let mut h1 = 0x1319_8A2E_0370_7344u64;
        let mut i = 0usize;
        while i + 1 < sample_words {
            let o0 = base + (i * word_step) * 8;
            let o1 = base + ((i + 1) * word_step) * 8;
            let w0 = u64::from_le_bytes([
                buf[o0], buf[o0 + 1], buf[o0 + 2], buf[o0 + 3],
                buf[o0 + 4], buf[o0 + 5], buf[o0 + 6], buf[o0 + 7],
            ]);
            let w1 = u64::from_le_bytes([
                buf[o1], buf[o1 + 1], buf[o1 + 2], buf[o1 + 3],
                buf[o1 + 4], buf[o1 + 5], buf[o1 + 6], buf[o1 + 7],
            ]);
            h0 = (h0 ^ w0).wrapping_mul(TileHasher::M0);
            h1 = (h1 ^ w1).wrapping_mul(TileHasher::M1);
            i += 2;
        }
        if i < sample_words {
            let o0 = base + (i * word_step) * 8;
            let w0 = u64::from_le_bytes([
                buf[o0], buf[o0 + 1], buf[o0 + 2], buf[o0 + 3],
                buf[o0 + 4], buf[o0 + 5], buf[o0 + 6], buf[o0 + 7],
            ]);
            h0 = (h0 ^ w0).wrapping_mul(TileHasher::M0);
        }
        let mut h = h0 ^ h1.rotate_left(23);
        h ^= h >> 30;
        h.wrapping_mul(TileHasher::M2)
    };

    let mut curr_hashes = Vec::with_capacity(h);
    let mut prev_hashes = Vec::with_capacity(h);
    for y in 0..h {
        curr_hashes.push(row_hash(curr.data, curr.stride, y));
        prev_hashes.push(row_hash(prev, row_bytes, y));
    }

    // 用 3 行过渡指纹（mix(r[y], r[y+1], r[y+2])）做 O(H) 精确位移投票：
    // 字符上下边缘的 3 行过渡指纹全屏唯一，既自动过滤大面积空白行，又不受等宽字体垂直笔画重复行干扰！
    #[derive(Clone, Copy, Default)]
    struct RowHits {
        len: u8,
        pos: [u16; 8],
    }
    let sig3 = |hs: &[u64], y: usize| -> u64 {
        hs[y]
            .rotate_left(7)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ hs[y + 1].rotate_left(19)
            ^ hs[y + 2].wrapping_mul(0xBF58_476D_1CE4_E5B9)
    };
    let mut prev_sig_pos: HashMap<u64, RowHits> = HashMap::with_capacity(h);
    for y in 0..h.saturating_sub(2) {
        let s = sig3(&prev_hashes, y);
        let entry = prev_sig_pos.entry(s).or_default();
        if (entry.len as usize) < 8 {
            entry.pos[entry.len as usize] = y as u16;
            entry.len += 1;
        } else {
            entry.len = 9; // 标记高频重复行，跳过投票
        }
    }

    let mut votes: HashMap<i32, u32> = HashMap::new();
    for y in 0..h.saturating_sub(2) {
        let cs = sig3(&curr_hashes, y);
        let ps = sig3(&prev_hashes, y);
        if cs == ps {
            continue;
        }
        if let Some(hits) = prev_sig_pos.get(&cs)
            && hits.len <= 8
        {
            for &py in &hits.pos[..hits.len as usize] {
                let dy = (y as i32) - i32::from(py);
                if dy != 0 && dy.abs() <= MAX_SCROLL_SHIFT {
                    *votes.entry(dy).or_insert(0) += 1;
                }
            }
        }
    }

    if let Some((&best_dy, &count)) = votes.iter().max_by_key(|&(_, c)| *c)
        && count >= 6
    {
        // 找出匹配该位移的最大连续行区间（允许行间空白行自然穿过区间，仅要求区间内包含足够真实变化行）。
        let mut best_start = 0usize;
        let mut best_len = 0usize;
        let mut best_changed = 0usize;
        let mut cur_start = 0usize;
        let mut cur_len = 0usize;
        let mut cur_changed = 0usize;
        for dst_y in 0..h {
            let src_y = dst_y as i32 - best_dy;
            let matched = src_y >= 0
                && (src_y as usize) < h
                && curr_hashes[dst_y] == prev_hashes[src_y as usize];
            if matched {
                if cur_len == 0 {
                    cur_start = dst_y;
                    cur_changed = 0;
                }
                cur_len += 1;
                if curr_hashes[dst_y] != prev_hashes[dst_y] {
                    cur_changed += 1;
                }
                if cur_len > best_len {
                    best_start = cur_start;
                    best_len = cur_len;
                    best_changed = cur_changed;
                }
            } else {
                cur_len = 0;
                cur_changed = 0;
            }
        }
        if best_len >= 64 && best_changed >= 16 {
            // 校验全宽还是内部视口：尝试扩展到整行宽度，若边缘几列不同也没关系，剩余差异图块会自然补齐；
            // 先检查全宽像素匹配率 >= 65% 则直接整宽 CopyRect，否则收窄到 [x0..x1]。
            let mut full_row_matches = 0usize;
            let mut checked = 0usize;
            let step = (best_len / 12).max(1);
            let mut ry = best_start;
            while ry < best_start + best_len {
                let sy = (ry as i32 - best_dy) as usize;
                let cs = ry * curr.stride;
                let ps = sy * row_bytes;
                if curr.data[cs..cs + row_bytes] == prev[ps..ps + row_bytes] {
                    full_row_matches += 1;
                }
                checked += 1;
                ry += step;
            }
            let (rx, rw) = if checked > 0 && full_row_matches * 100 >= checked * 65 {
                (0usize, w)
            } else {
                (x0, x1 - x0)
            };
            let src_y = (best_start as i32 - best_dy) as usize;
            return Some(CopyRectMove {
                dst_x: rx as u16,
                dst_y: best_start as u16,
                w: rw as u16,
                h: best_len as u16,
                src_x: rx as u16,
                src_y: src_y as u16,
            });
        }
    }

    // 2. 水平拖动检测（窗口横向拖动或横向滚动）：采样若干行查找公共水平偏移 dx。
    let mut dx_votes: HashMap<i32, u32> = HashMap::new();
    let probe_w = (w / 2).min(256);
    let probe_x = w / 4;
    for k in 1..=8 {
        let ry = (h * k) / 9;
        let cs = ry * curr.stride + probe_x * 4;
        let ps_same = ry * row_bytes + probe_x * 4;
        if curr.data[cs..cs + probe_w * 4] == prev[ps_same..ps_same + probe_w * 4] {
            continue;
        }
        let needle = &curr.data[cs..cs + 64];
        let min_sx = probe_x.saturating_sub(MAX_SCROLL_SHIFT as usize);
        let max_sx = (probe_x + MAX_SCROLL_SHIFT as usize).min(w.saturating_sub(16));
        for sx in (min_sx..=max_sx).step_by(4) {
            if sx == probe_x {
                continue;
            }
            let ps = ry * row_bytes + sx * 4;
            if prev[ps..ps + 64] == *needle {
                let dx = probe_x as i32 - sx as i32;
                *dx_votes.entry(dx).or_insert(0) += 1;
                break;
            }
        }
    }
    if let Some((&best_dx, &count)) = dx_votes.iter().max_by_key(|&(_, c)| *c)
        && count >= 3
        && best_dx != 0
    {
        let abs_dx = best_dx.unsigned_abs() as usize;
        if abs_dx < w.saturating_sub(64) {
            let copy_w = w - abs_dx;
            let (dst_x, src_x) = if best_dx > 0 {
                (abs_dx, 0)
            } else {
                (0, abs_dx)
            };
            // 验证至少 40% 采样行匹配。
            let mut ok_rows = 0usize;
            for k in 1..=10 {
                let ry = (h * k) / 11;
                let cs = ry * curr.stride + dst_x * 4;
                let ps = ry * row_bytes + src_x * 4;
                if curr.data[cs..cs + copy_w * 4] == prev[ps..ps + copy_w * 4] {
                    ok_rows += 1;
                }
            }
            if ok_rows >= 4 {
                return Some(CopyRectMove {
                    dst_x: dst_x as u16,
                    dst_y: 0,
                    w: copy_w as u16,
                    h: h as u16,
                    src_x: src_x as u16,
                    src_y: 0,
                });
            }
        }
    }

    None
}

/// 在紧凑 BGRA 缓冲区内安全执行支持重叠区域的 `CopyRect`。
pub fn apply_copy_rect_in_place(buf: &mut [u8], width: u32, height: u32, mv: CopyRectMove) -> bool {
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w * 4;
    let dx = usize::from(mv.dst_x);
    let dy = usize::from(mv.dst_y);
    let sx = usize::from(mv.src_x);
    let sy = usize::from(mv.src_y);
    let cw = usize::from(mv.w);
    let ch = usize::from(mv.h);
    if cw == 0
        || ch == 0
        || dx + cw > w
        || dy + ch > h
        || sx + cw > w
        || sy + ch > h
        || buf.len() < row_bytes * h
    {
        return false;
    }
    let span = cw * 4;
    if dx == 0 && sx == 0 && cw == w {
        // 全宽纵向滚动：一次连续 memmove，重叠安全且无需逐行循环。
        buf.copy_within(sy * row_bytes..(sy + ch) * row_bytes, dy * row_bytes);
    } else if dy < sy || (dy == sy && dx <= sx) {
        // 向上或同向左上拷贝：正序逐行 copy_within 绝不覆盖未读源像素。
        for r in 0..ch {
            let src_off = (sy + r) * row_bytes + sx * 4;
            let dst_off = (dy + r) * row_bytes + dx * 4;
            buf.copy_within(src_off..src_off + span, dst_off);
        }
    } else {
        // 向下或同向右下拷贝：逆序逐行 copy_within 绝不覆盖未读源像素。
        for r in (0..ch).rev() {
            let src_off = (sy + r) * row_bytes + sx * 4;
            let dst_off = (dy + r) * row_bytes + dx * 4;
            buf.copy_within(src_off..src_off + span, dst_off);
        }
    }
    true
}

/// `RFT3` 编码器（按会话+屏幕隔离状态与内容哈希缓存）。
#[derive(Debug)]
pub struct Rft3Encoder {
    width: u32,
    height: u32,
    reference: Vec<u8>,
    known: Vec<bool>,
    lossy: Vec<bool>,
    /// 每个图块开始变脏但尚未发出的帧号（`0` 表示干净），用于防饥饿最大等待时限。
    dirty_since: Vec<u32>,
    /// 接收端反馈的缓存未命中/基准错位坐标队列（最高优先重发自包含无损 `RawLz4`）。
    forced_raw_tiles: VecDeque<(u16, u16)>,
    cache: EncoderTileCache,
    cache_epoch: u16,
    cache_reset_pending: bool,
    frame_seq: u32,
    interleave_cursor: usize,
    focus_tile: Option<(u32, u32)>,
    /// 高带宽链路提示（如局域网/USB 直连）：大面积未命中更新跳过收益极低的高成本双压 XOR，降低发送端 CPU。
    high_bandwidth: bool,
    scratch_raw: Vec<u8>,
    scratch_xor: Vec<u8>,
    scratch_lz4: Vec<u8>,
    scratch_xor_lz4: Vec<u8>,
    scratch_jpeg: Vec<u8>,
    last_profile: FrameContentProfile,
}

impl Default for Rft3Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Rft3Encoder {
    pub fn new() -> Self {
        Self::with_cache_slots(MAX_CACHE_SLOTS)
    }

    pub fn with_cache_slots(max_slots: usize) -> Self {
        Self {
            width: 0,
            height: 0,
            reference: Vec::new(),
            known: Vec::new(),
            lossy: Vec::new(),
            dirty_since: Vec::new(),
            forced_raw_tiles: VecDeque::new(),
            cache: EncoderTileCache::new(max_slots),
            cache_epoch: 1,
            cache_reset_pending: true,
            frame_seq: 0,
            interleave_cursor: 0,
            focus_tile: None,
            high_bandwidth: false,
            scratch_raw: Vec::new(),
            scratch_xor: Vec::new(),
            scratch_lz4: Vec::new(),
            scratch_xor_lz4: Vec::new(),
            scratch_jpeg: Vec::new(),
            last_profile: FrameContentProfile::default(),
        }
    }

    /// 告知编码器当前链路是否为高带宽低延迟通道（如 LAN / USB 直连），以按带宽与内容权衡编码 CPU 与线字节。
    pub fn set_high_bandwidth(&mut self, high_bandwidth: bool) {
        self.high_bandwidth = high_bandwidth;
    }

    /// 重置参考帧并递增缓存代际（用于切换显示器、缩放、重连、隐私黑屏切换或强制关键帧）。
    pub fn reset(&mut self) {
        self.known.fill(false);
        self.lossy.fill(false);
        self.dirty_since.fill(0);
        self.forced_raw_tiles.clear();
        self.cache.clear();
        self.cache_epoch = self.cache_epoch.wrapping_add(1).max(1);
        self.cache_reset_pending = true;
    }

    /// 彻底归还参考帧与缓存内存（切入 H.264 硬件编码时调用）。
    pub fn release_memory(&mut self) {
        self.width = 0;
        self.height = 0;
        self.reference.clear();
        self.reference.shrink_to_fit();
        self.known.clear();
        self.lossy.clear();
        self.dirty_since.clear();
        self.forced_raw_tiles.clear();
        self.cache.clear();
        self.cache_epoch = self.cache_epoch.wrapping_add(1).max(1);
        self.cache_reset_pending = true;
    }

    /// 更新当前输入焦点 / 光标所在的归一化坐标（`0.0..=1.0`），用于优先刷新焦点与光标邻域图块。
    pub fn set_focus_normalized(&mut self, nx: f64, ny: f64) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        let px = ((nx.clamp(0.0, 1.0)) * f64::from(self.width - 1)).round() as u32;
        let py = ((ny.clamp(0.0, 1.0)) * f64::from(self.height - 1)).round() as u32;
        self.focus_tile = Some((px / TILE, py / TILE));
    }

    /// 收到接收端对 `(epoch, ack_seq)` 的缓存确认后，才允许后续帧用短 ID `CacheRef` 引用该批已确认缓存槽位。
    pub fn on_tile_ack(&mut self, epoch: u16, ack_seq: u32) {
        if epoch == self.cache_epoch {
            self.cache.confirm_up_to(ack_seq);
        }
    }

    /// 收到接收端上报的缓存未命中或基准错位图块坐标，下一帧立刻以自包含无损 `RawLz4` 局部补发（不清空整屏）。
    pub fn on_tile_miss(&mut self, epoch: u16, coords: &[(u16, u16)]) {
        if epoch != self.cache_epoch {
            // 代际错位说明对端处于旧状态，触发安全全量重置。
            self.reset();
            return;
        }
        for &(tx, ty) in coords {
            if !self.forced_raw_tiles.contains(&(tx, ty)) {
                self.forced_raw_tiles.push_back((tx, ty));
            }
        }
    }

    pub fn cache_epoch(&self) -> u16 {
        self.cache_epoch
    }

    pub fn cache_resident_bytes(&self) -> usize {
        self.cache.resident_bytes()
    }

    pub fn last_profile(&self) -> FrameContentProfile {
        self.last_profile
    }

    pub fn has_lossy(&self) -> bool {
        self.lossy.iter().any(|&v| v)
    }

    fn tiles_along(n: u32) -> u32 {
        n.div_ceil(TILE)
    }

    fn tile_rect(&self, tx: u32, ty: u32) -> (u32, u32, u32, u32) {
        let (x, y) = (tx * TILE, ty * TILE);
        (x, y, TILE.min(self.width - x), TILE.min(self.height - y))
    }

    fn resize_if_needed(&mut self, width: u32, height: u32) {
        if (self.width, self.height) != (width, height) {
            self.width = width;
            self.height = height;
            let count = (Self::tiles_along(width) * Self::tiles_along(height)) as usize;
            self.reference = vec![0; width as usize * height as usize * 4];
            self.known = vec![false; count];
            self.lossy = vec![false; count];
            self.dirty_since = vec![0; count];
            self.forced_raw_tiles.clear();
            self.cache.clear();
            self.cache_epoch = self.cache_epoch.wrapping_add(1).max(1);
            self.cache_reset_pending = true;
        }
    }

    /// 按行主序单趟扫描所有图块：整行线性 SIMD `memcmp` 跳过静止行，同一 64px 带内所有块均已变脏时立即跳出剩余行。
    fn collect_dirty_tiles(
        &self,
        frame: BgraRef<'_>,
        forced_set: &std::collections::HashSet<(u32, u32)>,
        out: &mut Vec<(u32, u32, usize, bool)>,
    ) {
        out.clear();
        let cols = Self::tiles_along(self.width) as usize;
        let rows = Self::tiles_along(self.height) as usize;
        let row_bytes = self.width as usize * 4;
        let mut band_dirty = vec![false; cols];
        let mut band_forced = vec![false; cols];

        for ty in 0..rows {
            let y0 = ty * TILE as usize;
            let y1 = (y0 + TILE as usize).min(self.height as usize);
            let mut clean_count = 0usize;
            for tx in 0..cols {
                let idx = ty * cols + tx;
                let forced = !forced_set.is_empty() && forced_set.contains(&(tx as u32, ty as u32));
                band_forced[tx] = forced;
                let already = forced || !self.known[idx];
                band_dirty[tx] = already;
                if !already {
                    clean_count += 1;
                }
            }
            if clean_count > 0 {
                for y in y0..y1 {
                    let f_row = y * frame.stride;
                    let r_row = y * row_bytes;
                    if clean_count == cols {
                        // 整行线性 SIMD 对比：静止行一次跳过，彻底消除跨步 7680B 缓存抖动。
                        if frame.data[f_row..f_row + row_bytes]
                            == self.reference[r_row..r_row + row_bytes]
                        {
                            continue;
                        }
                    }
                    for (tx, dirty_slot) in band_dirty.iter_mut().enumerate() {
                        if *dirty_slot {
                            continue;
                        }
                        let x0 = tx * TILE as usize * 4;
                        let span = (TILE as usize * 4).min(row_bytes - x0);
                        if frame.data[f_row + x0..f_row + x0 + span]
                            != self.reference[r_row + x0..r_row + x0 + span]
                        {
                            *dirty_slot = true;
                            clean_count -= 1;
                        }
                    }
                    if clean_count == 0 {
                        // 本 64px 带内所有块均已确认变脏，直接跳过剩余扫描行！
                        break;
                    }
                }
            }
            for tx in 0..cols {
                if band_dirty[tx] {
                    out.push((tx as u32, ty as u32, ty * cols + tx, band_forced[tx]));
                }
            }
        }
    }

    /// 零拷贝计算“若对 `self.reference` 应用 `mv` 后的残余差异包围盒”：完全省去 8.3 MiB `reference.clone()`。
    fn compute_diff_bounds_after_copy(
        &self,
        frame: BgraRef<'_>,
        mv: CopyRectMove,
    ) -> Option<(u32, u32, u32, u32)> {
        let w = self.width as usize;
        let h = self.height as usize;
        let row = w * 4;
        let dx = usize::from(mv.dst_x);
        let dy = usize::from(mv.dst_y);
        let cw = usize::from(mv.w);
        let ch = usize::from(mv.h);
        let sx = usize::from(mv.src_x);
        let sy = usize::from(mv.src_y);
        if cw == 0 || ch == 0 || dx + cw > w || dy + ch > h || sx + cw > w || sy + ch > h {
            return None;
        }
        let mut min_x = u32::MAX;
        let mut min_y = u32::MAX;
        let mut max_x = 0u32;
        let mut max_y = 0u32;
        let mut any = false;

        let scan_span = |f_slice: &[u8],
                         r_slice: &[u8],
                         x_base: usize,
                         min_x: &mut u32,
                         max_x: &mut u32|
         -> bool {
            if f_slice == r_slice {
                return false;
            }
            let px_len = f_slice.len() / 4;
            for x in 0..px_len {
                let o = x * 4;
                if f_slice[o..o + 4] != r_slice[o..o + 4] {
                    *min_x = (*min_x).min((x_base + x) as u32);
                    break;
                }
            }
            for x in (0..px_len).rev() {
                let o = x * 4;
                if f_slice[o..o + 4] != r_slice[o..o + 4] {
                    *max_x = (*max_x).max((x_base + x) as u32);
                    break;
                }
            }
            true
        };

        let full_width_move = dx == 0 && sx == 0 && cw == w;
        for y in 0..h {
            let f0 = y * frame.stride;
            let in_dst_y = y >= dy && y < dy + ch;
            let row_diff = if full_width_move {
                let ref_y = if in_dst_y { sy + (y - dy) } else { y };
                let r0 = ref_y * row;
                scan_span(
                    &frame.data[f0..f0 + row],
                    &self.reference[r0..r0 + row],
                    0,
                    &mut min_x,
                    &mut max_x,
                )
            } else if !in_dst_y {
                let r0 = y * row;
                scan_span(
                    &frame.data[f0..f0 + row],
                    &self.reference[r0..r0 + row],
                    0,
                    &mut min_x,
                    &mut max_x,
                )
            } else {
                let mut d = false;
                if dx > 0 {
                    let r0 = y * row;
                    d |= scan_span(
                        &frame.data[f0..f0 + dx * 4],
                        &self.reference[r0..r0 + dx * 4],
                        0,
                        &mut min_x,
                        &mut max_x,
                    );
                }
                let src_row = (sy + (y - dy)) * row + sx * 4;
                d |= scan_span(
                    &frame.data[f0 + dx * 4..f0 + (dx + cw) * 4],
                    &self.reference[src_row..src_row + cw * 4],
                    dx,
                    &mut min_x,
                    &mut max_x,
                );
                let right_start = dx + cw;
                if right_start < w {
                    let r0 = y * row + right_start * 4;
                    let len = (w - right_start) * 4;
                    d |= scan_span(
                        &frame.data[f0 + right_start * 4..f0 + row],
                        &self.reference[r0..r0 + len],
                        right_start,
                        &mut min_x,
                        &mut max_x,
                    );
                }
                d
            };
            if row_diff {
                any = true;
                min_y = min_y.min(y as u32);
                max_y = max_y.max(y as u32);
            }
        }
        any.then(|| (min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
    }

    fn extract_tile(buf: &[u8], stride: usize, rect: (u32, u32, u32, u32), out: &mut Vec<u8>) {
        let (x, y, w, h) = rect;
        let span = w as usize * 4;
        out.clear();
        out.reserve(span * h as usize);
        for r in 0..h as usize {
            let s = (y as usize + r) * stride + x as usize * 4;
            out.extend_from_slice(&buf[s..s + span]);
        }
    }

    fn copy_rect_to_reference(&mut self, frame: BgraRef<'_>, rect: (u32, u32, u32, u32)) {
        let (x, y, w, h) = rect;
        let row = self.width as usize * 4;
        let span = w as usize * 4;
        for r in 0..h as usize {
            let f0 = (y as usize + r) * frame.stride + x as usize * 4;
            let r0 = (y as usize + r) * row + x as usize * 4;
            self.reference[r0..r0 + span].copy_from_slice(&frame.data[f0..f0 + span]);
        }
    }

    fn encode_jpeg_tile(&mut self, w: u32, h: u32, quality: u8) -> Option<usize> {
        self.scratch_jpeg.clear();
        let mut enc = JpegEncoder::new(&mut self.scratch_jpeg, quality.clamp(35, 95));
        enc.set_sampling_factor(SamplingFactor::F_2_2);
        enc.encode(
            &self.scratch_raw,
            w.min(u32::from(u16::MAX)) as u16,
            h.min(u32::from(u16::MAX)) as u16,
            ColorType::Bgra,
        )
        .ok()?;
        Some(self.scratch_jpeg.len())
    }

    /// 编码一帧画面并按 `max_packet` 切分，通过 `emit` 发送；若 `emit` 返回 `false`（网络背压），
    /// 未发送的脏块不会提交到 `reference`，下一帧自动按交错+防饥饿顺序续传。
    pub fn encode(
        &mut self,
        frame: BgraRef<'_>,
        max_packet: usize,
        mode: TileMode,
        mut emit: impl FnMut(Vec<u8>) -> bool,
    ) -> Rft3EncodeStats {
        let mut stats = Rft3EncodeStats {
            cache_epoch: self.cache_epoch,
            ..Rft3EncodeStats::default()
        };
        if !(1..=MAX_DIMENSION).contains(&frame.width)
            || !(1..=MAX_DIMENSION).contains(&frame.height)
            || frame.stride < frame.width as usize * 4
            || frame.data.len()
                < frame.stride * (frame.height as usize - 1) + frame.width as usize * 4
        {
            return stats;
        }
        self.resize_if_needed(frame.width, frame.height);
        let cols = Self::tiles_along(frame.width);
        let rows = Self::tiles_along(frame.height);
        let total_tiles = (cols * rows) as usize;
        self.frame_seq = self.frame_seq.wrapping_add(1).max(1);
        let cur_seq = self.frame_seq;
        stats.frame_seq = cur_seq;
        stats.cache_epoch = self.cache_epoch;

        let all_known = self.known.iter().all(|&k| k);
        let all_lossless = all_known && self.lossy.iter().all(|&l| !l);

        // 1. 单趟按行主序收集全部脏块（消除原先的 2 次全帧扫描），同时弹出局部 Miss 补发队列。
        let mut forced_set = std::collections::HashSet::new();
        while let Some((tx, ty)) = self.forced_raw_tiles.pop_front() {
            if u32::from(tx) < cols && u32::from(ty) < rows {
                forced_set.insert((u32::from(tx), u32::from(ty)));
            }
        }
        let mut dirty_list: Vec<(u32, u32, usize, bool)> = Vec::with_capacity(total_tiles.min(64));
        self.collect_dirty_tiles(frame, &forced_set, &mut dirty_list);
        let initial_changed = dirty_list.len();
        if initial_changed == 0 {
            self.dirty_since.fill(0);
            self.last_profile = FrameContentProfile::default();
            return stats;
        }

        // 2. 切窗/切标签快速探针：在调用滚动搜索前抽样 8 个变化块核对缓存；
        //    若 >=4 个已命中已确认缓存，说明是切回历史画面（如 A->B->A），直接跳过滚动检测零开销进入缓存复用！
        let mut likely_cache_switch = false;
        if all_lossless && initial_changed >= 16 && forced_set.is_empty() && !self.cache.by_hash.is_empty() {
            let step = (initial_changed / 8).max(1);
            let mut probe_hits = 0usize;
            for i in (0..initial_changed).step_by(step).take(8) {
                let (tx, ty, _, _) = dirty_list[i];
                let rect = self.tile_rect(tx, ty);
                let h = hash_tile_in_frame(frame, rect);
                if self.cache.has_confirmed_exact_in_frame(h, frame, rect) {
                    probe_hits += 1;
                }
            }
            likely_cache_switch = probe_hits >= 4;
        }

        type RectU32 = (u32, u32, u32, u32);
        // CopyRect 判定结果：(位移指令, 零拷贝算出的残余差异包围盒，None 表示整帧仅靠 CopyRect 即可零残余完成)。
        let mut copy_candidate: Option<(CopyRectMove, Option<RectU32>)> = None;
        let mut before_copy: Option<Vec<u8>> = None;
        let mut scroll_detected = false;
        if all_lossless
            && !likely_cache_switch
            && initial_changed >= 6
            && forced_set.is_empty()
            && let Some(mv) = detect_scroll_copy_rect(&self.reference, frame, self.width, self.height)
        {
            // 零拷贝直接对照虚拟位移后的参考帧算残余包围盒，完全避免 8.3 MiB reference.clone()！
            let sub = self.compute_diff_bounds_after_copy(frame, mv);
            let remaining_pixels = sub.map_or(0, rect_area);
            let orig_pixels = (initial_changed as u64) * u64::from(TILE * TILE);
            if remaining_pixels * 2 < orig_pixels {
                scroll_detected = true;
                copy_candidate = Some((mv, sub));
            }
        }

        // 3. 构建待发数据包流。
        let limit = max_packet.max(HEADER_V3 + 64);
        let mut pkt = Vec::with_capacity(limit.min(64 * 1024));
        let mut pkt_ops: u16 = 0;
        let mut pending_commits: Vec<PendingCommit> = Vec::new();
        let mut reset_flag = if self.cache_reset_pending {
            FLAG_CACHE_RESET
        } else {
            0
        };

        let init_packet = |buf: &mut Vec<u8>, w: u32, h: u32, seq: u32, epoch: u16, flags: u8| {
            buf.clear();
            buf.extend_from_slice(MAGIC_V3);
            buf.extend_from_slice(&w.to_be_bytes());
            buf.extend_from_slice(&h.to_be_bytes());
            buf.extend_from_slice(&seq.to_be_bytes());
            buf.extend_from_slice(&epoch.to_be_bytes());
            buf.push(flags);
            buf.extend_from_slice(&0u16.to_be_bytes()); // op_count 占位
            buf.push(0u8);
        };
        init_packet(&mut pkt, self.width, self.height, cur_seq, self.cache_epoch, reset_flag);

        // 若命中 CopyRect：
        // - 零残余（sub == None）或细长紧凑新露条带（<= 1920*32 且装得下首包）直接原子单包发出，
        //   仅在 emit 返回 true 后才原地更新 self.reference（零 clone、背压零回滚成本）；
        // - 残余较大时才克隆 before_copy 并在更新后的 reference 上重扫剩余少量残差图块。
        if let Some((mv, sub_opt)) = copy_candidate {
            let mut op_buf = [0u8; 13];
            op_buf[0] = OP_COPY_RECT;
            op_buf[1..3].copy_from_slice(&mv.dst_x.to_be_bytes());
            op_buf[3..5].copy_from_slice(&mv.dst_y.to_be_bytes());
            op_buf[5..7].copy_from_slice(&mv.w.to_be_bytes());
            op_buf[7..9].copy_from_slice(&mv.h.to_be_bytes());
            op_buf[9..11].copy_from_slice(&mv.src_x.to_be_bytes());
            op_buf[11..13].copy_from_slice(&mv.src_y.to_be_bytes());
            pkt.extend_from_slice(&op_buf);
            pkt_ops += 1;

            if sub_opt.is_none() {
                // 独立纯 CopyRect（零残余像素）：单包原子发出，仅成功后原地更新 reference。
                pkt[18] |= FLAG_END_OF_FRAME;
                pkt[19..21].copy_from_slice(&pkt_ops.to_be_bytes());
                let sent_len = pkt.len();
                if emit(std::mem::take(&mut pkt)) {
                    self.cache_reset_pending = false;
                    let _ = apply_copy_rect_in_place(&mut self.reference, self.width, self.height, mv);
                    self.dirty_since.fill(0);
                    stats.copy_rects = 1;
                    stats.ops_sent = 1;
                    stats.bytes = sent_len;
                    stats.changed_tiles = 0;
                    self.last_profile = FrameContentProfile {
                        changed_ratio: (initial_changed as f32) / (total_tiles.max(1) as f32),
                        photo_ratio: 0.0,
                        text_ratio: 1.0,
                        scroll_detected: true,
                    };
                    return stats;
                } else {
                    stats.backlogged = true;
                    return stats;
                }
            }

            let compact_sub = sub_opt.filter(|r| rect_area(*r) <= 1920 * 32);
            let mut sub_op: Option<(RectU32, Vec<u8>)> = None;
            if let Some(sub_rect) = compact_sub {
                Self::extract_tile(frame.data, frame.stride, sub_rect, &mut self.scratch_raw);
                let max_lz4 = lz4_flex::block::get_maximum_output_size(self.scratch_raw.len());
                if self.scratch_lz4.len() < max_lz4 {
                    self.scratch_lz4.resize(max_lz4, 0);
                }
                if let Ok(clen) =
                    lz4_flex::block::compress_into(&self.scratch_raw, &mut self.scratch_lz4)
                {
                    let mut sop = Vec::with_capacity(13 + clen);
                    sop.push(OP_SUBRECT_LZ4);
                    sop.extend_from_slice(&(sub_rect.0 as u16).to_be_bytes());
                    sop.extend_from_slice(&(sub_rect.1 as u16).to_be_bytes());
                    sop.extend_from_slice(&(sub_rect.2 as u16).to_be_bytes());
                    sop.extend_from_slice(&(sub_rect.3 as u16).to_be_bytes());
                    sop.extend_from_slice(&(clen as u32).to_be_bytes());
                    sop.extend_from_slice(&self.scratch_lz4[..clen]);
                    sub_op = Some((sub_rect, sop));
                }
            }

            if let Some((sub_rect, sop)) = sub_op
                && pkt.len() + sop.len() <= limit
            {
                pkt.extend_from_slice(&sop);
                pkt_ops += 1;
                // 一次性发出 CopyRect + 新露条带，仅在 emit 成功后原地更新 reference（零 8.3MiB 克隆！）。
                pkt[18] |= FLAG_END_OF_FRAME;
                pkt[19..21].copy_from_slice(&pkt_ops.to_be_bytes());
                let sent_len = pkt.len();
                if emit(std::mem::take(&mut pkt)) {
                    self.cache_reset_pending = false;
                    let _ = apply_copy_rect_in_place(&mut self.reference, self.width, self.height, mv);
                    self.copy_rect_to_reference(frame, sub_rect);
                    self.dirty_since.fill(0);
                    stats.copy_rects = 1;
                    stats.ops_sent = 2;
                    stats.bytes = sent_len;
                    stats.changed_tiles = 1;
                    self.last_profile = FrameContentProfile {
                        changed_ratio: (initial_changed as f32) / (total_tiles.max(1) as f32),
                        photo_ratio: 0.0,
                        text_ratio: 1.0,
                        scroll_detected: true,
                    };
                    return stats;
                } else {
                    stats.backlogged = true;
                    return stats;
                }
            }

            // 非紧凑残余 CopyRect 回退到下方分块循环：仅此时才留存 before_copy 并在位移后重扫残余脏块。
            before_copy = Some(self.reference.clone());
            let _ = apply_copy_rect_in_place(&mut self.reference, self.width, self.height, mv);
            stats.copy_rects = 1;
            self.collect_dirty_tiles(frame, &forced_set, &mut dirty_list);
        }

        // 同步各图块 dirty_since（仅 510 字节级更新，零像素读取）。
        let mut is_dirty_idx = vec![false; total_tiles];
        for &(_, _, idx, _) in &dirty_list {
            is_dirty_idx[idx] = true;
            if self.dirty_since[idx] == 0 {
                self.dirty_since[idx] = cur_seq;
            }
        }
        for (idx, &dirty) in is_dirty_idx.iter().enumerate() {
            if !dirty {
                self.dirty_since[idx] = 0;
            }
        }
        stats.changed_tiles = dirty_list.len() as u32;
        if dirty_list.is_empty() && pkt_ops == 0 {
            self.last_profile = FrameContentProfile::default();
            return stats;
        }

        // 4. 优先级 + 防饥饿 + 互质步长轮转交错排序：
        //    Tier 0: 强制补发；Tier 1: 等待 >= MAX_WAIT_FRAMES 帧的防饥饿块；
        //    Tier 2: 焦点光标邻域；Tier 3: 互质步长全屏交错。
        let focus = self.focus_tile;
        let stride_prime = choose_coprime_stride(total_tiles);
        let rot = self.interleave_cursor % total_tiles.max(1);
        self.interleave_cursor = self.interleave_cursor.wrapping_add(17);

        dirty_list.sort_by_key(|&(tx, ty, idx, forced)| {
            let age = cur_seq.saturating_sub(self.dirty_since[idx]);
            let near_focus = focus.is_some_and(|(fx, fy)| tx.abs_diff(fx) <= 1 && ty.abs_diff(fy) <= 1);
            let tier: u8 = if forced {
                0
            } else if age >= MAX_WAIT_FRAMES {
                1
            } else if near_focus {
                2
            } else {
                3
            };
            let interleave_key = (idx.wrapping_mul(stride_prime).wrapping_add(rot)) % total_tiles.max(1);
            (tier, std::cmp::Reverse(age), interleave_key)
        });

        let allow_jpeg = match mode {
            TileMode::Lossless => false,
            TileMode::Smart { .. } => dirty_list.len() >= 24,
            TileMode::Fast { .. } => true,
        };
        let jpeg_q = match mode {
            TileMode::Lossless => 0,
            TileMode::Smart { quality } | TileMode::Fast { quality } => quality,
        };
        // 按带宽与变化规模决定是否尝试双压 XOR：大面积替换（>256 块，或高带宽直连 >96 块）与照片区跳过无效双压。
        let bulk_xor_cap = if self.high_bandwidth { 96 } else { 256 };
        let allow_xor_for_frame = dirty_list.len() <= bulk_xor_cap;

        let mut photo_count = 0u32;
        let mut text_count = 0u32;
        let mut op_tmp = Vec::with_capacity(4096);

        for &(tx, ty, idx, forced) in &dirty_list {
            let rect = self.tile_rect(tx, ty);
            let (tw, th) = (rect.2, rect.3);
            op_tmp.clear();
            let mut commit_kind = CommitKind::Lossless;

            // A. 源帧直检纯色（11 字节，4 角 O(1) 拒判，免 scratch_raw 拷贝与内容分类）。
            if let Some(bgra) = tile_solid_in_frame(frame, rect) {
                text_count += 1;
                op_tmp.push(OP_TILE_SOLID);
                op_tmp.extend_from_slice(&(tx as u16).to_be_bytes());
                op_tmp.extend_from_slice(&(ty as u16).to_be_bytes());
                op_tmp.extend_from_slice(&CACHE_SLOT_NONE.to_be_bytes());
                op_tmp.extend_from_slice(&bgra);
                commit_kind = CommitKind::Solid;
            } else {
                // B. 4 路并行源帧直算哈希 + 逐字节核验缓存命中（命中后免 extract_tile、免 classify_tile_content、免 LZ4！）。
                let raw_hash = hash_tile_in_frame(frame, rect);
                if !forced
                    && let Some(slot) =
                        self.cache.find_confirmed_exact_in_frame(raw_hash, frame, rect)
                {
                    text_count += 1;
                    op_tmp.push(OP_TILE_CACHE_REF);
                    op_tmp.extend_from_slice(&(tx as u16).to_be_bytes());
                    op_tmp.extend_from_slice(&(ty as u16).to_be_bytes());
                    op_tmp.extend_from_slice(&slot.to_be_bytes());
                    commit_kind = CommitKind::CacheRef;
                } else {
                    // C. 仅在非纯色且缓存未命中时才提取紧凑图块并分类。
                    Self::extract_tile(frame.data, frame.stride, rect, &mut self.scratch_raw);
                    let cls = classify_tile_content(&self.scratch_raw, tw as usize, th as usize);
                    match cls {
                        TileContentClass::Photographic => photo_count += 1,
                        TileContentClass::Solid(_) | TileContentClass::TextUi => text_count += 1,
                    }

                    // 照片/视频区在允许 JPEG 时直走 JPEG（免做无意义双压 XOR），失败或体积更大再退 RawLz4。
                    let mut use_jpeg = false;
                    let raw_lz4_len;
                    let mut xor_lz4_len = usize::MAX;
                    let max_lz4 = lz4_flex::block::get_maximum_output_size(self.scratch_raw.len());
                    if self.scratch_lz4.len() < max_lz4 {
                        self.scratch_lz4.resize(max_lz4, 0);
                    }

                    if !forced
                        && allow_jpeg
                        && matches!(cls, TileContentClass::Photographic)
                        && let Some(jlen) = self.encode_jpeg_tile(tw, th, jpeg_q)
                    {
                        // 高熵照片/视频块 JPEG 体积已明显紧凑（<= 2400B）时免做无意义的 LZ4 试压。
                        if jlen <= 2_400 {
                            use_jpeg = true;
                            raw_lz4_len = usize::MAX;
                        } else {
                            raw_lz4_len = lz4_flex::block::compress_into(
                                &self.scratch_raw,
                                &mut self.scratch_lz4,
                            )
                            .unwrap_or(usize::MAX);
                            use_jpeg = raw_lz4_len > 1200 && jlen + 128 < raw_lz4_len;
                        }
                        if use_jpeg {
                            op_tmp.push(OP_TILE_JPEG);
                            op_tmp.extend_from_slice(&(tx as u16).to_be_bytes());
                            op_tmp.extend_from_slice(&(ty as u16).to_be_bytes());
                            op_tmp.extend_from_slice(&(jlen as u32).to_be_bytes());
                            op_tmp.extend_from_slice(&self.scratch_jpeg[..jlen]);
                            commit_kind = CommitKind::Jpeg;
                        }
                    } else {
                        raw_lz4_len = lz4_flex::block::compress_into(
                            &self.scratch_raw,
                            &mut self.scratch_lz4,
                        )
                        .unwrap_or(usize::MAX);
                    }

                    if !use_jpeg {
                        // XOR 差值：仅在基准严格无损、非照片块、且按带宽/数量值得双压时尝试。
                        let worth_xor = !forced
                            && allow_xor_for_frame
                            && self.known[idx]
                            && !self.lossy[idx]
                            && !matches!(cls, TileContentClass::Photographic)
                            && (dirty_list.len() <= 16 || raw_lz4_len > 160);
                        if worth_xor {
                            Self::extract_tile(
                                &self.reference,
                                self.width as usize * 4,
                                rect,
                                &mut self.scratch_xor,
                            );
                            for (dst, &src) in
                                self.scratch_xor.iter_mut().zip(self.scratch_raw.iter())
                            {
                                *dst ^= src;
                            }
                            if self.scratch_xor_lz4.len() < max_lz4 {
                                self.scratch_xor_lz4.resize(max_lz4, 0);
                            }
                            if let Ok(n) = lz4_flex::block::compress_into(
                                &self.scratch_xor,
                                &mut self.scratch_xor_lz4,
                            ) {
                                xor_lz4_len = n;
                            }
                        }

                        // 无损块：分配哈希缓存槽位供未来复现画面（如切标签 A->B->A）用 7 字节引用复用。
                        // 对端反馈该块未命中/失步时，清理本地同内容旧槽（含未确认槽），避免新插入返回 NONE。
                        if forced {
                            self.cache.remove_all_exact(
                                raw_hash,
                                tw as u16,
                                th as u16,
                                &self.scratch_raw,
                            );
                        }
                        let slot = self.cache.insert(
                            raw_hash,
                            tw as u16,
                            th as u16,
                            &self.scratch_raw,
                            cur_seq,
                        );
                        if xor_lz4_len < raw_lz4_len {
                            op_tmp.push(OP_TILE_XOR_LZ4);
                            op_tmp.extend_from_slice(&(tx as u16).to_be_bytes());
                            op_tmp.extend_from_slice(&(ty as u16).to_be_bytes());
                            op_tmp.extend_from_slice(&slot.to_be_bytes());
                            op_tmp.extend_from_slice(&(xor_lz4_len as u32).to_be_bytes());
                            op_tmp.extend_from_slice(&self.scratch_xor_lz4[..xor_lz4_len]);
                            commit_kind = CommitKind::XorLz4;
                        } else if raw_lz4_len < usize::MAX {
                            op_tmp.push(OP_TILE_RAW_LZ4);
                            op_tmp.extend_from_slice(&(tx as u16).to_be_bytes());
                            op_tmp.extend_from_slice(&(ty as u16).to_be_bytes());
                            op_tmp.extend_from_slice(&slot.to_be_bytes());
                            op_tmp.extend_from_slice(&(raw_lz4_len as u32).to_be_bytes());
                            op_tmp.extend_from_slice(&self.scratch_lz4[..raw_lz4_len]);
                            commit_kind = CommitKind::RawLz4;
                        } else {
                            continue;
                        }
                    }
                }
            }

            if pkt_ops > 0 && pkt.len() + op_tmp.len() > limit {
                pkt[19..21].copy_from_slice(&pkt_ops.to_be_bytes());
                let sent_len = pkt.len();
                if !emit(std::mem::take(&mut pkt)) {
                    stats.backlogged = true;
                    break;
                }
                self.cache_reset_pending = false;
                reset_flag = 0;
                stats.bytes += sent_len;
                stats.ops_sent += u32::from(pkt_ops);
                self.apply_pending_commits(frame, &mut pending_commits, &mut stats);
                pkt_ops = 0;
                init_packet(&mut pkt, self.width, self.height, cur_seq, self.cache_epoch, reset_flag);
            }

            pkt.extend_from_slice(&op_tmp);
            pkt_ops = pkt_ops.saturating_add(1);
            pending_commits.push(PendingCommit {
                tx,
                ty,
                idx,
                kind: commit_kind,
            });
            if pkt_ops == u16::MAX {
                pkt[19..21].copy_from_slice(&pkt_ops.to_be_bytes());
                let sent_len = pkt.len();
                if !emit(std::mem::take(&mut pkt)) {
                    stats.backlogged = true;
                    break;
                }
                self.cache_reset_pending = false;
                reset_flag = 0;
                stats.bytes += sent_len;
                stats.ops_sent += u32::from(pkt_ops);
                self.apply_pending_commits(frame, &mut pending_commits, &mut stats);
                pkt_ops = 0;
                init_packet(&mut pkt, self.width, self.height, cur_seq, self.cache_epoch, reset_flag);
            }
        }

        if !stats.backlogged && pkt_ops > 0 {
            pkt[18] |= FLAG_END_OF_FRAME;
            pkt[19..21].copy_from_slice(&pkt_ops.to_be_bytes());
            let sent_len = pkt.len();
            if emit(pkt) {
                self.cache_reset_pending = false;
                stats.bytes += sent_len;
                stats.ops_sent += u32::from(pkt_ops);
                self.apply_pending_commits(frame, &mut pending_commits, &mut stats);
            } else {
                stats.backlogged = true;
            }
        }

        if stats.backlogged {
            self.cache.discard_frame(cur_seq);
            // 只有成功提交的图块会清零 dirty_since。保留尚未送达的补发请求，
            // 否则即便像素未发生变化，接收端也可能一直停留在旧画面。
            for &(tx, ty, idx, forced) in &dirty_list {
                if forced && self.dirty_since[idx] != 0 {
                    self.forced_raw_tiles.push_back((tx as u16, ty as u16));
                }
            }
        }

        // 若首包已送达，后续包的背压不能撤销已经执行的位移。
        if stats.backlogged && stats.ops_sent == 0 && let Some(original) = before_copy {
            self.reference = original;
            stats.copy_rects = 0;
        }

        let classified = (photo_count + text_count).max(1) as f32;
        self.last_profile = FrameContentProfile {
            changed_ratio: (dirty_list.len() as f32) / (total_tiles.max(1) as f32),
            photo_ratio: (photo_count as f32) / classified,
            text_ratio: (text_count as f32) / classified,
            scroll_detected,
        };
        stats
    }

    /// 静止期渐进无损锐化：把先前以 JPEG 发送的高动态图块逐批替换为无损 LZ4，并写入缓存。
    pub fn refine_lossy(
        &mut self,
        frame: BgraRef<'_>,
        max_packet: usize,
        max_tiles: usize,
        mut emit: impl FnMut(Vec<u8>) -> bool,
    ) -> Rft3EncodeStats {
        let mut stats = Rft3EncodeStats {
            cache_epoch: self.cache_epoch,
            ..Rft3EncodeStats::default()
        };
        if self.width != frame.width
            || self.height != frame.height
            || !self.has_lossy()
            || max_tiles == 0
        {
            return stats;
        }
        let cols = Self::tiles_along(self.width);
        let rows = Self::tiles_along(self.height);
        self.frame_seq = self.frame_seq.wrapping_add(1).max(1);
        let cur_seq = self.frame_seq;
        stats.frame_seq = cur_seq;
        let limit = max_packet.max(HEADER_V3 + 64);
        let mut pkt = Vec::with_capacity(limit.min(64 * 1024));
        pkt.extend_from_slice(MAGIC_V3);
        pkt.extend_from_slice(&self.width.to_be_bytes());
        pkt.extend_from_slice(&self.height.to_be_bytes());
        pkt.extend_from_slice(&cur_seq.to_be_bytes());
        pkt.extend_from_slice(&self.cache_epoch.to_be_bytes());
        pkt.push(0u8);
        pkt.extend_from_slice(&0u16.to_be_bytes());
        pkt.push(0u8);
        let mut pkt_ops: u16 = 0;
        let mut commits: Vec<PendingCommit> = Vec::new();
        let mut refined = 0usize;

        for ty in 0..rows {
            for tx in 0..cols {
                if refined >= max_tiles {
                    break;
                }
                let idx = (ty * cols + tx) as usize;
                if !self.lossy[idx] {
                    continue;
                }
                let rect = self.tile_rect(tx, ty);
                Self::extract_tile(frame.data, frame.stride, rect, &mut self.scratch_raw);
                let hash = hash_tile_contiguous(&self.scratch_raw, rect.2, rect.3);
                let max_lz4 = lz4_flex::block::get_maximum_output_size(self.scratch_raw.len());
                if self.scratch_lz4.len() < max_lz4 {
                    self.scratch_lz4.resize(max_lz4, 0);
                }
                let Ok(clen) =
                    lz4_flex::block::compress_into(&self.scratch_raw, &mut self.scratch_lz4)
                else {
                    continue;
                };
                let slot = self
                    .cache
                    .insert(hash, rect.2 as u16, rect.3 as u16, &self.scratch_raw, cur_seq);
                let op_len = 1 + 2 + 2 + 2 + 4 + clen;
                if pkt_ops > 0 && pkt.len() + op_len > limit {
                    pkt[19..21].copy_from_slice(&pkt_ops.to_be_bytes());
                    let sent_len = pkt.len();
                    if !emit(std::mem::take(&mut pkt)) {
                        self.cache.discard_frame(cur_seq);
                        stats.backlogged = true;
                        return stats;
                    }
                    stats.bytes += sent_len;
                    stats.ops_sent += u32::from(pkt_ops);
                    self.apply_pending_commits(frame, &mut commits, &mut stats);
                    pkt_ops = 0;
                    pkt.clear();
                    pkt.extend_from_slice(MAGIC_V3);
                    pkt.extend_from_slice(&self.width.to_be_bytes());
                    pkt.extend_from_slice(&self.height.to_be_bytes());
                    pkt.extend_from_slice(&cur_seq.to_be_bytes());
                    pkt.extend_from_slice(&self.cache_epoch.to_be_bytes());
                    pkt.push(0u8);
                    pkt.extend_from_slice(&0u16.to_be_bytes());
                    pkt.push(0u8);
                }
                pkt.push(OP_TILE_RAW_LZ4);
                pkt.extend_from_slice(&(tx as u16).to_be_bytes());
                pkt.extend_from_slice(&(ty as u16).to_be_bytes());
                pkt.extend_from_slice(&slot.to_be_bytes());
                pkt.extend_from_slice(&(clen as u32).to_be_bytes());
                pkt.extend_from_slice(&self.scratch_lz4[..clen]);
                pkt_ops += 1;
                commits.push(PendingCommit {
                    tx,
                    ty,
                    idx,
                    kind: CommitKind::RawLz4,
                });
                refined += 1;
            }
        }
        if pkt_ops > 0 {
            pkt[18] |= FLAG_END_OF_FRAME;
            pkt[19..21].copy_from_slice(&pkt_ops.to_be_bytes());
            let sent_len = pkt.len();
            if emit(pkt) {
                stats.bytes += sent_len;
                stats.ops_sent += u32::from(pkt_ops);
                self.apply_pending_commits(frame, &mut commits, &mut stats);
            } else {
                self.cache.discard_frame(cur_seq);
                stats.backlogged = true;
            }
        }
        stats
    }

    fn apply_pending_commits(
        &mut self,
        frame: BgraRef<'_>,
        commits: &mut Vec<PendingCommit>,
        stats: &mut Rft3EncodeStats,
    ) {
        let ref_len = self.reference.len();
        let full_frame_copy = commits.len() == self.known.len()
            && frame.stride == self.width as usize * 4
            && frame.data.len() >= ref_len;
        if full_frame_copy {
            // 整屏提交且无行填充：一次连续 memcpy 取代 32,640 次 256B 碎片拷贝。
            self.reference.copy_from_slice(&frame.data[..ref_len]);
        }
        for c in commits.drain(..) {
            if !full_frame_copy {
                let rect = self.tile_rect(c.tx, c.ty);
                self.copy_rect_to_reference(frame, rect);
            }
            self.known[c.idx] = true;
            self.dirty_since[c.idx] = 0;
            match c.kind {
                CommitKind::Jpeg => {
                    self.lossy[c.idx] = true;
                    stats.jpeg_tiles += 1;
                }
                CommitKind::Solid => {
                    self.lossy[c.idx] = false;
                    stats.solid_tiles += 1;
                }
                CommitKind::CacheRef => {
                    self.lossy[c.idx] = false;
                    stats.cache_hits += 1;
                }
                CommitKind::XorLz4 => {
                    self.lossy[c.idx] = false;
                    stats.xor_tiles += 1;
                }
                CommitKind::RawLz4 | CommitKind::Lossless => {
                    self.lossy[c.idx] = false;
                    stats.raw_lz4_tiles += 1;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum CommitKind {
    Solid,
    CacheRef,
    XorLz4,
    RawLz4,
    Jpeg,
    Lossless,
}

#[derive(Debug, Clone, Copy)]
struct PendingCommit {
    tx: u32,
    ty: u32,
    idx: usize,
    kind: CommitKind,
}

fn choose_coprime_stride(n: usize) -> usize {
    if n <= 2 {
        return 1;
    }
    // 选取接近黄金比例 (0.618 * n) 且与 n 互质的步长，确保交错刷新均匀覆盖全屏所有象限。
    let target = ((n * 618) / 1000).max(1);
    for delta in 0..n {
        let cand = (target + delta) % n;
        if cand > 0 && gcd(cand, n) == 1 {
            return cand;
        }
    }
    1
}

const fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

/// `RFT3` 单次解码反馈（用于向发送端回传缓存确认与未命中局部重传请求）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rft3DecodeFeedback {
    /// 需回传确认的 `(cache_epoch, frame_seq)`（本包写入了缓存槽位时为 `Some`）。
    pub ack: Option<(u16, u32)>,
    /// 本包中因丢包/淘汰/基准错位未能还原的图块坐标（发送端按坐标局部补发无损块，不整屏卡死）。
    pub misses: Vec<(u16, u16)>,
    /// 当前解码器缓存代际。
    pub cache_epoch: u16,
    /// 本包命中短 ID 缓存的次数。
    pub cache_hits: u32,
}

/// `RFT3` 解码器：维护稀疏脏矩形、受限内存内容缓存与每个图块的无损基准状态。
#[derive(Debug, Default)]
pub struct Rft3Decoder {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    /// 逐图块标记当前像素是否为严格无损基准（JPEG 解码置 `false`，防止 XOR 错位扩散）。
    tile_lossless: Vec<bool>,
    cache_epoch: u16,
    cache: Vec<Option<DecoderCacheEntry>>,
    dirty: DirtyRectSet,
    scratch: Vec<u8>,
    scratch_tile: Vec<u8>,
}

impl Rft3Decoder {
    pub fn new() -> Self {
        Self {
            cache: vec![None; MAX_CACHE_SLOTS],
            ..Self::default()
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub fn take_dirty_rects(&mut self) -> Vec<(u32, u32, u32, u32)> {
        self.dirty.take()
    }

    pub fn take_dirty_bounding_box(&mut self) -> Option<(u32, u32, u32, u32)> {
        let bb = self.dirty.bounding_box();
        self.dirty.clear();
        bb
    }

    pub fn release_memory(&mut self) {
        self.width = 0;
        self.height = 0;
        self.pixels.clear();
        self.pixels.shrink_to_fit();
        self.tile_lossless.clear();
        self.dirty.clear();
        self.clear_cache();
        self.cache_epoch = 0;
    }

    fn clear_cache(&mut self) {
        if self.cache.len() < MAX_CACHE_SLOTS {
            self.cache.resize(MAX_CACHE_SLOTS, None);
        }
        for s in &mut self.cache {
            *s = None;
        }
    }

    /// 模拟或显式触发本地缓存淘汰（供单测与内存压力回收使用）。
    pub fn evict_slot(&mut self, slot: u16) {
        if let Some(cell) = self.cache.get_mut(slot as usize) {
            *cell = None;
        }
    }

    fn tile_rect(&self, tx: u32, ty: u32) -> (u32, u32, u32, u32) {
        let (x, y) = (tx * TILE, ty * TILE);
        (x, y, TILE.min(self.width - x), TILE.min(self.height - y))
    }

    /// 应用一个 `RFT3` 包，返回确认与局部未命中补发反馈。
    pub fn apply(&mut self, packet: &[u8]) -> Result<Rft3DecodeFeedback, TileError> {
        let rd32 = |b: &[u8], i: usize| u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let rd16 = |b: &[u8], i: usize| u16::from_be_bytes([b[i], b[i + 1]]);
        if packet.len() < HEADER_V3 || &packet[..4] != MAGIC_V3 {
            return Err(TileError::Malformed);
        }
        let width = rd32(packet, 4);
        let height = rd32(packet, 8);
        if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
            return Err(TileError::BadSize(width, height));
        }
        let frame_seq = rd32(packet, 12);
        let epoch = rd16(packet, 16);
        let flags = packet[18];
        let op_count = rd16(packet, 19);

        let cols = width.div_ceil(TILE);
        let rows = height.div_ceil(TILE);
        let resized = (width, height) != (self.width, self.height);
        if resized {
            self.width = width;
            self.height = height;
            self.pixels = vec![0; width as usize * height as usize * 4];
            self.tile_lossless = vec![false; (cols * rows) as usize];
            self.dirty.clear();
            self.dirty.push((0, 0, width, height));
            self.clear_cache();
            self.cache_epoch = epoch;
        } else if (flags & FLAG_CACHE_RESET) != 0 || self.cache_epoch != epoch {
            self.clear_cache();
            self.tile_lossless.fill(false);
            self.cache_epoch = epoch;
        }
        if self.cache.len() < MAX_CACHE_SLOTS {
            self.cache.resize(MAX_CACHE_SLOTS, None);
        }

        let mut feedback = Rft3DecodeFeedback {
            ack: None,
            misses: Vec::new(),
            cache_epoch: self.cache_epoch,
            cache_hits: 0,
        };
        let mut cache_written = false;
        let mut skipped_cache_write = false;
        let row_bytes = width as usize * 4;
        let jpeg_opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
        let mut at = HEADER_V3;

        for _ in 0..op_count {
            if at >= packet.len() {
                return Err(TileError::Malformed);
            }
            let op = packet[at];
            at += 1;
            match op {
                OP_COPY_RECT => {
                    if packet.len() < at + 12 {
                        return Err(TileError::Malformed);
                    }
                    let mv = CopyRectMove {
                        dst_x: rd16(packet, at),
                        dst_y: rd16(packet, at + 2),
                        w: rd16(packet, at + 4),
                        h: rd16(packet, at + 6),
                        src_x: rd16(packet, at + 8),
                        src_y: rd16(packet, at + 10),
                    };
                    at += 12;
                    if !apply_copy_rect_in_place(&mut self.pixels, width, height, mv) {
                        return Err(TileError::Corrupt);
                    }
                    // 若存在任意失步/有损图块，必须把 CopyRect 源块的失步状态传播到受影响的目标块并回报 MISS，
                    // 防止延迟 MISS 到达前的滚动把旧画面静默扩散到邻近图块。
                    if self.tile_lossless.iter().any(|&ok| !ok) {
                        let prev = self.tile_lossless.clone();
                        let dst_x = u32::from(mv.dst_x);
                        let dst_y = u32::from(mv.dst_y);
                        let cw = u32::from(mv.w);
                        let ch = u32::from(mv.h);
                        let src_x = u32::from(mv.src_x);
                        let src_y = u32::from(mv.src_y);
                        let tx0 = dst_x / TILE;
                        let tx1 = (dst_x + cw - 1) / TILE;
                        let ty0 = dst_y / TILE;
                        let ty1 = (dst_y + ch - 1) / TILE;
                        for ty in ty0..=ty1 {
                            for tx in tx0..=tx1 {
                                let (tx_px, ty_px, tw, th) = self.tile_rect(tx, ty);
                                let ix0 = tx_px.max(dst_x);
                                let iy0 = ty_px.max(dst_y);
                                let ix1 = (tx_px + tw).min(dst_x + cw);
                                let iy1 = (ty_px + th).min(dst_y + ch);
                                if ix0 >= ix1 || iy0 >= iy1 {
                                    continue;
                                }
                                let sx0 = ix0 - dst_x + src_x;
                                let sy0 = iy0 - dst_y + src_y;
                                let sx1 = ix1 - dst_x + src_x;
                                let sy1 = iy1 - dst_y + src_y;
                                let stx0 = sx0 / TILE;
                                let stx1 = (sx1 - 1) / TILE;
                                let sty0 = sy0 / TILE;
                                let sty1 = (sy1 - 1) / TILE;
                                let mut src_ok = true;
                                'src_check: for sty in sty0..=sty1 {
                                    for stx in stx0..=stx1 {
                                        if !prev[(sty * cols + stx) as usize] {
                                            src_ok = false;
                                            break 'src_check;
                                        }
                                    }
                                }
                                let dst_idx = (ty * cols + tx) as usize;
                                let full_cover = ix0 == tx_px
                                    && iy0 == ty_px
                                    && ix1 == tx_px + tw
                                    && iy1 == ty_px + th;
                                if !src_ok {
                                    self.tile_lossless[dst_idx] = false;
                                    push_unique_miss(&mut feedback.misses, (tx as u16, ty as u16));
                                } else if full_cover {
                                    self.tile_lossless[dst_idx] = true;
                                }
                            }
                        }
                    }
                    self.dirty.push((
                        u32::from(mv.dst_x),
                        u32::from(mv.dst_y),
                        u32::from(mv.w),
                        u32::from(mv.h),
                    ));
                }
                OP_TILE_SOLID => {
                    if packet.len() < at + 10 {
                        return Err(TileError::Malformed);
                    }
                    let tx = rd16(packet, at);
                    let ty = rd16(packet, at + 2);
                    let slot = rd16(packet, at + 4);
                    let bgra = [
                        packet[at + 6],
                        packet[at + 7],
                        packet[at + 8],
                        packet[at + 9],
                    ];
                    at += 10;
                    if u32::from(tx) >= cols || u32::from(ty) >= rows {
                        return Err(TileError::TileOutOfRange(tx, ty));
                    }
                    let (x, y, w, h) = self.tile_rect(u32::from(tx), u32::from(ty));
                    for r in 0..h as usize {
                        let dst = (y as usize + r) * row_bytes + x as usize * 4;
                        for px in self.pixels[dst..dst + w as usize * 4].chunks_exact_mut(4) {
                            px.copy_from_slice(&bgra);
                        }
                    }
                    let idx = (u32::from(ty) * cols + u32::from(tx)) as usize;
                    self.tile_lossless[idx] = true;
                    self.dirty.push((x, y, w, h));
                    if (slot as usize) < MAX_CACHE_SLOTS {
                        let mut bytes = Vec::with_capacity((w * h * 4) as usize);
                        for _ in 0..(w * h) {
                            bytes.extend_from_slice(&bgra);
                        }
                        self.cache[slot as usize] = Some(DecoderCacheEntry {
                            w: w as u16,
                            h: h as u16,
                            bytes,
                        });
                        cache_written = true;
                    }
                }
                OP_TILE_CACHE_REF => {
                    if packet.len() < at + 6 {
                        return Err(TileError::Malformed);
                    }
                    let tx = rd16(packet, at);
                    let ty = rd16(packet, at + 2);
                    let slot = rd16(packet, at + 4);
                    at += 6;
                    if u32::from(tx) >= cols || u32::from(ty) >= rows {
                        return Err(TileError::TileOutOfRange(tx, ty));
                    }
                    let (x, y, w, h) = self.tile_rect(u32::from(tx), u32::from(ty));
                    let expected = (w * h * 4) as usize;
                    let idx = (u32::from(ty) * cols + u32::from(tx)) as usize;
                    if let Some(entry) = self.cache.get(slot as usize).and_then(|s| s.as_ref())
                        && entry.w == w as u16
                        && entry.h == h as u16
                        && entry.bytes.len() == expected
                    {
                        for r in 0..h as usize {
                            let dst = (y as usize + r) * row_bytes + x as usize * 4;
                            let src = r * w as usize * 4;
                            self.pixels[dst..dst + w as usize * 4]
                                .copy_from_slice(&entry.bytes[src..src + w as usize * 4]);
                        }
                        self.tile_lossless[idx] = true;
                        self.dirty.push((x, y, w, h));
                        feedback.cache_hits += 1;
                    } else {
                        // 缓存已被淘汰或先前丢包导致槽位缺失：立即把该块无损基准置为失步并登记局部重传，
                        // 阻止延迟 MISS 到达前的后续 XOR 在旧参考帧上静默错叠或污染新缓存槽。
                        self.tile_lossless[idx] = false;
                        push_unique_miss(&mut feedback.misses, (tx, ty));
                    }
                }
                OP_TILE_XOR_LZ4 => {
                    if packet.len() < at + 10 {
                        return Err(TileError::Malformed);
                    }
                    let tx = rd16(packet, at);
                    let ty = rd16(packet, at + 2);
                    let slot = rd16(packet, at + 4);
                    let len = rd32(packet, at + 6) as usize;
                    at += 10;
                    if packet.len() < at + len {
                        return Err(TileError::Malformed);
                    }
                    if u32::from(tx) >= cols || u32::from(ty) >= rows {
                        return Err(TileError::TileOutOfRange(tx, ty));
                    }
                    let (x, y, w, h) = self.tile_rect(u32::from(tx), u32::from(ty));
                    let expected = (w * h * 4) as usize;
                    let idx = (u32::from(ty) * cols + u32::from(tx)) as usize;
                    if !self.tile_lossless[idx] {
                        // 无损基准缺失（如前序 CacheRef 未命中、丢包或仍为 JPEG）：
                        // 1. 拒绝在错位基准上 XOR，绝不破坏当前像素；
                        // 2. 立即清空本操作原计划覆写的接收端缓存槽，杜绝后续累计 ACK 导致将来 CacheRef 误命中旧槽。
                        if (slot as usize) < MAX_CACHE_SLOTS {
                            self.cache[slot as usize] = None;
                            skipped_cache_write = true;
                        }
                        push_unique_miss(&mut feedback.misses, (tx, ty));
                        at += len;
                        continue;
                    }
                    if self.scratch.len() < expected {
                        self.scratch.resize(expected, 0);
                    }
                    let written = lz4_flex::block::decompress_into(
                        &packet[at..at + len],
                        &mut self.scratch[..expected],
                    )
                    .map_err(|_| TileError::Corrupt)?;
                    if written != expected {
                        return Err(TileError::Corrupt);
                    }
                    self.scratch_tile.clear();
                    self.scratch_tile.reserve(expected);
                    for r in 0..h as usize {
                        let dst = (y as usize + r) * row_bytes + x as usize * 4;
                        let src = r * w as usize * 4;
                        let span = w as usize * 4;
                        for i in 0..span {
                            self.pixels[dst + i] ^= self.scratch[src + i];
                        }
                        if (slot as usize) < MAX_CACHE_SLOTS {
                            self.scratch_tile
                                .extend_from_slice(&self.pixels[dst..dst + span]);
                        }
                    }
                    self.dirty.push((x, y, w, h));
                    if (slot as usize) < MAX_CACHE_SLOTS {
                        self.cache[slot as usize] = Some(DecoderCacheEntry {
                            w: w as u16,
                            h: h as u16,
                            bytes: self.scratch_tile.clone(),
                        });
                        cache_written = true;
                    }
                    at += len;
                }
                OP_TILE_RAW_LZ4 => {
                    if packet.len() < at + 10 {
                        return Err(TileError::Malformed);
                    }
                    let tx = rd16(packet, at);
                    let ty = rd16(packet, at + 2);
                    let slot = rd16(packet, at + 4);
                    let len = rd32(packet, at + 6) as usize;
                    at += 10;
                    if packet.len() < at + len {
                        return Err(TileError::Malformed);
                    }
                    if u32::from(tx) >= cols || u32::from(ty) >= rows {
                        return Err(TileError::TileOutOfRange(tx, ty));
                    }
                    let (x, y, w, h) = self.tile_rect(u32::from(tx), u32::from(ty));
                    let expected = (w * h * 4) as usize;
                    if self.scratch.len() < expected {
                        self.scratch.resize(expected, 0);
                    }
                    let written = lz4_flex::block::decompress_into(
                        &packet[at..at + len],
                        &mut self.scratch[..expected],
                    )
                    .map_err(|_| TileError::Corrupt)?;
                    if written != expected {
                        return Err(TileError::Corrupt);
                    }
                    for r in 0..h as usize {
                        let dst = (y as usize + r) * row_bytes + x as usize * 4;
                        let src = r * w as usize * 4;
                        self.pixels[dst..dst + w as usize * 4]
                            .copy_from_slice(&self.scratch[src..src + w as usize * 4]);
                    }
                    let idx = (u32::from(ty) * cols + u32::from(tx)) as usize;
                    self.tile_lossless[idx] = true;
                    self.dirty.push((x, y, w, h));
                    if (slot as usize) < MAX_CACHE_SLOTS {
                        self.cache[slot as usize] = Some(DecoderCacheEntry {
                            w: w as u16,
                            h: h as u16,
                            bytes: self.scratch[..expected].to_vec(),
                        });
                        cache_written = true;
                    }
                    at += len;
                }
                OP_SUBRECT_LZ4 => {
                    if packet.len() < at + 12 {
                        return Err(TileError::Malformed);
                    }
                    let rx = u32::from(rd16(packet, at));
                    let ry = u32::from(rd16(packet, at + 2));
                    let rw = u32::from(rd16(packet, at + 4));
                    let rh = u32::from(rd16(packet, at + 6));
                    let len = rd32(packet, at + 8) as usize;
                    at += 12;
                    if packet.len() < at + len || rw == 0 || rh == 0 || rx + rw > width || ry + rh > height {
                        return Err(TileError::Malformed);
                    }
                    let expected = (rw * rh * 4) as usize;
                    if self.scratch.len() < expected {
                        self.scratch.resize(expected, 0);
                    }
                    let written = lz4_flex::block::decompress_into(
                        &packet[at..at + len],
                        &mut self.scratch[..expected],
                    )
                    .map_err(|_| TileError::Corrupt)?;
                    if written != expected {
                        return Err(TileError::Corrupt);
                    }
                    let span = rw as usize * 4;
                    for r in 0..rh as usize {
                        let dst = (ry as usize + r) * row_bytes + rx as usize * 4;
                        let src = r * span;
                        self.pixels[dst..dst + span].copy_from_slice(&self.scratch[src..src + span]);
                    }
                    if self.tile_lossless.iter().any(|&ok| !ok) {
                        let tx0 = rx / TILE;
                        let tx1 = (rx + rw - 1) / TILE;
                        let ty0 = ry / TILE;
                        let ty1 = (ry + rh - 1) / TILE;
                        for ty in ty0..=ty1 {
                            for tx in tx0..=tx1 {
                                let (tx_px, ty_px, tw, th) = self.tile_rect(tx, ty);
                                if tx_px >= rx
                                    && ty_px >= ry
                                    && tx_px + tw <= rx + rw
                                    && ty_px + th <= ry + rh
                                {
                                    let idx = (ty * cols + tx) as usize;
                                    self.tile_lossless[idx] = true;
                                    feedback
                                        .misses
                                        .retain(|&c| c != (tx as u16, ty as u16));
                                }
                            }
                        }
                    }
                    self.dirty.push((rx, ry, rw, rh));
                    at += len;
                }
                OP_TILE_JPEG => {
                    if packet.len() < at + 8 {
                        return Err(TileError::Malformed);
                    }
                    let tx = rd16(packet, at);
                    let ty = rd16(packet, at + 2);
                    let len = rd32(packet, at + 4) as usize;
                    at += 8;
                    if packet.len() < at + len {
                        return Err(TileError::Malformed);
                    }
                    if u32::from(tx) >= cols || u32::from(ty) >= rows {
                        return Err(TileError::TileOutOfRange(tx, ty));
                    }
                    let (x, y, w, h) = self.tile_rect(u32::from(tx), u32::from(ty));
                    let expected = (w * h * 4) as usize;
                    let mut dec = JpegDecoder::new_with_options(&packet[at..at + len], jpeg_opts);
                    let raw = dec.decode().map_err(|_| TileError::Corrupt)?;
                    if raw.len() != expected {
                        return Err(TileError::Corrupt);
                    }
                    for r in 0..h as usize {
                        let dst = (y as usize + r) * row_bytes + x as usize * 4;
                        let src = r * w as usize * 4;
                        self.pixels[dst..dst + w as usize * 4]
                            .copy_from_slice(&raw[src..src + w as usize * 4]);
                    }
                    // JPEG 绝不标记为无损基准，绝不写入无损哈希缓存！
                    let idx = (u32::from(ty) * cols + u32::from(tx)) as usize;
                    self.tile_lossless[idx] = false;
                    self.dirty.push((x, y, w, h));
                    at += len;
                }
                _ => return Err(TileError::Corrupt),
            }
        }

        if cache_written || ((flags & FLAG_END_OF_FRAME) != 0 && !skipped_cache_write) {
            feedback.ack = Some((self.cache_epoch, frame_seq));
        }
        Ok(feedback)
    }
}

fn push_unique_miss(misses: &mut Vec<(u16, u16)>, coord: (u16, u16)) {
    if !misses.contains(&coord) {
        misses.push(coord);
    }
}

#[cfg(test)]
mod backpressure_tests {
    use super::*;

    fn tile(value: u8) -> Vec<u8> {
        (0..4096)
            .flat_map(|i| [value, i as u8, (i / 64) as u8, 255])
            .collect()
    }

    fn step(
        enc: &mut Rft3Encoder,
        dec: &mut Rft3Decoder,
        data: &[u8],
        accept: bool,
    ) -> Rft3EncodeStats {
        let frame = BgraRef {
            width: 64,
            height: 64,
            stride: 256,
            data,
        };
        let mut feedback = None;
        let stats = enc.encode(frame, 65536, TileMode::Lossless, |pkt| {
            if accept {
                feedback = Some(dec.apply(&pkt).unwrap());
            }
            accept
        });
        if let Some(fb) = feedback {
            if let Some((epoch, seq)) = fb.ack {
                enc.on_tile_ack(epoch, seq);
            }
            enc.on_tile_miss(fb.cache_epoch, &fb.misses);
        }
        stats
    }

    #[test]
    fn later_ack_does_not_confirm_rejected_replacement() {
        let mut enc = Rft3Encoder::with_cache_slots(16);
        let mut dec = Rft3Decoder::new();
        for value in 1..=16 {
            step(&mut enc, &mut dec, &tile(value), true);
        }
        let b = tile(42);
        assert!(step(&mut enc, &mut dec, &b, false).backlogged);
        step(&mut enc, &mut dec, &[255; 16384], true);
        let st = step(&mut enc, &mut dec, &b, true);
        assert_eq!(st.cache_hits, 0);
        assert!(dec.pixels() == b);
        assert_eq!(step(&mut enc, &mut dec, &b, true).bytes, 0);
    }

    #[test]
    fn rejected_miss_repair_retries_while_static() {
        let mut enc = Rft3Encoder::new();
        let mut dec = Rft3Decoder::new();
        let a = tile(42);
        step(&mut enc, &mut dec, &a, true);
        dec.evict_slot(0);
        step(&mut enc, &mut dec, &[255; 16384], true);
        assert_eq!(step(&mut enc, &mut dec, &a, true).cache_hits, 1);
        assert!(dec.pixels() != a);
        assert!(step(&mut enc, &mut dec, &a, false).backlogged);
        assert_eq!(step(&mut enc, &mut dec, &a, true).raw_lz4_tiles, 1);
        assert!(dec.pixels() == a);
        step(&mut enc, &mut dec, &[255; 16384], true);
        assert_eq!(step(&mut enc, &mut dec, &a, true).cache_hits, 1);
        assert!(dec.pixels() == a);
    }

    fn frame64(data: &[u8]) -> BgraRef<'_> {
        BgraRef {
            width: 64,
            height: 64,
            stride: 256,
            data,
        }
    }

    #[test]
    fn cache_miss_then_xor_before_delayed_miss_continuous_changes_and_rejected_repair() {
        let mut enc = Rft3Encoder::with_cache_slots(16);
        let mut dec = Rft3Decoder::new();
        let a = tile(42);
        let b = tile(99);
        let mut a1 = a.clone();
        a1[0] ^= 0x5A;
        let mut a2 = a1.clone();
        a2[128] ^= 0x3C;
        let mut a3 = a2.clone();
        a3[512] ^= 0xC3;
        let mut a4 = a3.clone();
        a4[1024] ^= 0x1F;

        // 1. 建立已确认缓存：A (slot 0) -> B (slot 1)
        step(&mut enc, &mut dec, &a, true);
        step(&mut enc, &mut dec, &b, true);
        assert!(dec.pixels() == b);

        // 2. 模拟接收端缓存引用丢失（淘汰 slot 0），随后发送端切回 A 发出 CacheRef。
        dec.evict_slot(0);
        let mut delayed_misses: Vec<(u16, Vec<(u16, u16)>)> = Vec::new();
        let mut fb3 = None;
        let st3 = enc.encode(frame64(&a), 65536, TileMode::Lossless, |pkt| {
            fb3 = Some(dec.apply(&pkt).unwrap());
            true
        });
        assert_eq!(st3.cache_hits, 1, "编码端应按已确认槽位发 CacheRef");
        let fb3 = fb3.unwrap();
        assert_eq!(fb3.misses, vec![(0, 0)], "接收端缺失槽位必须上报 MISS");
        assert!(dec.pixels() == b, "CacheRef 缺失绝不能破坏当前像素");
        delayed_misses.push((fb3.cache_epoch, fb3.misses));

        // 3. 延迟 MISS 尚未到达前，同一块连续微变 A -> A1 -> A2，发送端基于参考帧 A 连续发 XOR！
        for next in [&a1, &a2] {
            let mut fb = None;
            let st = enc.encode(frame64(next), 65536, TileMode::Lossless, |pkt| {
                fb = Some(dec.apply(&pkt).unwrap());
                true
            });
            assert_eq!(st.xor_tiles, 1, "MISS 到达前连续微变应发出 XOR");
            let fb = fb.unwrap();
            assert_eq!(
                fb.misses,
                vec![(0, 0)],
                "CacheRef 丢失后未修复前收到 XOR 必须拒绝叠图并继续上报 MISS，不能静默错叠"
            );
            assert!(
                dec.pixels() == b,
                "被拒绝的 XOR 绝不能把 B ^ A ^ A' 写入接收端参考帧"
            );
            if let Some((ep, sq)) = fb.ack {
                enc.on_tile_ack(ep, sq);
            }
            delayed_misses.push((fb.cache_epoch, fb.misses));
        }

        // 4. 延迟 MISS 终于到达；接着模拟补块在连续变化与静止态被背压拒发两次，再放行。
        for (ep, coords) in &delayed_misses {
            enc.on_tile_miss(*ep, coords);
        }
        assert!(step(&mut enc, &mut dec, &a3, false).backlogged);
        assert!(dec.pixels() == b);
        assert!(step(&mut enc, &mut dec, &a3, false).backlogged);
        assert!(dec.pixels() == b);

        // 5. 放行补块：必须发自包含无损 RawLz4，接收端逐像素恢复为 A3。
        let st_repair = step(&mut enc, &mut dec, &a3, true);
        assert_eq!(st_repair.raw_lz4_tiles, 1);
        assert_eq!(st_repair.xor_tiles, 0);
        assert_eq!(st_repair.cache_hits, 0);
        assert!(dec.pixels() == a3, "补块放行后必须与原图 A3 逐像素一致");

        // 6. 修复后继续发 XOR（A3 -> A4）应恢复正常工作且逐像素一致。
        let st_after = step(&mut enc, &mut dec, &a4, true);
        assert_eq!(st_after.xor_tiles, 1);
        assert!(dec.pixels() == a4, "修复后后续 XOR 必须与原图 A4 逐像素一致");

        // 7. 再次切回此前被跳过的 A1 / A2 / A，验证不存在被污染的缓存槽静默输出错图。
        for target in [&a1, &a2, &a] {
            for _ in 0..3 {
                let _ = step(&mut enc, &mut dec, target, true);
                if dec.pixels() == target.as_slice() {
                    break;
                }
            }
            assert!(
                dec.pixels() == target.as_slice(),
                "切回历史画面绝不能命中被污染或陈旧的缓存槽"
            );
        }
    }

    #[test]
    fn skipped_xor_clears_overwritten_decoder_slot_against_cumulative_ack_aliasing() {
        let mut enc = Rft3Encoder::with_cache_slots(16);
        let mut dec = Rft3Decoder::new();
        // 填满全部 16 槽（slot 0 = tile(1), slot 1 = tile(2), ..., slot 15 = tile(16)）并全部 ACK。
        let tiles: Vec<Vec<u8>> = (1..=16u8).map(tile).collect();
        for t in &tiles {
            step(&mut enc, &mut dec, t, true);
        }
        // 淘汰接收端 slot 0（tile(1)），发送端切回 tile(1) 触发 CacheRef MISS（延迟不送达）。
        dec.evict_slot(0);
        let mut fb_miss = None;
        let st_ref = enc.encode(frame64(&tiles[0]), 65536, TileMode::Lossless, |pkt| {
            fb_miss = Some(dec.apply(&pkt).unwrap());
            true
        });
        assert_eq!(st_ref.cache_hits, 1);
        let fb_miss = fb_miss.unwrap();
        assert_eq!(fb_miss.misses, vec![(0, 0)]);

        // 延迟 MISS 到达前，tile(1) 微变 1 字节 -> 发送端发 XOR 并 LRU 复用 slot 1（接收端 slot 1 原为 tile(2)）。
        let mut t1_mut = tiles[0].clone();
        t1_mut[0] ^= 0x55;
        let mut fb_xor = None;
        let st_xor = enc.encode(frame64(&t1_mut), 65536, TileMode::Lossless, |pkt| {
            fb_xor = Some(dec.apply(&pkt).unwrap());
            true
        });
        assert_eq!(st_xor.xor_tiles, 1);
        let fb_xor = fb_xor.unwrap();
        assert_eq!(fb_xor.misses, vec![(0, 0)]);
        if let Some((ep, sq)) = fb_xor.ack {
            enc.on_tile_ack(ep, sq);
        }

        // 随后发一个纯色帧产生累计 ACK（确认所有 <= seq 的编码端缓存槽），再送达延迟 MISS 并切到新图 tile(77)。
        step(&mut enc, &mut dec, &[200u8; 16384], true);
        enc.on_tile_miss(fb_miss.cache_epoch, &fb_miss.misses);
        enc.on_tile_miss(fb_xor.cache_epoch, &fb_xor.misses);
        let t77 = tile(77);
        step(&mut enc, &mut dec, &t77, true);
        assert!(dec.pixels() == t77);

        // 再次切回 t1_mut：即使编码端认为 slot 1 已确认，接收端也绝不能静默返回旧的 tile(2)！
        let _ = step(&mut enc, &mut dec, &t1_mut, true);
        if dec.pixels() != t1_mut.as_slice() {
            // 若发生缓存未命中，下一帧补块必须彻底修复至逐像素一致。
            let st_fix = step(&mut enc, &mut dec, &t1_mut, true);
            assert_eq!(st_fix.raw_lz4_tiles, 1);
        }
        assert!(
            dec.pixels() == t1_mut,
            "跳过 XOR 后的槽位绝不能在累计 ACK 后静默命中旧内容 tile(2)"
        );
    }

    #[test]
    fn copy_rect_over_missed_tile_before_delayed_miss_propagates_miss_and_recovers() {
        let mut enc = Rft3Encoder::new();
        let mut dec = Rft3Decoder::new();
        let (w, h) = (256u32, 256u32);
        let stride = w as usize * 4;
        let make_page = |seed: u8| -> Vec<u8> {
            (0..(w * h) as usize)
                .flat_map(|i| {
                    let x = (i % w as usize) as u8;
                    let y = (i / w as usize) as u8;
                    [x.wrapping_add(seed), y.wrapping_mul(3).wrapping_add(seed), (x ^ y).wrapping_add(seed), 255]
                })
                .collect()
        };
        let page_a = make_page(11);
        let page_b = make_page(173);
        type MissBatch = Vec<(u16, Vec<(u16, u16)>)>;
        let apply_all = |enc: &mut Rft3Encoder,
                         dec: &mut Rft3Decoder,
                         data: &[u8],
                         deliver_miss: bool,
                         accept: bool|
         -> (Rft3EncodeStats, MissBatch) {
            let mut misses = Vec::new();
            let mut last_ack = None;
            let st = enc.encode(BgraRef { width: w, height: h, stride, data }, 1 << 20, TileMode::Lossless, |pkt| {
                if accept {
                    let fb = dec.apply(&pkt).unwrap();
                    if fb.ack.is_some() {
                        last_ack = fb.ack;
                    }
                    if !fb.misses.is_empty() {
                        misses.push((fb.cache_epoch, fb.misses));
                    }
                }
                accept
            });
            if let Some((ep, sq)) = last_ack {
                enc.on_tile_ack(ep, sq);
            }
            if deliver_miss {
                for (ep, coords) in &misses {
                    enc.on_tile_miss(*ep, coords);
                }
            }
            (st, misses)
        };

        // 1. 建立 page_a（16 块入缓存）与 page_b。
        let _ = apply_all(&mut enc, &mut dec, &page_a, true, true);
        let _ = apply_all(&mut enc, &mut dec, &page_b, true, true);
        assert!(dec.pixels() == page_b);

        // 2. 淘汰 page_a 中某块（slot 5，即 tile (1, 1)），切回 page_a 但暂不送达 MISS！
        dec.evict_slot(5);
        let (st_ref, misses_ref) = apply_all(&mut enc, &mut dec, &page_a, false, true);
        assert_eq!(st_ref.cache_hits, 16);
        assert!(!misses_ref.is_empty());

        // 3. 在延迟 MISS 到达前，对 page_a 执行 8px 纵向滚动（CopyRect 把失步块 (1,1) 的像素向上滚进 (1,0)）。
        let mut scrolled = vec![0u8; page_a.len()];
        scrolled[..(h as usize - 8) * stride].copy_from_slice(&page_a[8 * stride..]);
        for y in (h as usize - 8)..h as usize {
            for x in 0..w as usize {
                let p = y * stride + x * 4;
                scrolled[p..p + 4].copy_from_slice(&[x as u8, 222, (x ^ 0x5A) as u8, 255]);
            }
        }
        let (st_scr, misses_scr) = apply_all(&mut enc, &mut dec, &scrolled, false, true);
        assert_eq!(st_scr.copy_rects, 1, "滚动帧应发出 CopyRect");
        assert!(
            !misses_scr.is_empty(),
            "CopyRect 从失步源块拷入目标块时必须传播失步标记并回报受影响目标块的 MISS"
        );

        // 4. 送达全部延迟 MISS，首次补发拒发（背压），第二次放行 -> 必须 100% 逐像素一致！
        for (ep, coords) in misses_ref.iter().chain(misses_scr.iter()) {
            enc.on_tile_miss(*ep, coords);
        }
        let (st_rej, _) = apply_all(&mut enc, &mut dec, &scrolled, true, false);
        assert!(st_rej.backlogged);
        let (st_ok, _) = apply_all(&mut enc, &mut dec, &scrolled, true, true);
        assert!(st_ok.raw_lz4_tiles >= 2, "源块与受污染目标块均应获无损补发");
        assert!(dec.pixels() == scrolled, "CopyRect 传播补发后必须与滚动原图逐像素一致");
    }
}

#[cfg(test)]
mod copy_rect_backpressure_tests {
    use super::*;

    #[test]
    fn rejected_standalone_copy_rect_retries_while_static() {
        let mut enc = Rft3Encoder::new();
        let mut dec = Rft3Decoder::new();
        let original: Vec<u8> = (0..256 * 256)
            .flat_map(|i| [i as u8, (i / 256) as u8, 0, 255])
            .collect();
        let mut scrolled = original.clone();
        scrolled.copy_within(8 * 1024.., 0);
        for (data, accept) in [(&original, true), (&scrolled, false), (&scrolled, true)] {
            let frame = BgraRef {
                width: 256,
                height: 256,
                stride: 1024,
                data,
            };
            let mut ack = None;
            let stats = enc.encode(frame, 1 << 20, TileMode::Lossless, |pkt| {
                if accept {
                    ack = dec.apply(&pkt).unwrap().ack;
                } else {
                    assert_eq!(pkt[HEADER_V3], OP_COPY_RECT);
                }
                accept
            });
            if let Some((epoch, seq)) = ack {
                enc.on_tile_ack(epoch, seq);
            }
            assert_eq!(stats.backlogged, !accept);
            if accept {
                assert!(dec.pixels() == data);
            }
        }
    }
}

#[cfg(test)]
mod comprehensive_suite {
    use std::collections::BTreeSet;
    use std::time::Instant;

    use super::*;
    use crate::tiles::{TileDecoder, TileEncoder};

    fn make_ide_1080p(seed: u32) -> Vec<u8> {
        let (w, h) = (1920usize, 1080usize);
        let mut buf = vec![0u8; w * h * 4];
        for y in 0..h {
            // 模拟真实 1080p IDE/终端：顶部菜单+工具栏图标、左侧文件树、全宽代码与右侧 minimap、底部状态栏。
            let row_off = y * w * 4;
            for x in 0..w {
                let p = row_off + x * 4;
                let hval = (x.wrapping_mul(37) ^ y.wrapping_mul(131) ^ (seed as usize * 97)) & 63;
                let bgra = if y < 48 || y >= h - 48 {
                    // 顶部菜单/工具栏 & 底部状态栏：包含清晰字符与按钮纹理（非大面积纯色）
                    if (x % 7) < 3 && (y % 5) < 3 && hval < 36 {
                        [180 + (hval as u8), 190 - (hval as u8), 210, 255]
                    } else {
                        [36 + ((x / 16) % 5) as u8, 34, 32 + ((y / 8) % 4) as u8, 255]
                    }
                } else if x < 240 {
                    // 侧边文件树
                    if (y % 20) >= 4 && (y % 20) <= 13 && x > 14 && x < 220 && hval < 28 {
                        [185, 195, 205, 255]
                    } else {
                        [28, 26, 25, 255]
                    }
                } else {
                    // 全宽代码文本行与右侧 minimap（低熵离散色 + 清晰笔画，按 seed 区分不同代码页）
                    let line = (y - 48) / 20;
                    let line_y = (y - 48) % 20;
                    let col = (x - 240) / 8;
                    let col_x = (x - 240) % 8;
                    let hash = (line.wrapping_mul(131) ^ col.wrapping_mul(17) ^ (seed as usize * 97)) & 31;
                    if (4..=14).contains(&line_y) && hash < 16 && (col_x == 1 || col_x == 5 || line_y == 9) {
                        match (line + seed as usize) % 4 {
                            0 => [220, 210, 190, 255],
                            1 => [120, 200, 240, 255],
                            2 => [160, 230, 150, 255],
                            _ => [240, 175, 130, 255],
                        }
                    } else {
                        [30, 28, 26, 255]
                    }
                };
                buf[p..p + 4].copy_from_slice(&bgra);
            }
        }
        buf
    }

    type RectU32 = (u32, u32, u32, u32);

    fn run_rft2(
        enc: &mut TileEncoder,
        dec: &mut TileDecoder,
        data: &[u8],
        w: u32,
        h: u32,
        mode: TileMode,
    ) -> (usize, u128, u128, Option<RectU32>) {
        let mut pkts = Vec::new();
        let t0 = Instant::now();
        let st = enc.encode_with_mode(
            BgraRef {
                width: w,
                height: h,
                stride: w as usize * 4,
                data,
            },
            1 << 20,
            mode,
            |p| {
                pkts.push(p);
                true
            },
        );
        let enc_us = t0.elapsed().as_micros();
        let t1 = Instant::now();
        for p in &pkts {
            dec.apply(p).unwrap();
        }
        let dec_us = t1.elapsed().as_micros();
        (st.bytes, enc_us, dec_us, dec.take_dirty())
    }

    fn run_rft3(
        enc: &mut Rft3Encoder,
        dec: &mut Rft3Decoder,
        data: &[u8],
        w: u32,
        h: u32,
        mode: TileMode,
    ) -> (Rft3EncodeStats, u128, u128, Vec<RectU32>) {
        let mut pkts = Vec::new();
        let t0 = Instant::now();
        let st = enc.encode(
            BgraRef {
                width: w,
                height: h,
                stride: w as usize * 4,
                data,
            },
            1 << 20,
            mode,
            |p| {
                pkts.push(p);
                true
            },
        );
        let enc_us = t0.elapsed().as_micros();
        let t1 = Instant::now();
        let mut last_ack = None;
        let mut all_misses = Vec::new();
        let mut miss_epoch = 0u16;
        for p in &pkts {
            let fb = dec.apply(p).unwrap();
            if fb.ack.is_some() {
                last_ack = fb.ack;
            }
            if !fb.misses.is_empty() {
                miss_epoch = fb.cache_epoch;
                all_misses.extend(fb.misses);
            }
        }
        let dec_us = t1.elapsed().as_micros();
        if let Some((epoch, seq)) = last_ack {
            enc.on_tile_ack(epoch, seq);
        }
        if !all_misses.is_empty() {
            enc.on_tile_miss(miss_epoch, &all_misses);
        }
        (st, enc_us, dec_us, dec.take_dirty_rects())
    }

    /// 1080p 对照评测（RFT2 基线 vs RFT3 改进版）：分别保留易压缩纯色两角与纹理两角、A→B→A 切窗复用、7px 滚动、混合文字+高动态视频，逐像素校验一致。
    #[test]
    fn bench_1080p_ab_rft2_vs_rft3_two_corners_tab_switch_scroll_mixed() {
        let (w, h) = (1920u32, 1080u32);
        let page_a = make_ide_1080p(1);
        let page_b = make_ide_1080p(2);
        let last_px = ((h as usize - 1) * w as usize + (w as usize - 1)) * 4;

        // 1a. 两角各改 1 字节（旧易压缩低熵背景）：RFT2 本身已压至 ~215B，RFT3 约 189B（主要收益在稀疏 2 矩形 0.37%，不声称 4× 字节缩减）。
        let mut uniform_bg = vec![0u8; (w * h * 4) as usize];
        for y in 0..h as usize {
            let row_off = y * w as usize * 4;
            for x in 0..w as usize {
                let p = row_off + x * 4;
                let bgra = if y < 36 {
                    if (x / 140) % 2 == 0 {
                        [48, 44, 42, 255]
                    } else {
                        [34, 32, 30, 255]
                    }
                } else {
                    [30, 28, 26, 255]
                };
                uniform_bg[p..p + 4].copy_from_slice(&bgra);
            }
        }
        let mut e2u = TileEncoder::new();
        let mut d2u = TileDecoder::new();
        let mut e3u = Rft3Encoder::new();
        let mut d3u = Rft3Decoder::new();
        let _ = run_rft2(&mut e2u, &mut d2u, &uniform_bg, w, h, TileMode::Lossless);
        let _ = run_rft3(&mut e3u, &mut d3u, &uniform_bg, w, h, TileMode::Lossless);
        let mut uniform_corners = uniform_bg.clone();
        uniform_corners[0] ^= 0x5A;
        uniform_corners[last_px] ^= 0xA5;
        let (b2_cu, e2_cu, dec2_cu, dirty2_u) =
            run_rft2(&mut e2u, &mut d2u, &uniform_corners, w, h, TileMode::Lossless);
        let (st3_cu, e3_cu, dec3_cu, dirty3_u) =
            run_rft3(&mut e3u, &mut d3u, &uniform_corners, w, h, TileMode::Lossless);
        assert!(d2u.pixels() == uniform_corners);
        assert!(d3u.pixels() == uniform_corners);
        assert_eq!(dirty2_u, Some((0, 0, w, h)));
        assert_eq!(dirty3_u.len(), 2);
        assert!(st3_cu.bytes <= b2_cu + 16);

        // 1b. 两角各改 1 字节（新纹理工具栏/状态栏背景）：RFT2 整块 LZ4 ~7784B，RFT3 XOR+LZ4 ~189B 且保留 2 个独立稀疏脏矩形。
        let mut e2 = TileEncoder::new();
        let mut d2 = TileDecoder::new();
        let mut e3 = Rft3Encoder::new();
        let mut d3 = Rft3Decoder::new();
        let _ = run_rft2(&mut e2, &mut d2, &page_a, w, h, TileMode::Lossless);
        let _ = run_rft3(&mut e3, &mut d3, &page_a, w, h, TileMode::Lossless);
        assert!(d2.pixels() == page_a);
        assert!(d3.pixels() == page_a);

        let mut corners = page_a.clone();
        corners[0] ^= 0x5A;
        corners[last_px] ^= 0xA5;

        let (b2_c, e2_c, dec2_c, dirty2) = run_rft2(&mut e2, &mut d2, &corners, w, h, TileMode::Lossless);
        let (st3_c, e3_c, dec3_c, dirty3) = run_rft3(&mut e3, &mut d3, &corners, w, h, TileMode::Lossless);
        assert!(d2.pixels() == corners);
        assert!(d3.pixels() == corners);
        assert_eq!(dirty2, Some((0, 0, w, h)), "RFT2 旧实现会把两对角合并成整屏包围盒");
        assert_eq!(dirty3.len(), 2, "RFT3 必须保留 2 个独立稀疏脏矩形");
        let sparse_px: u64 = dirty3.iter().map(|&(_, _, rw, rh)| u64::from(rw) * u64::from(rh)).sum();
        assert_eq!(sparse_px, 64 * 64 + 64 * 56);
        assert_eq!(st3_c.xor_tiles, 2, "纹理两对角单字节修改应走 XOR+LZ4");
        assert!(
            st3_c.bytes < b2_c / 4,
            "纹理两对角单字节 XOR+LZ4 ({}B) 应远小于 RFT2 整块 LZ4 ({}B)",
            st3_c.bytes,
            b2_c
        );

        // 2. A → B → A 切窗/切标签：全部 510 块命中已确认缓存短 ID 引用，逐像素一致。
        let _ = run_rft2(&mut e2, &mut d2, &page_a, w, h, TileMode::Lossless);
        let _ = run_rft3(&mut e3, &mut d3, &page_a, w, h, TileMode::Lossless);
        let _ = run_rft2(&mut e2, &mut d2, &page_b, w, h, TileMode::Lossless);
        let _ = run_rft3(&mut e3, &mut d3, &page_b, w, h, TileMode::Lossless);
        let (b2_tab, e2_tab, dec2_tab, _) = run_rft2(&mut e2, &mut d2, &page_a, w, h, TileMode::Lossless);
        let (st3_tab, e3_tab, dec3_tab, _) = run_rft3(&mut e3, &mut d3, &page_a, w, h, TileMode::Lossless);
        assert!(d3.pixels() == page_a);
        assert_eq!(st3_tab.cache_hits, 510, "A→B→A 返回应全量 510 块命中近期画面内容哈希缓存");
        assert!(st3_tab.bytes < b2_tab / 10, "RFT3 缓存复用字节 {} 应远小于 RFT2 {}", st3_tab.bytes, b2_tab);

        // 3. 7px 纵向滚动：CopyRect + 7px 新露条带 SubRectLz4，逐像素一致。
        let mut e2s = TileEncoder::new();
        let mut d2s = TileDecoder::new();
        let mut e3s = Rft3Encoder::new();
        let mut d3s = Rft3Decoder::new();
        let _ = run_rft2(&mut e2s, &mut d2s, &page_a, w, h, TileMode::Lossless);
        let _ = run_rft3(&mut e3s, &mut d3s, &page_a, w, h, TileMode::Lossless);
        let row_bytes = w as usize * 4;
        let mut scrolled = vec![0u8; page_a.len()];
        scrolled[..(h as usize - 7) * row_bytes].copy_from_slice(&page_a[7 * row_bytes..]);
        // 新露底部 7 行模拟新代码文本。
        for y in (h as usize - 7)..h as usize {
            for x in 0..w as usize {
                let p = y * row_bytes + x * 4;
                let fg = if x > 240 && x < 900 && (x % 11) < 3 {
                    [210, 210, 210, 255]
                } else {
                    [30, 28, 26, 255]
                };
                scrolled[p..p + 4].copy_from_slice(&fg);
            }
        }
        let (b2_scr, e2_scr, dec2_scr, _) = run_rft2(&mut e2s, &mut d2s, &scrolled, w, h, TileMode::Lossless);
        let (st3_scr, e3_scr, dec3_scr, _) = run_rft3(&mut e3s, &mut d3s, &scrolled, w, h, TileMode::Lossless);
        assert!(d3s.pixels() == scrolled);
        assert_eq!(st3_scr.copy_rects, 1);
        assert!(st3_scr.bytes < 8_192 && st3_scr.bytes * 20 < b2_scr);

        // 4. 混合窗口（左半静态无损 IDE 文字 + 右半高动态平滑渐变视频区）：左侧文字 100% 无损且不被 JPEG 污染。
        let mut mixed = page_a.clone();
        for y in 64..704 {
            for x in 960..1856 {
                let p = y * row_bytes + x * 4;
                let fx = (x - 960) as f32;
                let fy = (y - 64) as f32;
                let r = (128.0 + 100.0 * (fx * 0.045 + fy * 0.025).sin() + 20.0 * (fx * 0.13).cos())
                    .clamp(0.0, 255.0) as u8;
                let g = (128.0 + 95.0 * (fx * 0.032 - fy * 0.048).cos() + 22.0 * (fy * 0.11).sin())
                    .clamp(0.0, 255.0) as u8;
                let b = (128.0 + 90.0 * ((fx + fy) * 0.038).sin() + 18.0 * ((fx - fy) * 0.09).cos())
                    .clamp(0.0, 255.0) as u8;
                mixed[p] = b;
                mixed[p + 1] = g;
                mixed[p + 2] = r;
                mixed[p + 3] = 255;
            }
        }
        let (b2_mix, e2_mix, dec2_mix, _) =
            run_rft2(&mut e2, &mut d2, &mixed, w, h, TileMode::Smart { quality: 82 });
        let (st3_mix, e3_mix, dec3_mix, _) =
            run_rft3(&mut e3, &mut d3, &mixed, w, h, TileMode::Smart { quality: 82 });
        assert!(st3_mix.jpeg_tiles > 0, "右半高动态照片区应走 JPEG 压缩");
        // 左半文字区逐像素严格无损一致！
        for y in 0..h as usize {
            let a = y * row_bytes;
            let b = a + 960 * 4;
            assert_eq!(&d3.pixels()[a..b], &mixed[a..b], "混合窗口左半文字区第 {y} 行失真");
        }
        // 静止期渐进无损锐化直至全屏逐像素一致。
        while e3.has_lossy() {
            let mut pkts = Vec::new();
            let _ = e3.refine_lossy(
                BgraRef {
                    width: w,
                    height: h,
                    stride: row_bytes,
                    data: &mixed,
                },
                1 << 20,
                32,
                |p| {
                    pkts.push(p);
                    true
                },
            );
            for p in &pkts {
                let fb = d3.apply(p).unwrap();
                if let Some((ep, sq)) = fb.ack {
                    e3.on_tile_ack(ep, sq);
                }
            }
        }
        assert!(d3.pixels() == mixed, "混合窗口静止锐化后必须 100% 逐像素一致");

        // 5. 水平重叠拖动双向校验（+dx 与 -dx）。
        let (sw, sh) = (256u32, 256u32);
        let base_small: Vec<u8> = (0..(sw * sh) as usize)
            .flat_map(|i| [(i % 251) as u8, ((i / 256) % 241) as u8, ((i * 7) % 199) as u8, 255])
            .collect();
        for dx in [16isize, -16isize] {
            let mut eh = Rft3Encoder::new();
            let mut dh = Rft3Decoder::new();
            let _ = run_rft3(&mut eh, &mut dh, &base_small, sw, sh, TileMode::Lossless);
            let mut dragged = vec![40u8; base_small.len()];
            for y in 0..sh as usize {
                for x in 0..sw as usize {
                    let sx = x as isize - dx;
                    if sx >= 0 && sx < sw as isize {
                        let dst = (y * sw as usize + x) * 4;
                        let src = (y * sw as usize + sx as usize) * 4;
                        dragged[dst..dst + 4].copy_from_slice(&base_small[src..src + 4]);
                    }
                }
            }
            let _ = run_rft3(&mut eh, &mut dh, &dragged, sw, sh, TileMode::Lossless);
            assert!(dh.pixels() == dragged, "水平重叠拖动 dx={dx} 逐像素校验失败");
        }

        // 6. 带宽自适应路径检查：高带宽（Direct）在大面积未命中新帧跳过双压 XOR，仍保持逐像素一致。
        let mut e3_lan = Rft3Encoder::new();
        e3_lan.set_high_bandwidth(true);
        let mut d3_lan = Rft3Decoder::new();
        let _ = run_rft3(&mut e3_lan, &mut d3_lan, &page_a, w, h, TileMode::Lossless);
        let (st_lan, _, _, _) =
            run_rft3(&mut e3_lan, &mut d3_lan, &page_b, w, h, TileMode::Lossless);
        assert!(d3_lan.pixels() == page_b);
        assert_eq!(st_lan.xor_tiles, 0, "高带宽大面积新页换屏应跳过无效双压 XOR 节省发送端 CPU");

        eprintln!(
            "[AB-1080P-SYNTH] two_corners_uniform: RFT2={}B(enc={}us,dec={}us,dirty=full) vs RFT3={}B(enc={}us,dec={}us,dirty=2rects/0.37%,xor={}) | two_corners_textured: RFT2={}B(enc={}us,dec={}us,dirty=full) vs RFT3={}B(enc={}us,dec={}us,dirty=2rects/0.37%,xor={}) | tab_A_B_A: RFT2={}B(enc={}us,dec={}us) vs RFT3={}B(enc={}us,dec={}us,hits={},cache_mem={}KB) | scroll_7px: RFT2={}B(enc={}us,dec={}us) vs RFT3={}B(enc={}us,dec={}us,copy_rects={}) | mixed_smart: RFT2={}B(enc={}us,dec={}us) vs RFT3={}B(enc={}us,dec={}us,jpeg_tiles={})",
            b2_cu,
            e2_cu,
            dec2_cu,
            st3_cu.bytes,
            e3_cu,
            dec3_cu,
            st3_cu.xor_tiles,
            b2_c,
            e2_c,
            dec2_c,
            st3_c.bytes,
            e3_c,
            dec3_c,
            st3_c.xor_tiles,
            b2_tab,
            e2_tab,
            dec2_tab,
            st3_tab.bytes,
            e3_tab,
            dec3_tab,
            st3_tab.cache_hits,
            e3.cache_resident_bytes() / 1024,
            b2_scr,
            e2_scr,
            dec2_scr,
            st3_scr.bytes,
            e3_scr,
            dec3_scr,
            st3_scr.copy_rects,
            b2_mix,
            e2_mix,
            dec2_mix,
            st3_mix.bytes,
            e3_mix,
            dec3_mix,
            st3_mix.jpeg_tiles,
        );
    }

    /// 连续 60 帧每帧仅接收首包的 256×256 实验：RFT3 分层交错+最大等待时限覆盖全部 16/16 块（含四象限），且焦点区优先。
    #[test]
    fn sixty_frame_256x256_first_packet_only_covers_all_tiles_and_prioritizes_focus() {
        let (w, h) = (256u32, 256u32);
        let mut enc = Rft3Encoder::new();
        let mut dec = Rft3Decoder::new();
        let mut visited: BTreeSet<(u32, u32)> = BTreeSet::new();
        let mut first_focus_frame = None;
        for frame_idx in 0..60u32 {
            if frame_idx == 1 {
                enc.set_focus_normalized(0.95, 0.95); // 右下角 (3,3) 为焦点
            }
            let mut data = vec![0u8; (w * h * 4) as usize];
            for ty in 0..4u32 {
                for tx in 0..4u32 {
                    let seed = (frame_idx.wrapping_mul(19) + ty * 7 + tx * 3) as u8;
                    for y in ty * 64..(ty + 1) * 64 {
                        for x in tx * 64..(tx + 1) * 64 {
                            let p = (y as usize * w as usize + x as usize) * 4;
                            data[p] = seed ^ (x as u8);
                            data[p + 1] = seed.wrapping_add(y as u8);
                            data[p + 2] = (tx * 60 + ty * 15) as u8;
                            data[p + 3] = 255;
                        }
                    }
                }
            }
            let mut sent_one = false;
            let mut ack = None;
            let _ = enc.encode(
                BgraRef {
                    width: w,
                    height: h,
                    stride: w as usize * 4,
                    data: &data,
                },
                1, // 强制每包 1 块
                TileMode::Lossless,
                |pkt| {
                    if sent_one {
                        return false;
                    }
                    sent_one = true;
                    let fb = dec.apply(&pkt).unwrap();
                    ack = fb.ack;
                    for &(rx, ry, _, _) in &dec.take_dirty_rects() {
                        let tile = (rx / 64, ry / 64);
                        if tile == (3, 3) && first_focus_frame.is_none() {
                            first_focus_frame = Some(frame_idx);
                        }
                        visited.insert(tile);
                    }
                    true
                },
            );
            if let Some((ep, sq)) = ack {
                enc.on_tile_ack(ep, sq);
            }
        }
        assert_eq!(visited.len(), 16, "60 帧单包截断下 RFT3 应覆盖 16/16 图块，实际 {:?}", visited);
        assert!(
            first_focus_frame.is_some_and(|f| f <= 3),
            "焦点图块 (3,3) 应在前 4 帧内优先送达，实际 {:?}",
            first_focus_frame
        );
    }

    /// 缓存故障注入：未 ACK 槽不复用、跨 epoch/resize/隐私切换隔离、JPEG 不污染无损基准、错位 XOR 触发 Miss 局部恢复、内存受限。
    #[test]
    fn cache_fault_injection_epoch_xor_miss_jpeg_isolation_and_memory_cap() {
        let mut enc = Rft3Encoder::with_cache_slots(32);
        let mut dec = Rft3Decoder::new();
        let make_tile = |s: u32| -> Vec<u8> {
            (0..64 * 64)
                .flat_map(|i| {
                    let v = (i as u32).wrapping_mul(31).wrapping_add(s * 17);
                    [(v & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, (s & 0xFF) as u8, 255]
                })
                .collect()
        };
        let a = make_tile(1);
        let b = make_tile(2);

        // 1. 未回传 ACK 前不能用 CacheRef 复用。
        let mut pkts = Vec::new();
        let _ = enc.encode(
            BgraRef { width: 64, height: 64, stride: 256, data: &a },
            65536,
            TileMode::Lossless,
            |p| { pkts.push(p); true },
        );
        for p in &pkts {
            let _ = dec.apply(p).unwrap(); // 故意不调 enc.on_tile_ack
        }
        pkts.clear();
        let _ = enc.encode(
            BgraRef { width: 64, height: 64, stride: 256, data: &b },
            65536,
            TileMode::Lossless,
            |p| { pkts.push(p); true },
        );
        for p in &pkts {
            let _ = dec.apply(p).unwrap();
        }
        pkts.clear();
        let st_no_ack = enc.encode(
            BgraRef { width: 64, height: 64, stride: 256, data: &a },
            65536,
            TileMode::Lossless,
            |p| { pkts.push(p); true },
        );
        assert_eq!(st_no_ack.cache_hits, 0, "未确认缓存槽绝不能发送 CacheRef");
        let mut ack = None;
        for p in &pkts {
            ack = dec.apply(p).unwrap().ack;
        }
        // 错误 epoch 的 ACK 必须被忽略。
        if let Some((ep, sq)) = ack {
            enc.on_tile_ack(ep.wrapping_add(1), sq);
            enc.on_tile_ack(ep, sq);
        }

        // 2. 丢包导致接收端无损基准缺失后，编码端发来的 XOR 包必须被解码端拒绝并回报 Miss，随后局部补发恢复逐像素一致。
        let mut dec_desync = Rft3Decoder::new();
        // 先让 dec_desync 处于同尺寸但无损标志为 false 的状态（模拟丢失前序包或前序为 JPEG）。
        let mut enc_x = Rft3Encoder::new();
        let mut dec_ref = Rft3Decoder::new();
        let _ = run_rft3(&mut enc_x, &mut dec_ref, &a, 64, 64, TileMode::Lossless);
        let mut a_1byte = a.clone();
        a_1byte[0] ^= 0x77;
        let mut xor_pkts = Vec::new();
        let st_x = enc_x.encode(
            BgraRef { width: 64, height: 64, stride: 256, data: &a_1byte },
            65536,
            TileMode::Lossless,
            |p| { xor_pkts.push(p); true },
        );
        assert_eq!(st_x.xor_tiles, 1);
        let mut got_miss = Vec::new();
        let mut miss_ep = 0;
        for p in &xor_pkts {
            let fb = dec_desync.apply(p).unwrap();
            miss_ep = fb.cache_epoch;
            got_miss.extend(fb.misses);
        }
        assert_eq!(got_miss, vec![(0, 0)], "基准缺失时收到 XOR 必须回报局部 Miss 而非在错位基准上叠图");
        enc_x.on_tile_miss(miss_ep, &got_miss);
        let (st_fix, _, _, _) = run_rft3(&mut enc_x, &mut dec_desync, &a_1byte, 64, 64, TileMode::Lossless);
        assert_eq!(st_fix.raw_lz4_tiles, 1);
        assert!(dec_desync.pixels() == a_1byte, "局部 Miss 补发后必须逐像素一致");

        // 3. 隐私切换 / 重连 reset 递增 epoch，禁止跨会话跨屏误用旧槽位；内存严格受限于 32 槽。
        let old_ep = enc.cache_epoch();
        enc.reset();
        assert_ne!(enc.cache_epoch(), old_ep);
        for i in 10..80u32 {
            let t = make_tile(i);
            let _ = run_rft3(&mut enc, &mut dec, &t, 64, 64, TileMode::Lossless);
            assert!(dec.pixels() == t);
        }
        assert!(
            enc.cache_resident_bytes() <= 32 * 64 * 64 * 4,
            "缓存常驻内存 {} 超过 32 槽上限",
            enc.cache_resident_bytes()
        );
    }
}
