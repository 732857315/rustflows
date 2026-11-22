use rf_capture::{Frame, FrameLayout, PixelFormat, Rect};

use crate::error::RenderError;
use crate::size::{MAX_RENDER_DIMENSION, PixelSize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleFilter {
    Nearest,
    Bilinear,
}

#[derive(Debug, Clone, Copy)]
pub struct PackedImage<'a> {
    data: &'a [u8],
    width: u32,
    height: u32,
    stride: usize,
    format: PixelFormat,
}

impl<'a> PackedImage<'a> {
    pub const fn new(
        data: &'a [u8],
        width: u32,
        height: u32,
        stride: usize,
        format: PixelFormat,
    ) -> Self {
        Self {
            data,
            width,
            height,
            stride,
            format,
        }
    }

    pub const fn data(self) -> &'a [u8] {
        self.data
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    pub const fn stride(self) -> usize {
        self.stride
    }

    pub const fn format(self) -> PixelFormat {
        self.format
    }
}

pub fn scale_frame(
    source: &Frame,
    destination: PixelSize,
    filter: ScaleFilter,
) -> Result<Frame, RenderError> {
    if !source.format().is_packed() {
        return Err(RenderError::UnsupportedFormat(source.format()));
    }
    let image = PackedImage::new(
        source.data(),
        source.width(),
        source.height(),
        source.stride() as usize,
        source.format(),
    );
    scale_packed_image(image, destination, filter, source.format())
}

pub fn scale_packed_image(
    source: PackedImage<'_>,
    destination: PixelSize,
    filter: ScaleFilter,
    destination_format: PixelFormat,
) -> Result<Frame, RenderError> {
    let region = Rect::from_size(source.width(), source.height())
        .map_err(|_| invalid_dimensions(source.width(), source.height()))?;
    scale_packed_region(source, region, destination, filter, destination_format)
}

pub fn scale_packed_region(
    source: PackedImage<'_>,
    source_region: Rect,
    destination: PixelSize,
    filter: ScaleFilter,
    destination_format: PixelFormat,
) -> Result<Frame, RenderError> {
    let source_bpp = validate_packed(source)?;
    if !destination_format.is_packed() {
        return Err(RenderError::UnsupportedFormat(destination_format));
    }
    validate_region(source, source_region)?;
    let output_layout = FrameLayout::tight(
        destination_format,
        destination.width(),
        destination.height(),
    )
    .map_err(|_| invalid_dimensions(destination.width(), destination.height()))?;
    let mut output = vec![0u8; output_layout.required_len()];
    let destination_bpp = destination_format
        .bytes_per_pixel()
        .ok_or(RenderError::UnsupportedFormat(destination_format))?
        as usize;
    match filter {
        ScaleFilter::Nearest => nearest(
            source,
            source_region,
            source_bpp,
            &mut output,
            destination,
            destination_bpp,
            destination_format,
        ),
        ScaleFilter::Bilinear => bilinear(
            source,
            source_region,
            source_bpp,
            &mut output,
            destination,
            destination_bpp,
            destination_format,
        ),
    }
    Frame::new(output_layout, output)
        .map_err(|_| invalid_dimensions(destination.width(), destination.height()))
}

fn invalid_dimensions(width: u32, height: u32) -> RenderError {
    RenderError::InvalidDimensions { width, height }
}

fn validate_packed(source: PackedImage<'_>) -> Result<usize, RenderError> {
    if source.width == 0
        || source.height == 0
        || source.width > MAX_RENDER_DIMENSION
        || source.height > MAX_RENDER_DIMENSION
    {
        return Err(invalid_dimensions(source.width, source.height));
    }
    let bpp = source
        .format
        .bytes_per_pixel()
        .ok_or(RenderError::UnsupportedFormat(source.format))? as usize;
    let row_bytes = source.width as usize * bpp;
    if source.stride < row_bytes {
        return Err(RenderError::InvalidStride {
            stride: source.stride,
            minimum: row_bytes,
        });
    }
    let required = (source.height as usize - 1)
        .checked_mul(source.stride)
        .and_then(|value| value.checked_add(row_bytes))
        .ok_or(RenderError::InvalidStride {
            stride: source.stride,
            minimum: row_bytes,
        })?;
    if source.data.len() < required {
        return Err(RenderError::BufferTooSmall {
            required,
            actual: source.data.len(),
        });
    }
    Ok(bpp)
}

fn validate_region(source: PackedImage<'_>, region: Rect) -> Result<(), RenderError> {
    if region.x() < 0 || region.y() < 0 {
        return Err(RenderError::InvalidSourceRegion);
    }
    let right = u64::from(region.x() as u32) + u64::from(region.width());
    let bottom = u64::from(region.y() as u32) + u64::from(region.height());
    if right > u64::from(source.width) || bottom > u64::from(source.height) {
        return Err(RenderError::InvalidSourceRegion);
    }
    Ok(())
}

fn read_rgb(data: &[u8], offset: usize, format: PixelFormat) -> [u8; 3] {
    match format {
        PixelFormat::Bgra8 => [data[offset + 2], data[offset + 1], data[offset]],
        PixelFormat::Rgba8 | PixelFormat::Rgb8 => {
            [data[offset], data[offset + 1], data[offset + 2]]
        }
        PixelFormat::Nv12 | PixelFormat::I420 => [0, 0, 0],
    }
}

fn write_rgb(output: &mut [u8], offset: usize, format: PixelFormat, rgb: [u8; 3]) {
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

fn source_x(destination_x: u32, destination_width: u32, source_width: u32) -> u32 {
    let numerator = u64::from(destination_x) * 2 + 1;
    let mapped = numerator * u64::from(source_width) / (u64::from(destination_width) * 2);
    (mapped as u32).min(source_width - 1)
}

fn source_y(destination_y: u32, destination_height: u32, source_height: u32) -> u32 {
    let numerator = u64::from(destination_y) * 2 + 1;
    let mapped = numerator * u64::from(source_height) / (u64::from(destination_height) * 2);
    (mapped as u32).min(source_height - 1)
}

fn nearest(
    source: PackedImage<'_>,
    region: Rect,
    source_bpp: usize,
    output: &mut [u8],
    destination: PixelSize,
    destination_bpp: usize,
    destination_format: PixelFormat,
) {
    let region_x = region.x() as u32;
    let region_y = region.y() as u32;
    for dy in 0..destination.height() {
        let sy = region_y + source_y(dy, destination.height(), region.height());
        let source_row = sy as usize * source.stride;
        let output_row = dy as usize * destination.width() as usize * destination_bpp;
        for dx in 0..destination.width() {
            let sx = region_x + source_x(dx, destination.width(), region.width());
            let offset = source_row + sx as usize * source_bpp;
            let rgb = read_rgb(source.data, offset, source.format);
            let output_offset = output_row + dx as usize * destination_bpp;
            write_rgb(output, output_offset, destination_format, rgb);
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct AxisSample {
    first: u32,
    second: u32,
    first_weight: u32,
    second_weight: u32,
}

fn axis_samples(destination: u32, source: u32) -> Vec<AxisSample> {
    let max_coord = i64::from(source - 1) << 16;
    (0..destination)
        .map(|index| {
            let numerator = (i64::from(index) * 2 + 1) * i64::from(source) * 65_536;
            let denominator = i64::from(destination) * 2;
            let coordinate = (numerator / denominator - 32_768).clamp(0, max_coord);
            let first = (coordinate >> 16) as u32;
            let fraction = (coordinate & 0xFFFF) as u32;
            let second = (first + 1).min(source - 1);
            AxisSample {
                first,
                second,
                first_weight: 65_536 - fraction,
                second_weight: fraction,
            }
        })
        .collect()
}

fn bilinear(
    source: PackedImage<'_>,
    region: Rect,
    source_bpp: usize,
    output: &mut [u8],
    destination: PixelSize,
    destination_bpp: usize,
    destination_format: PixelFormat,
) {
    let xs = axis_samples(destination.width(), region.width());
    let ys = axis_samples(destination.height(), region.height());
    let region_x = region.x() as u32;
    let region_y = region.y() as u32;
    for (dy, y_sample) in ys.iter().enumerate() {
        let sy0 = (region_y + y_sample.first) as usize * source.stride;
        let sy1 = (region_y + y_sample.second) as usize * source.stride;
        let output_row = dy * destination.width() as usize * destination_bpp;
        for (dx, x_sample) in xs.iter().enumerate() {
            let sx0 = (region_x + x_sample.first) as usize * source_bpp;
            let sx1 = (region_x + x_sample.second) as usize * source_bpp;
            let p00 = read_rgb(source.data, sy0 + sx0, source.format);
            let p10 = read_rgb(source.data, sy0 + sx1, source.format);
            let p01 = read_rgb(source.data, sy1 + sx0, source.format);
            let p11 = read_rgb(source.data, sy1 + sx1, source.format);
            let w00 = u64::from(x_sample.first_weight) * u64::from(y_sample.first_weight);
            let w10 = u64::from(x_sample.second_weight) * u64::from(y_sample.first_weight);
            let w01 = u64::from(x_sample.first_weight) * u64::from(y_sample.second_weight);
            let w11 = u64::from(x_sample.second_weight) * u64::from(y_sample.second_weight);
            let mut rgb = [0u8; 3];
            for channel in 0..3 {
                let value = u64::from(p00[channel]) * w00
                    + u64::from(p10[channel]) * w10
                    + u64::from(p01[channel]) * w01
                    + u64::from(p11[channel]) * w11;
                rgb[channel] = ((value + (1 << 31)) >> 32) as u8;
            }
            let output_offset = output_row + dx * destination_bpp;
            write_rgb(output, output_offset, destination_format, rgb);
        }
    }
}
