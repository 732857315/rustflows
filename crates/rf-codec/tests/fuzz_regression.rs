//! `rf-codec` 确定性伪随机畸形输入与边界回归测试（零 panic、零 OOM）。

use rf_codec::tiles::TileDecoder;
use rf_codec::{ColorRange, YuvMatrix, bgra_to_nv12, decode_ima_adpcm, nv12_to_bgra};

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let v = self.next_u64().to_le_bytes();
            let n = chunk.len();
            chunk.copy_from_slice(&v[..n]);
        }
    }
}

#[test]
fn fuzz_tile_decoder_and_adpcm_never_panic() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut dec = TileDecoder::new();
    let magics: &[&[u8]] = &[b"RFT1", b"RFT2", b"RFT3", b"\x00\x00\x00\x00", b""];

    for i in 0..3_000usize {
        let len = (rng.next_u64() as usize) % 256;
        let mut buf = vec![0u8; len];
        rng.fill(&mut buf);
        let m = magics[i % magics.len()];
        if buf.len() >= m.len() {
            buf[..m.len()].copy_from_slice(m);
        }
        let _ = dec.apply(&buf);

        let ch = match i % 5 {
            0 => 0,
            1 => 1,
            2 => 2,
            3 => 3,
            _ => 255,
        };
        let frames = match i % 4 {
            0 => 0,
            1 => 1,
            2 => 960,
            _ => (rng.next_u64() as usize) % 4096,
        };
        let _ = decode_ima_adpcm(&buf, ch, frames);
    }

    // 显式超大尺寸头：必须报错而非分配数 GB。
    for magic in [b"RFT1", b"RFT2"] {
        let mut huge = Vec::new();
        huge.extend_from_slice(magic);
        huge.extend_from_slice(&u32::MAX.to_be_bytes());
        huge.extend_from_slice(&u32::MAX.to_be_bytes());
        huge.extend_from_slice(&1u16.to_be_bytes());
        assert!(dec.apply(&huge).is_err());
    }
}

#[test]
fn fuzz_color_conversion_rejects_bad_dimensions_and_short_buffers() {
    let small = vec![0u8; 64];
    let mut out = vec![0u8; 64];
    let cases = [
        (0u32, 0u32),
        (1, 2),
        (2, 1),
        (u32::MAX, 2),
        (65_536, 65_536),
        (16, 16),
    ];
    for (w, h) in cases {
        let _ = bgra_to_nv12(
            w,
            h,
            &small,
            (w as usize).saturating_mul(4),
            YuvMatrix::Bt709,
            ColorRange::Limited,
            &mut out,
        );
        let _ = nv12_to_bgra(
            w,
            h,
            &small,
            w as usize,
            YuvMatrix::Bt601,
            ColorRange::Full,
            &mut out,
        );
    }
    // 16x16 需要 1024 字节 BGRA / 384 字节 NV12，64 字节必须拒绝。
    assert!(
        bgra_to_nv12(
            16,
            16,
            &small,
            64,
            YuvMatrix::Bt709,
            ColorRange::Limited,
            &mut out,
        )
        .is_err()
    );
    assert!(
        nv12_to_bgra(
            16,
            16,
            &small,
            16,
            YuvMatrix::Bt709,
            ColorRange::Limited,
            &mut out,
        )
        .is_err()
    );
}
