use rf_capture::{Frame, FrameLayout, PixelFormat, Plane};

use crate::error::RenderError;
use crate::size::MAX_RENDER_DIMENSION;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvMatrix {
    Bt601,
    Bt709,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorRange {
    Limited,
    Full,
}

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

#[derive(Debug, Clone, Copy)]
pub struct YuvImage<'a> {
    width: u32,
    height: u32,
    planes: YuvPlaneData<'a>,
}

impl<'a> YuvImage<'a> {
    pub const fn new(width: u32, height: u32, planes: YuvPlaneData<'a>) -> Self {
        Self {
            width,
            height,
            planes,
        }
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    pub const fn planes(self) -> YuvPlaneData<'a> {
        self.planes
    }
}

pub fn convert_yuv_to_rgb(
    image: &YuvImage<'_>,
    matrix: YuvMatrix,
    range: ColorRange,
    output_format: PixelFormat,
    output: &mut [u8],
    output_stride: usize,
) -> Result<(), RenderError> {
    validate_dimensions(image.width, image.height)?;
    if !output_format.is_packed() {
        return Err(RenderError::UnsupportedFormat(output_format));
    }
    let output_bpp = output_format
        .bytes_per_pixel()
        .ok_or(RenderError::UnsupportedFormat(output_format))? as usize;
    let output_row_bytes = image.width as usize * output_bpp;
    validate_buffer(
        output.len(),
        output_stride,
        output_row_bytes,
        image.height as usize,
    )?;
    let coefficients = coefficients(matrix, range);
    match image.planes {
        YuvPlaneData::Nv12 {
            y,
            uv,
            y_stride,
            uv_stride,
        } => {
            validate_plane(y, y_stride, image.width as usize, image.height as usize)?;
            validate_plane(
                uv,
                uv_stride,
                image.width as usize,
                image.height as usize / 2,
            )?;
            for row in 0..image.height {
                let y_row = row as usize * y_stride;
                let uv_row = row as usize / 2 * uv_stride;
                let output_row = row as usize * output_stride;
                for column in 0..image.width {
                    let luma = y[y_row + column as usize];
                    let uv_offset = uv_row + (column as usize & !1);
                    let rgb = pixel_rgb(luma, uv[uv_offset], uv[uv_offset + 1], &coefficients);
                    write_pixel(
                        output,
                        output_row + column as usize * output_bpp,
                        output_format,
                        rgb,
                    );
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
            validate_plane(y, y_stride, image.width as usize, image.height as usize)?;
            validate_plane(
                u,
                uv_stride,
                image.width as usize / 2,
                image.height as usize / 2,
            )?;
            validate_plane(
                v,
                uv_stride,
                image.width as usize / 2,
                image.height as usize / 2,
            )?;
            for row in 0..image.height {
                let y_row = row as usize * y_stride;
                let chroma_row = row as usize / 2 * uv_stride;
                let output_row = row as usize * output_stride;
                for column in 0..image.width {
                    let luma = y[y_row + column as usize];
                    let chroma_column = column as usize / 2;
                    let rgb = pixel_rgb(
                        luma,
                        u[chroma_row + chroma_column],
                        v[chroma_row + chroma_column],
                        &coefficients,
                    );
                    write_pixel(
                        output,
                        output_row + column as usize * output_bpp,
                        output_format,
                        rgb,
                    );
                }
            }
        }
    }
    Ok(())
}

pub fn convert_yuv_frame(
    frame: &Frame,
    matrix: YuvMatrix,
    range: ColorRange,
    output_format: PixelFormat,
) -> Result<Frame, RenderError> {
    if !output_format.is_packed() {
        return Err(RenderError::UnsupportedFormat(output_format));
    }
    let width = frame.width();
    let height = frame.height();
    let y_stride = frame.stride() as usize;
    let planes = match frame.format() {
        PixelFormat::Nv12 => YuvPlaneData::Nv12 {
            y: frame
                .plane(Plane::Y)
                .map_err(|_| RenderError::UnsupportedFormat(frame.format()))?,
            uv: frame
                .plane(Plane::Uv)
                .map_err(|_| RenderError::UnsupportedFormat(frame.format()))?,
            y_stride,
            uv_stride: frame
                .layout()
                .chroma_stride()
                .ok_or(RenderError::UnsupportedFormat(frame.format()))?
                as usize,
        },
        PixelFormat::I420 => YuvPlaneData::I420 {
            y: frame
                .plane(Plane::Y)
                .map_err(|_| RenderError::UnsupportedFormat(frame.format()))?,
            u: frame
                .plane(Plane::U)
                .map_err(|_| RenderError::UnsupportedFormat(frame.format()))?,
            v: frame
                .plane(Plane::V)
                .map_err(|_| RenderError::UnsupportedFormat(frame.format()))?,
            y_stride,
            uv_stride: frame
                .layout()
                .chroma_stride()
                .ok_or(RenderError::UnsupportedFormat(frame.format()))?
                as usize,
        },
        _ => return Err(RenderError::UnsupportedFormat(frame.format())),
    };
    let layout = FrameLayout::tight(output_format, width, height)
        .map_err(|_| RenderError::InvalidDimensions { width, height })?;
    let mut output = vec![0u8; layout.required_len()];
    let output_stride = width as usize
        * output_format
            .bytes_per_pixel()
            .ok_or(RenderError::UnsupportedFormat(output_format))? as usize;
    let image = YuvImage::new(width, height, planes);
    convert_yuv_to_rgb(
        &image,
        matrix,
        range,
        output_format,
        &mut output,
        output_stride,
    )?;
    Frame::new(layout, output).map_err(|_| RenderError::InvalidDimensions { width, height })
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), RenderError> {
    if width == 0 || height == 0 || width > MAX_RENDER_DIMENSION || height > MAX_RENDER_DIMENSION {
        return Err(RenderError::InvalidDimensions { width, height });
    }
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(RenderError::OddDimensions { width, height });
    }
    Ok(())
}

fn validate_plane(
    data: &[u8],
    stride: usize,
    row_bytes: usize,
    rows: usize,
) -> Result<(), RenderError> {
    if stride < row_bytes {
        return Err(RenderError::InvalidStride {
            stride,
            minimum: row_bytes,
        });
    }
    let required = rows
        .saturating_sub(1)
        .checked_mul(stride)
        .and_then(|value| value.checked_add(row_bytes))
        .ok_or(RenderError::InvalidStride {
            stride,
            minimum: row_bytes,
        })?;
    if data.len() < required {
        return Err(RenderError::BufferTooSmall {
            required,
            actual: data.len(),
        });
    }
    Ok(())
}

fn validate_buffer(
    length: usize,
    stride: usize,
    row_bytes: usize,
    rows: usize,
) -> Result<(), RenderError> {
    if stride < row_bytes {
        return Err(RenderError::InvalidStride {
            stride,
            minimum: row_bytes,
        });
    }
    let required = rows
        .saturating_sub(1)
        .checked_mul(stride)
        .and_then(|value| value.checked_add(row_bytes))
        .ok_or(RenderError::InvalidStride {
            stride,
            minimum: row_bytes,
        })?;
    if length < required {
        return Err(RenderError::BufferTooSmall {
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

fn coefficients(matrix: YuvMatrix, range: ColorRange) -> Coefficients {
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

fn pixel_rgb(y: u8, u: u8, v: u8, coefficients: &Coefficients) -> [u8; 3] {
    let luma = (i64::from(y) - coefficients.y_offset) * coefficients.y_scale;
    let u_offset = i64::from(u) - 128;
    let v_offset = i64::from(v) - 128;
    let red = (luma + coefficients.r_v * v_offset + 32_768) >> 16;
    let green = (luma - coefficients.g_u * u_offset - coefficients.g_v * v_offset + 32_768) >> 16;
    let blue = (luma + coefficients.b_u * u_offset + 32_768) >> 16;
    [
        red.clamp(0, 255) as u8,
        green.clamp(0, 255) as u8,
        blue.clamp(0, 255) as u8,
    ]
}

fn write_pixel(output: &mut [u8], offset: usize, format: PixelFormat, rgb: [u8; 3]) {
    match format {
        PixelFormat::Bgra8 => {
            output[offset] = rgb[2];
            output[offset + 1] = rgb[1];
            output[offset + 2] = rgb[0];
            output[offset + 3] = 255;
        }
        PixelFormat::Rgba8 => {
            output[offset] = rgb[0];
            output[offset + 1] = rgb[1];
            output[offset + 2] = rgb[2];
            output[offset + 3] = 255;
        }
        PixelFormat::Rgb8 => {
            output[offset] = rgb[0];
            output[offset + 1] = rgb[1];
            output[offset + 2] = rgb[2];
        }
        PixelFormat::Nv12 | PixelFormat::I420 => {}
    }
}
