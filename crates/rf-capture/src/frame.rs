use std::fmt;

use crate::error::CaptureError;

pub const MAX_FRAME_DIMENSION: u32 = 16_384;
pub const MAX_STRIDE: u32 = 1_048_576;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PixelFormat {
    Bgra8,
    Rgba8,
    Rgb8,
    Nv12,
    I420,
}

impl PixelFormat {
    pub const fn is_packed(self) -> bool {
        matches!(self, Self::Bgra8 | Self::Rgba8 | Self::Rgb8)
    }

    pub const fn is_yuv420(self) -> bool {
        matches!(self, Self::Nv12 | Self::I420)
    }

    pub const fn bytes_per_pixel(self) -> Option<u32> {
        match self {
            Self::Bgra8 | Self::Rgba8 => Some(4),
            Self::Rgb8 => Some(3),
            Self::Nv12 | Self::I420 => None,
        }
    }

    pub const fn plane_count(self) -> u8 {
        match self {
            Self::Bgra8 | Self::Rgba8 | Self::Rgb8 => 1,
            Self::Nv12 => 2,
            Self::I420 => 3,
        }
    }
}

impl fmt::Display for PixelFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Bgra8 => "BGRA8",
            Self::Rgba8 => "RGBA8",
            Self::Rgb8 => "RGB8",
            Self::Nv12 => "NV12",
            Self::I420 => "I420",
        };
        f.write_str(name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameLayout {
    format: PixelFormat,
    width: u32,
    height: u32,
    stride: u32,
    required_len: usize,
}

impl FrameLayout {
    pub fn new(
        format: PixelFormat,
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<Self, CaptureError> {
        if width == 0 || height == 0 || width > MAX_FRAME_DIMENSION || height > MAX_FRAME_DIMENSION
        {
            return Err(CaptureError::InvalidFrameDimensions { width, height });
        }
        if stride == 0 || stride > MAX_STRIDE {
            return Err(CaptureError::StrideTooLarge {
                stride,
                max: MAX_STRIDE,
            });
        }
        let total = if let Some(bpp) = format.bytes_per_pixel() {
            let minimum = width.checked_mul(bpp).ok_or(CaptureError::FrameTooLarge)?;
            if stride < minimum {
                return Err(CaptureError::InvalidStride { stride, minimum });
            }
            u64::from(stride) * u64::from(height)
        } else {
            if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
                return Err(CaptureError::OddYuvDimensions { width, height });
            }
            if stride < width || !stride.is_multiple_of(2) {
                return Err(CaptureError::InvalidStride {
                    stride,
                    minimum: width,
                });
            }
            let luma = u64::from(stride) * u64::from(height);
            let chroma = u64::from(stride) * u64::from(height / 2);
            luma.checked_add(chroma)
                .ok_or(CaptureError::FrameTooLarge)?
        };
        let required_len = usize::try_from(total).map_err(|_| CaptureError::FrameTooLarge)?;
        Ok(Self {
            format,
            width,
            height,
            stride,
            required_len,
        })
    }

    pub fn tight(format: PixelFormat, width: u32, height: u32) -> Result<Self, CaptureError> {
        let stride = match format.bytes_per_pixel() {
            Some(bpp) => width.checked_mul(bpp).ok_or(CaptureError::FrameTooLarge)?,
            None => width,
        };
        Self::new(format, width, height, stride)
    }

    pub const fn format(self) -> PixelFormat {
        self.format
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    pub const fn stride(self) -> u32 {
        self.stride
    }

    pub const fn required_len(self) -> usize {
        self.required_len
    }

    pub const fn chroma_stride(self) -> Option<u32> {
        match self.format {
            PixelFormat::Nv12 => Some(self.stride),
            PixelFormat::I420 => Some(self.stride / 2),
            _ => None,
        }
    }

    pub const fn plane_count(self) -> u8 {
        self.format.plane_count()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plane {
    Packed,
    Y,
    U,
    V,
    Uv,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    layout: FrameLayout,
    data: Vec<u8>,
}

impl Frame {
    pub fn new(layout: FrameLayout, data: Vec<u8>) -> Result<Self, CaptureError> {
        let expected = layout.required_len();
        let actual = data.len();
        if actual != expected {
            return Err(CaptureError::InvalidFrameBuffer { expected, actual });
        }
        Ok(Self { layout, data })
    }

    pub fn from_packed(
        format: PixelFormat,
        width: u32,
        height: u32,
        data: Vec<u8>,
    ) -> Result<Self, CaptureError> {
        let layout = FrameLayout::tight(format, width, height)?;
        Self::new(layout, data)
    }

    pub fn filled(layout: FrameLayout, value: u8) -> Self {
        Self {
            layout,
            data: vec![value; layout.required_len()],
        }
    }

    pub const fn layout(&self) -> FrameLayout {
        self.layout
    }

    pub const fn format(&self) -> PixelFormat {
        self.layout.format()
    }

    pub const fn width(&self) -> u32 {
        self.layout.width()
    }

    pub const fn height(&self) -> u32 {
        self.layout.height()
    }

    pub const fn stride(&self) -> u32 {
        self.layout.stride()
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn data_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }

    pub fn plane(&self, plane: Plane) -> Result<&[u8], CaptureError> {
        let height = self.layout.height() as usize;
        let stride = self.layout.stride() as usize;
        match self.layout.format() {
            PixelFormat::Bgra8 | PixelFormat::Rgba8 | PixelFormat::Rgb8 => {
                if plane == Plane::Packed {
                    Ok(&self.data)
                } else {
                    Err(CaptureError::InvalidPlane)
                }
            }
            PixelFormat::Nv12 => {
                let luma_len = stride * height;
                let chroma_len = stride * (height / 2);
                match plane {
                    Plane::Y => Ok(&self.data[..luma_len]),
                    Plane::Uv => Ok(&self.data[luma_len..luma_len + chroma_len]),
                    _ => Err(CaptureError::InvalidPlane),
                }
            }
            PixelFormat::I420 => {
                let luma_len = stride * height;
                let chroma_stride = stride / 2;
                let chroma_len = chroma_stride * (height / 2);
                match plane {
                    Plane::Y => Ok(&self.data[..luma_len]),
                    Plane::U => Ok(&self.data[luma_len..luma_len + chroma_len]),
                    Plane::V => Ok(&self.data[luma_len + chroma_len..luma_len + chroma_len * 2]),
                    _ => Err(CaptureError::InvalidPlane),
                }
            }
        }
    }
}
