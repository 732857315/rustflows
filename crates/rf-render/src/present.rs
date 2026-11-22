use rf_capture::{Frame, FrameLayout, PixelFormat, Rect};
use rf_codec::DecodedFrame;

use crate::color::{ColorRange, YuvMatrix, convert_yuv_frame};
use crate::error::RenderError;
use crate::layout::{AspectFit, fit_tile};
use crate::scale::{PackedImage, ScaleFilter, scale_packed_region};
use crate::size::PixelSize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequencedFrame<'a> {
    pub sequence: u64,
    pub frame: &'a Frame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentOutcome {
    Presented { sequence: u64 },
    DroppedStale { sequence: u64, latest: u64 },
}

pub trait VideoPresenter {
    fn present(&mut self, frame: SequencedFrame<'_>) -> Result<PresentOutcome, RenderError>;

    fn present_decoded(&mut self, decoded: &DecodedFrame) -> Result<PresentOutcome, RenderError> {
        self.present(SequencedFrame {
            sequence: decoded.sequence(),
            frame: decoded.frame(),
        })
    }

    fn last_sequence(&self) -> Option<u64>;
    fn reset(&mut self);
}

#[derive(Debug)]
pub struct CpuPresenter {
    target: PixelSize,
    filter: ScaleFilter,
    fit: AspectFit,
    output: Frame,
    last_sequence: Option<u64>,
    presented: u64,
    dropped_stale: u64,
    matrix: YuvMatrix,
    range: ColorRange,
}

impl CpuPresenter {
    pub fn new(
        target: PixelSize,
        filter: ScaleFilter,
        fit: AspectFit,
    ) -> Result<Self, RenderError> {
        let layout = FrameLayout::tight(PixelFormat::Rgba8, target.width(), target.height())
            .map_err(|_| RenderError::InvalidDimensions {
                width: target.width(),
                height: target.height(),
            })?;
        let mut output = vec![0u8; layout.required_len()];
        for pixel in output.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
        let output = Frame::new(layout, output).map_err(|_| RenderError::InvalidDimensions {
            width: target.width(),
            height: target.height(),
        })?;
        Ok(Self {
            target,
            filter,
            fit,
            output,
            last_sequence: None,
            presented: 0,
            dropped_stale: 0,
            matrix: YuvMatrix::Bt709,
            range: ColorRange::Limited,
        })
    }

    pub fn with_color(mut self, matrix: YuvMatrix, range: ColorRange) -> Self {
        self.matrix = matrix;
        self.range = range;
        self
    }

    pub const fn target(&self) -> PixelSize {
        self.target
    }

    pub const fn output(&self) -> &Frame {
        &self.output
    }

    pub const fn presented_count(&self) -> u64 {
        self.presented
    }

    pub const fn dropped_stale(&self) -> u64 {
        self.dropped_stale
    }

    fn composite(&mut self, scaled: &Frame, destination: Rect) -> Result<(), RenderError> {
        let output_stride = self.output.stride() as usize;
        let output_len = self.output.data().len();
        let source_stride = scaled.stride() as usize;
        let row_bytes = scaled.width() as usize * 4;
        for row in 0..scaled.height() {
            let source_start = row as usize * source_stride;
            let source_end = source_start + row_bytes;
            let source_row =
                scaled
                    .data()
                    .get(source_start..source_end)
                    .ok_or(RenderError::BufferTooSmall {
                        required: source_end,
                        actual: scaled.data().len(),
                    })?;
            let destination_start = (destination.y() as usize + row as usize) * output_stride
                + destination.x() as usize * 4;
            let destination_end = destination_start + row_bytes;
            let destination_row = self
                .output
                .data_mut()
                .get_mut(destination_start..destination_end)
                .ok_or(RenderError::BufferTooSmall {
                    required: destination_end,
                    actual: output_len,
                })?;
            destination_row.copy_from_slice(source_row);
        }
        Ok(())
    }

    fn clear_output(&mut self) {
        for pixel in self.output.data_mut().chunks_exact_mut(4) {
            pixel.copy_from_slice(&[0, 0, 0, 255]);
        }
    }
}

impl VideoPresenter for CpuPresenter {
    fn present(&mut self, frame: SequencedFrame<'_>) -> Result<PresentOutcome, RenderError> {
        if let Some(latest) = self.last_sequence
            && frame.sequence <= latest
        {
            self.dropped_stale = self.dropped_stale.saturating_add(1);
            return Ok(PresentOutcome::DroppedStale {
                sequence: frame.sequence,
                latest,
            });
        }
        let converted = if frame.frame.format().is_yuv420() {
            Some(convert_yuv_frame(
                frame.frame,
                self.matrix,
                self.range,
                PixelFormat::Rgba8,
            )?)
        } else {
            None
        };
        let source = match &converted {
            Some(frame) => frame,
            None => frame.frame,
        };
        if !source.format().is_packed() {
            return Err(RenderError::UnsupportedFormat(source.format()));
        }
        let source_size = PixelSize::new(source.width(), source.height())?;
        let viewport =
            Rect::from_size(self.target.width(), self.target.height()).map_err(|_| {
                RenderError::InvalidDimensions {
                    width: self.target.width(),
                    height: self.target.height(),
                }
            })?;
        let (source_region, destination) = fit_tile(source_size, viewport, self.fit)?;
        let destination_size = PixelSize::new(destination.width(), destination.height())?;
        let packed = PackedImage::new(
            source.data(),
            source.width(),
            source.height(),
            source.stride() as usize,
            source.format(),
        );
        let scaled = scale_packed_region(
            packed,
            source_region,
            destination_size,
            self.filter,
            PixelFormat::Rgba8,
        )?;
        self.composite(&scaled, destination)?;
        self.last_sequence = Some(frame.sequence);
        self.presented = self.presented.saturating_add(1);
        Ok(PresentOutcome::Presented {
            sequence: frame.sequence,
        })
    }

    fn last_sequence(&self) -> Option<u64> {
        self.last_sequence
    }

    fn reset(&mut self) {
        self.last_sequence = None;
        self.clear_output();
    }
}
