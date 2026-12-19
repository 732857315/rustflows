//! 无 `criterion` 轻量级编解码性能基准（通过 `cargo xtask bench` 以 release 模式运行）。

use std::hint::black_box;
use std::time::Instant;

use rf_codec::tiles::{BgraRef, TileDecoder, TileEncoder, TileMode};
use rf_codec::{ColorRange, YuvMatrix, bgra_to_nv12, decode_ima_adpcm, encode_ima_adpcm, nv12_to_bgra};

fn make_desktop_bgra(w: usize, h: usize) -> Vec<u8> {
    let mut buf = vec![0u8; w * h * 4];
    for y in 0..h {
        let is_ui = y < 64 || (160..780).contains(&y);
        for x in 0..w {
            let off = (y * w + x) * 4;
            if is_ui && (120..1200).contains(&x) {
                // 模拟高对比度文字/界面区域（偏无损 LZ4 路径）。
                let ink = (y % 18 == 4 || y % 18 == 9) && ((x / 3 + y) % 5 == 0);
                let v = if ink { 28 } else { 246 };
                buf[off] = v;
                buf[off + 1] = v;
                buf[off + 2] = v;
                buf[off + 3] = 255;
            } else {
                // 模拟自然渐变壁纸/照片区域（偏 JPEG 混合路径）。
                buf[off] = ((x.wrapping_mul(3) ^ y.wrapping_mul(5)) & 0xFF) as u8;
                buf[off + 1] = ((x / 7 + y / 4) & 0xFF) as u8;
                buf[off + 2] = ((x.wrapping_add(y.wrapping_mul(2))) & 0xFF) as u8;
                buf[off + 3] = 255;
            }
        }
    }
    buf
}

#[test]
#[ignore = "性能基准：请通过 cargo xtask bench 运行"]
fn bench_rft2_and_color_and_audio() {
    let (w, h) = (1920usize, 1080usize);
    let mut frame = make_desktop_bgra(w, h);
    let stride = w * 4;
    let max_packet = 512 * 1024;

    // 1. RFT2 1080p 关键帧编码/解码（Smart q=80）
    let kf_iters = 20u32;
    let mut kf_bytes = 0usize;
    let t0 = Instant::now();
    for _ in 0..kf_iters {
        let mut enc = TileEncoder::new();
        let mut pkts = Vec::new();
        enc.encode_with_mode(
            BgraRef {
                width: w as u32,
                height: h as u32,
                stride,
                data: &frame,
            },
            max_packet,
            TileMode::Smart { quality: 80 },
            |p| {
                kf_bytes += p.len();
                pkts.push(p);
                true
            },
        );
        black_box(pkts);
    }
    let kf_enc_ms = t0.elapsed().as_secs_f64() * 1000.0 / f64::from(kf_iters);

    let mut enc = TileEncoder::new();
    let mut kf_pkts = Vec::new();
    enc.encode_with_mode(
        BgraRef {
            width: w as u32,
            height: h as u32,
            stride,
            data: &frame,
        },
        max_packet,
        TileMode::Smart { quality: 80 },
        |p| {
            kf_pkts.push(p);
            true
        },
    );
    let t1 = Instant::now();
    for _ in 0..kf_iters {
        let mut dec = TileDecoder::new();
        for p in &kf_pkts {
            dec.apply(p).unwrap();
        }
        black_box(dec.pixels().len());
    }
    let kf_dec_ms = t1.elapsed().as_secs_f64() * 1000.0 / f64::from(kf_iters);

    // 2. RFT2 1080p 5% 局部增量帧（约 100x540 滚动/输入区）
    let mut dec = TileDecoder::new();
    for p in &kf_pkts {
        dec.apply(p).unwrap();
    }
    let delta_iters = 100u32;
    let mut delta_bytes = 0usize;
    let t2 = Instant::now();
    for i in 0..delta_iters {
        let v = (i & 0xFF) as u8;
        for y in 200..470 {
            for x in 200..584 {
                let off = (y * w + x) * 4;
                frame[off] = v;
                frame[off + 2] = v.wrapping_add(40);
            }
        }
        enc.encode_with_mode(
            BgraRef {
                width: w as u32,
                height: h as u32,
                stride,
                data: &frame,
            },
            max_packet,
            TileMode::Smart { quality: 80 },
            |p| {
                delta_bytes += p.len();
                dec.apply(&p).unwrap();
                true
            },
        );
    }
    let delta_ms = t2.elapsed().as_secs_f64() * 1000.0 / f64::from(delta_iters);

    // 3. BGRA <-> NV12 1080p BT.709
    let mut nv12 = vec![0u8; w * h * 3 / 2];
    let mut out_bgra = vec![0u8; w * h * 4];
    let c_iters = 50u32;
    let t3 = Instant::now();
    for _ in 0..c_iters {
        bgra_to_nv12(
            w as u32,
            h as u32,
            &frame,
            stride,
            YuvMatrix::Bt709,
            ColorRange::Limited,
            &mut nv12,
        )
        .unwrap();
        black_box(nv12[0]);
    }
    let b2n_ms = t3.elapsed().as_secs_f64() * 1000.0 / f64::from(c_iters);
    let t4 = Instant::now();
    for _ in 0..c_iters {
        nv12_to_bgra(
            w as u32,
            h as u32,
            &nv12,
            w,
            YuvMatrix::Bt709,
            ColorRange::Limited,
            &mut out_bgra,
        )
        .unwrap();
        black_box(out_bgra[0]);
    }
    let n2b_ms = t4.elapsed().as_secs_f64() * 1000.0 / f64::from(c_iters);

    // 4. IMA-ADPCM 48 kHz 立体声 20 ms（960 帧 = 1920 采样）
    let pcm: Vec<i16> = (0..1920)
        .map(|i| ((i as f32 * 0.13).sin() * 18_000.0) as i16)
        .collect();
    let a_iters = 10_000u32;
    let t5 = Instant::now();
    let mut adpcm = Vec::new();
    for _ in 0..a_iters {
        adpcm = encode_ima_adpcm(black_box(&pcm), 2);
        let decoded = decode_ima_adpcm(black_box(&adpcm), 2, 960).unwrap();
        black_box(decoded.len());
    }
    let audio_us = t5.elapsed().as_secs_f64() * 1_000_000.0 / f64::from(a_iters);

    println!(
        "[bench] RFT2 1080p keyframe (Smart q=80): enc={kf_enc_ms:.2} ms  dec={kf_dec_ms:.2} ms  avg_size={:.1} KiB",
        (kf_bytes as f64) / f64::from(kf_iters) / 1024.0
    );
    println!(
        "[bench] RFT2 1080p 5% dirty enc+dec: {delta_ms:.2} ms  avg_size={:.1} KiB",
        (delta_bytes as f64) / f64::from(delta_iters) / 1024.0
    );
    println!("[bench] bgra_to_nv12 1080p BT.709: {b2n_ms:.2} ms");
    println!("[bench] nv12_to_bgra 1080p BT.709: {n2b_ms:.2} ms");
    println!(
        "[bench] IMA-ADPCM 48kHz stereo 20ms enc+dec: {audio_us:.2} us  wire={} B (ratio={:.2}x)",
        adpcm.len(),
        (pcm.len() * 2) as f64 / adpcm.len() as f64
    );
}
