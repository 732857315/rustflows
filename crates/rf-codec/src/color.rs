//! 定点 YUV ↔ BGRA/RGBA 色彩空间转换（复用于 Windows Media Foundation H.264 等 NV12/I420 编解码后端）。
//!
//! 改编自历史 `rf-render/src/color.rs`：纯安全 Rust、无外部依赖、支持 BT.601/BT.709 与
//! 有限/全范围定点换算，并补充 `bgra_to_nv12`（2×2 色度均值下采样）供硬件编码器使用。

use std::fmt;

/// 单边最大像素尺寸（与 `tiles::MAX_DIMENSION` 保持一致）。
pub const MAX_COLOR_DIMENSION: u32 = crate::tiles::MAX_DIMENSION;

/// YUV 色彩矩阵。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum YuvMatrix {
    /// SD/常见视频（ITU-R BT.601）。
    Bt601,
    /// HD/桌面默认（ITU-R BT.709）。
    #[default]
    Bt709,
}

/// YUV 采样范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorRange {
    /// 电视/视频有限范围（Y: 16..=235, UV: 16..=240）。
    #[default]
    Limited,
    /// 全范围（0..=255）。
    Full,
}

/// 打包像素输出格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackedFormat {
    Bgra8,
    Rgba8,
    Rgb8,
}

impl PackedFormat {
    const fn bpp(self) -> usize {
        match self {
            Self::Bgra8 | Self::Rgba8 => 4,
            Self::Rgb8 => 3,
        }
    }
}

/// YUV 平面引用。
#[derive(Debug, Clone, Copy)]
pub enum YuvPlaneData<'a> {
    Nv12 {
        y: &'a [u8],
        uv: &'a [u8],
        y_stride: usize,
        uv_stride: usize,
    },
    I420 {
        y: &'a [u8],
        u: &'a [u8],
        v: &'a [u8],
        y_stride: usize,
        uv_stride: usize,
    },
}

/// 色彩转换参数错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorError {
    InvalidDimensions { width: u32, height: u32 },
    OddDimensions { width: u32, height: u32 },
    InvalidStride { stride: usize, minimum: usize },
    BufferTooSmall { required: usize, actual: usize },
}

impl fmt::Display for ColorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDimensions { width, height } => {
                write!(f, "无效的图像尺寸：{width}x{height}")
            }
            Self::OddDimensions { width, height } => {
                write!(f, "YUV 4:2:0 图像宽高必须为偶数：{width}x{height}")
            }
            Self::InvalidStride { stride, minimum } => {
                write!(f, "行跨度 {stride} 小于最小要求 {minimum}")
            }
            Self::BufferTooSmall { required, actual } => {
                write!(f, "缓冲区过小：需要 {required} 字节，实际 {actual} 字节")
            }
        }
    }
}

impl std::error::Error for ColorError {}

fn validate_dimensions(width: u32, height: u32) -> Result<(), ColorError> {
    if width == 0
        || height == 0
        || width > MAX_COLOR_DIMENSION
        || height > MAX_COLOR_DIMENSION
    {
        return Err(ColorError::InvalidDimensions { width, height });
    }
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(ColorError::OddDimensions { width, height });
    }
    Ok(())
}

fn validate_buffer(
    length: usize,
    stride: usize,
    row_bytes: usize,
    rows: usize,
) -> Result<(), ColorError> {
    if stride < row_bytes {
        return Err(ColorError::InvalidStride {
            stride,
            minimum: row_bytes,
        });
    }
    let required = rows
        .saturating_sub(1)
        .checked_mul(stride)
        .and_then(|v| v.checked_add(row_bytes))
        .ok_or(ColorError::InvalidStride {
            stride,
            minimum: row_bytes,
        })?;
    if length < required {
        return Err(ColorError::BufferTooSmall {
            required,
            actual: length,
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct Coefficients {
    y_scale: i64,
    y_offset: i64,
    r_v: i64,
    g_u: i64,
    g_v: i64,
    b_u: i64,
}

const fn coefficients(matrix: YuvMatrix, range: ColorRange) -> Coefficients {
    match (matrix, range) {
        (YuvMatrix::Bt601, ColorRange::Limited) => Coefficients {
            y_scale: 76_309,
            y_offset: 16,
            r_v: 104_595,
            g_u: 25_690,
            g_v: 53_281,
            b_u: 132_201,
        },
        (YuvMatrix::Bt709, ColorRange::Limited) => Coefficients {
            y_scale: 76_309,
            y_offset: 16,
            r_v: 117_489,
            g_u: 13_959,
            g_v: 34_931,
            b_u: 138_412,
        },
        (YuvMatrix::Bt601, ColorRange::Full) => Coefficients {
            y_scale: 65_536,
            y_offset: 0,
            r_v: 91_882,
            g_u: 22_552,
            g_v: 46_801,
            b_u: 116_130,
        },
        (YuvMatrix::Bt709, ColorRange::Full) => Coefficients {
            y_scale: 65_536,
            y_offset: 0,
            r_v: 103_215,
            g_u: 12_274,
            g_v: 30_678,
            b_u: 121_606,
        },
    }
}

#[inline]
fn pixel_rgb(y: u8, u: u8, v: u8, c: &Coefficients) -> [u8; 3] {
    let luma = (i64::from(y) - c.y_offset) * c.y_scale;
    let u_off = i64::from(u) - 128;
    let v_off = i64::from(v) - 128;
    let r = (luma + c.r_v * v_off + 32_768) >> 16;
    let g = (luma - c.g_u * u_off - c.g_v * v_off + 32_768) >> 16;
    let b = (luma + c.b_u * u_off + 32_768) >> 16;
    [
        r.clamp(0, 255) as u8,
        g.clamp(0, 255) as u8,
        b.clamp(0, 255) as u8,
    ]
}

#[inline]
fn write_pixel(out: &mut [u8], off: usize, fmt: PackedFormat, rgb: [u8; 3]) {
    match fmt {
        PackedFormat::Bgra8 => {
            out[off] = rgb[2];
            out[off + 1] = rgb[1];
            out[off + 2] = rgb[0];
            out[off + 3] = 255;
        }
        PackedFormat::Rgba8 => {
            out[off] = rgb[0];
            out[off + 1] = rgb[1];
            out[off + 2] = rgb[2];
            out[off + 3] = 255;
        }
        PackedFormat::Rgb8 => {
            out[off] = rgb[0];
            out[off + 1] = rgb[1];
            out[off + 2] = rgb[2];
        }
    }
}

/// 将 NV12 或 I420 平面转换为打包 BGRA8/RGBA8/RGB8。
#[allow(clippy::too_many_arguments)]
pub fn convert_yuv_to_rgb(
    width: u32,
    height: u32,
    planes: YuvPlaneData<'_>,
    matrix: YuvMatrix,
    range: ColorRange,
    output_format: PackedFormat,
    output: &mut [u8],
    output_stride: usize,
) -> Result<(), ColorError> {
    validate_dimensions(width, height)?;
    let w = width as usize;
    let h = height as usize;
    let bpp = output_format.bpp();
    validate_buffer(output.len(), output_stride, w * bpp, h)?;
    let c = coefficients(matrix, range);
    match planes {
        YuvPlaneData::Nv12 {
            y,
            uv,
            y_stride,
            uv_stride,
        } => {
            validate_buffer(y.len(), y_stride, w, h)?;
            validate_buffer(uv.len(), uv_stride, w, h / 2)?;
            for row in 0..h {
                let y_row = row * y_stride;
                let uv_row = (row / 2) * uv_stride;
                let out_row = row * output_stride;
                for col in 0..w {
                    let uv_off = uv_row + (col & !1);
                    let rgb = pixel_rgb(y[y_row + col], uv[uv_off], uv[uv_off + 1], &c);
                    write_pixel(output, out_row + col * bpp, output_format, rgb);
                }
            }
        }
        YuvPlaneData::I420 {
            y,
            u,
            v,
            y_stride,
            uv_stride,
        } => {
            validate_buffer(y.len(), y_stride, w, h)?;
            validate_buffer(u.len(), uv_stride, w / 2, h / 2)?;
            validate_buffer(v.len(), uv_stride, w / 2, h / 2)?;
            for row in 0..h {
                let y_row = row * y_stride;
                let c_row = (row / 2) * uv_stride;
                let out_row = row * output_stride;
                for col in 0..w {
                    let cc = col / 2;
                    let rgb = pixel_rgb(y[y_row + col], u[c_row + cc], v[c_row + cc], &c);
                    write_pixel(output, out_row + col * bpp, output_format, rgb);
                }
            }
        }
    }
    Ok(())
}

/// 便捷方法：连续布局 NV12（前 `y_stride * h` 为 Y，紧随其后为 UV）→ 紧凑 BGRA8。
pub fn nv12_to_bgra(
    width: u32,
    height: u32,
    nv12: &[u8],
    stride: usize,
    matrix: YuvMatrix,
    range: ColorRange,
    out_bgra: &mut [u8],
) -> Result<(), ColorError> {
    validate_dimensions(width, height)?;
    let w = width as usize;
    let h = height as usize;
    if stride < w {
        return Err(ColorError::InvalidStride { stride, minimum: w });
    }
    let y_len = stride
        .checked_mul(h)
        .ok_or(ColorError::InvalidStride { stride, minimum: w })?;
    let uv_len = stride
        .checked_mul(h / 2)
        .ok_or(ColorError::InvalidStride { stride, minimum: w })?;
    let required = y_len + uv_len;
    if nv12.len() < required {
        return Err(ColorError::BufferTooSmall {
            required,
            actual: nv12.len(),
        });
    }
    let (y, uv) = nv12.split_at(y_len);
    convert_yuv_to_rgb(
        width,
        height,
        YuvPlaneData::Nv12 {
            y,
            uv: &uv[..uv_len],
            y_stride: stride,
            uv_stride: stride,
        },
        matrix,
        range,
        PackedFormat::Bgra8,
        out_bgra,
        w * 4,
    )
}

#[derive(Debug, Clone, Copy)]
struct RgbToYuv {
    yr: i32,
    yg: i32,
    yb: i32,
    ur: i32,
    ug: i32,
    ub: i32,
    vr: i32,
    vg: i32,
    vb: i32,
    y_off: i32,
}

const fn rgb_to_yuv_coeff(matrix: YuvMatrix, range: ColorRange) -> RgbToYuv {
    match (matrix, range) {
        (YuvMatrix::Bt709, ColorRange::Limited) => RgbToYuv {
            yr: 47,
            yg: 157,
            yb: 16,
            ur: -26,
            ug: -87,
            ub: 112,
            vr: 112,
            vg: -102,
            vb: -10,
            y_off: 16,
        },
        (YuvMatrix::Bt601, ColorRange::Limited) => RgbToYuv {
            yr: 66,
            yg: 129,
            yb: 25,
            ur: -38,
            ug: -74,
            ub: 112,
            vr: 112,
            vg: -94,
            vb: -18,
            y_off: 16,
        },
        (YuvMatrix::Bt709, ColorRange::Full) => RgbToYuv {
            yr: 54,
            yg: 183,
            yb: 18,
            ur: -29,
            ug: -99,
            ub: 128,
            vr: 128,
            vg: -116,
            vb: -12,
            y_off: 0,
        },
        (YuvMatrix::Bt601, ColorRange::Full) => RgbToYuv {
            yr: 77,
            yg: 150,
            yb: 29,
            ur: -43,
            ug: -85,
            ub: 128,
            vr: 128,
            vg: -107,
            vb: -21,
            y_off: 0,
        },
    }
}

/// 将 BGRA8 画面转换为紧凑 NV12（2×2 色度均值下采样，总字节数 `width * height * 3 / 2`）。
pub fn bgra_to_nv12(
    width: u32,
    height: u32,
    bgra: &[u8],
    bgra_stride: usize,
    matrix: YuvMatrix,
    range: ColorRange,
    out_nv12: &mut [u8],
) -> Result<(), ColorError> {
    validate_dimensions(width, height)?;
    let w = width as usize;
    let h = height as usize;
    validate_buffer(bgra.len(), bgra_stride, w * 4, h)?;
    let y_len = w * h;
    let required = y_len + y_len / 2;
    if out_nv12.len() < required {
        return Err(ColorError::BufferTooSmall {
            required,
            actual: out_nv12.len(),
        });
    }
    let c = rgb_to_yuv_coeff(matrix, range);
    let (y_plane, uv_plane) = out_nv12[..required].split_at_mut(y_len);
    for row in (0..h).step_by(2) {
        let s0 = row * bgra_stride;
        let s1 = (row + 1) * bgra_stride;
        let y0 = row * w;
        let y1 = (row + 1) * w;
        let uv = (row / 2) * w;
        for col in (0..w).step_by(2) {
            let p00 = s0 + col * 4;
            let p01 = p00 + 4;
            let p10 = s1 + col * 4;
            let p11 = p10 + 4;

            let (b00, g00, r00) = (i32::from(bgra[p00]), i32::from(bgra[p00 + 1]), i32::from(bgra[p00 + 2]));
            let (b01, g01, r01) = (i32::from(bgra[p01]), i32::from(bgra[p01 + 1]), i32::from(bgra[p01 + 2]));
            let (b10, g10, r10) = (i32::from(bgra[p10]), i32::from(bgra[p10 + 1]), i32::from(bgra[p10 + 2]));
            let (b11, g11, r11) = (i32::from(bgra[p11]), i32::from(bgra[p11 + 1]), i32::from(bgra[p11 + 2]));

            let luma = |r: i32, g: i32, b: i32| -> u8 {
                (((c.yr * r + c.yg * g + c.yb * b + 128) >> 8) + c.y_off).clamp(0, 255) as u8
            };
            y_plane[y0 + col] = luma(r00, g00, b00);
            y_plane[y0 + col + 1] = luma(r01, g01, b01);
            y_plane[y1 + col] = luma(r10, g10, b10);
            y_plane[y1 + col + 1] = luma(r11, g11, b11);

            let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;
            uv_plane[uv + col] =
                (((c.ur * r_avg + c.ug * g_avg + c.ub * b_avg + 128) >> 8) + 128).clamp(0, 255)
                    as u8;
            uv_plane[uv + col + 1] =
                (((c.vr * r_avg + c.vg * g_avg + c.vb * b_avg + 128) >> 8) + 128).clamp(0, 255)
                    as u8;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_nv12_roundtrip_solid_colors() {
        let colors = [
            [0u8, 0, 0, 255],
            [255, 255, 255, 255],
            [0, 0, 255, 255],   // red in BGRA
            [0, 255, 0, 255],   // green
            [255, 0, 0, 255],   // blue
            [180, 120, 60, 255],
        ];
        for matrix in [YuvMatrix::Bt601, YuvMatrix::Bt709] {
            for range in [ColorRange::Limited, ColorRange::Full] {
                for px in colors {
                    let (w, h) = (4u32, 4u32);
                    let src: Vec<u8> = std::iter::repeat_n(px, (w * h) as usize)
                        .flatten()
                        .collect();
                    let mut nv12 = vec![0u8; (w * h * 3 / 2) as usize];
                    let mut dst = vec![0u8; (w * h * 4) as usize];
                    bgra_to_nv12(w, h, &src, w as usize * 4, matrix, range, &mut nv12).unwrap();
                    nv12_to_bgra(w, h, &nv12, w as usize, matrix, range, &mut dst).unwrap();
                    for ch in 0..3 {
                        let diff = (i32::from(dst[ch]) - i32::from(px[ch])).abs();
                        assert!(
                            diff <= 6,
                            "matrix={matrix:?} range={range:?} px={px:?} dst={:?}",
                            &dst[..4]
                        );
                    }
                    assert_eq!(dst[3], 255);
                }
            }
        }
    }

    #[test]
    fn rejects_odd_and_short_buffers() {
        let mut out = vec![0u8; 64];
        assert!(matches!(
            bgra_to_nv12(3, 4, &[0; 64], 12, YuvMatrix::Bt709, ColorRange::Limited, &mut out),
            Err(ColorError::OddDimensions { .. })
        ));
        assert!(matches!(
            nv12_to_bgra(4, 4, &[0; 10], 4, YuvMatrix::Bt709, ColorRange::Limited, &mut out),
            Err(ColorError::BufferTooSmall { .. })
        ));
    }
}
