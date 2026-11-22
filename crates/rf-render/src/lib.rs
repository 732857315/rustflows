mod color;
mod error;
mod layout;
mod present;
mod scale;
mod size;

pub use color::{
    ColorRange, YuvImage, YuvMatrix, YuvPlaneData, convert_yuv_frame, convert_yuv_to_rgb,
};
pub use error::RenderError;
pub use layout::{AspectFit, GridLayout, TilePlacement, TileRequest, fit_tile};
pub use present::{CpuPresenter, PresentOutcome, SequencedFrame, VideoPresenter};
pub use scale::{PackedImage, ScaleFilter, scale_frame, scale_packed_image, scale_packed_region};
pub use size::{MAX_RENDER_DIMENSION, PixelSize};

#[cfg(test)]
mod tests {
    use super::*;
    use rf_capture::{DisplayId, Frame, FrameLayout, PixelFormat};
    use rf_codec::DecodedFrame;

    fn display(raw: u64) -> DisplayId {
        DisplayId::new(raw).unwrap()
    }

    fn size(width: u32, height: u32) -> PixelSize {
        PixelSize::new(width, height).unwrap()
    }

    fn rgba_frame(width: u32, height: u32, value: [u8; 4]) -> Frame {
        let mut data = Vec::with_capacity(width as usize * height as usize * 4);
        for _ in 0..width * height {
            data.extend_from_slice(&value);
        }
        Frame::from_packed(PixelFormat::Rgba8, width, height, data).unwrap()
    }

    fn rgb_frame(width: u32, height: u32, value: [u8; 3]) -> Frame {
        let mut data = Vec::with_capacity(width as usize * height as usize * 3);
        for _ in 0..width * height {
            data.extend_from_slice(&value);
        }
        Frame::from_packed(PixelFormat::Rgb8, width, height, data).unwrap()
    }

    fn rgb_pixel(frame: &Frame, x: u32, y: u32) -> [u8; 3] {
        let bpp = frame.format().bytes_per_pixel().unwrap() as usize;
        let offset = y as usize * frame.stride() as usize + x as usize * bpp;
        [
            frame.data()[offset],
            frame.data()[offset + 1],
            frame.data()[offset + 2],
        ]
    }

    fn rgba_pixel(frame: &Frame, x: u32, y: u32) -> [u8; 4] {
        let offset = y as usize * frame.stride() as usize + x as usize * 4;
        [
            frame.data()[offset],
            frame.data()[offset + 1],
            frame.data()[offset + 2],
            frame.data()[offset + 3],
        ]
    }

    fn nv12_image<'a>(y: &'a [u8], uv: &'a [u8], width: u32, height: u32) -> YuvImage<'a> {
        YuvImage::new(
            width,
            height,
            YuvPlaneData::Nv12 {
                y,
                uv,
                y_stride: width as usize,
                uv_stride: width as usize,
            },
        )
    }

    fn i420_image<'a>(
        y: &'a [u8],
        u: &'a [u8],
        v: &'a [u8],
        width: u32,
        height: u32,
    ) -> YuvImage<'a> {
        YuvImage::new(
            width,
            height,
            YuvPlaneData::I420 {
                y,
                u,
                v,
                y_stride: width as usize,
                uv_stride: (width / 2) as usize,
            },
        )
    }

    fn nv12_frame(width: u32, height: u32, luma: u8, u: u8, v: u8) -> Frame {
        let layout = FrameLayout::new(PixelFormat::Nv12, width, height, width).unwrap();
        let mut data = vec![luma; width as usize * height as usize];
        let chroma = width as usize * (height as usize / 2);
        for index in 0..chroma {
            data.push(if index.is_multiple_of(2) { u } else { v });
        }
        Frame::new(layout, data).unwrap()
    }

    #[test]
    fn single_tile_contain_preserves_aspect_and_centers() {
        let layout = GridLayout::new(size(1000, 500), 1, 0, 0, AspectFit::Contain).unwrap();
        let tiles = [TileRequest::new(display(1), size(1000, 1000))];
        let placements = layout.layout(&tiles).unwrap();
        assert_eq!(placements.len(), 1);
        let placement = placements[0];
        assert_eq!(placement.display, display(1));
        assert_eq!(
            placement.cell,
            rf_capture::Rect::new(0, 0, 1000, 500).unwrap()
        );
        assert_eq!(
            placement.destination,
            rf_capture::Rect::new(250, 0, 500, 500).unwrap()
        );
        assert_eq!(
            placement.source,
            rf_capture::Rect::from_size(1000, 1000).unwrap()
        );
    }

    #[test]
    fn multi_tile_grid_uses_cells_and_keeps_source_aspect() {
        let layout = GridLayout::new(size(1000, 600), 2, 10, 10, AspectFit::Contain).unwrap();
        let tiles = [
            TileRequest::new(display(1), size(1920, 1080)),
            TileRequest::new(display(2), size(1920, 1080)),
            TileRequest::new(display(3), size(1920, 1080)),
            TileRequest::new(display(4), size(1920, 1080)),
        ];
        let placements = layout.layout(&tiles).unwrap();
        assert_eq!(placements.len(), 4);
        assert_eq!(
            placements[0].cell,
            rf_capture::Rect::new(10, 10, 485, 285).unwrap()
        );
        assert_eq!(
            placements[1].cell,
            rf_capture::Rect::new(505, 10, 485, 285).unwrap()
        );
        assert_eq!(
            placements[2].cell,
            rf_capture::Rect::new(10, 305, 485, 285).unwrap()
        );
        assert_eq!(
            placements[3].cell,
            rf_capture::Rect::new(505, 305, 485, 285).unwrap()
        );
        for placement in &placements {
            assert_eq!(placement.destination.width(), 485);
            assert_eq!(placement.destination.height(), 273);
            assert!(placement.cell.contains_rect(placement.destination));
        }
    }

    #[test]
    fn cover_crops_source_and_stays_clipped_to_cell() {
        let layout = GridLayout::new(size(1000, 500), 1, 0, 0, AspectFit::Cover).unwrap();
        let placements = layout
            .layout(&[TileRequest::new(display(1), size(400, 300))])
            .unwrap();
        let placement = placements[0];
        assert_eq!(
            placement.cell,
            rf_capture::Rect::new(0, 0, 1000, 500).unwrap()
        );
        assert_eq!(placement.destination, placement.cell);
        assert_eq!(
            placement.source,
            rf_capture::Rect::new(0, 50, 400, 200).unwrap()
        );

        let contain = GridLayout::new(size(1000, 500), 1, 0, 0, AspectFit::Contain).unwrap();
        let placement = contain
            .layout(&[TileRequest::new(display(1), size(400, 300))])
            .unwrap()[0];
        assert_eq!(placement.destination.width(), 667);
        assert_eq!(placement.destination.height(), 500);
        assert_eq!(placement.destination.x(), 166);
        assert!(placement.cell.contains_rect(placement.destination));
    }

    #[test]
    fn grid_rejects_invalid_columns_and_spacing() {
        assert!(matches!(
            GridLayout::new(size(100, 100), 0, 0, 0, AspectFit::Contain),
            Err(RenderError::InvalidColumns(0))
        ));
        assert!(matches!(
            GridLayout::new(size(10, 10), 1, 0, 6, AspectFit::Contain),
            Err(RenderError::InsufficientGridSpace)
        ));
        let layout = GridLayout::new(size(20, 10), 2, 0, 5, AspectFit::Contain).unwrap();
        assert!(matches!(
            layout.layout(&[
                TileRequest::new(display(1), size(10, 10)),
                TileRequest::new(display(2), size(10, 10)),
            ]),
            Err(RenderError::InsufficientGridSpace)
        ));
    }

    #[test]
    fn nearest_scaling_uses_center_mapping() {
        let data = [0u8, 0, 0, 255, 255, 255];
        let source = PackedImage::new(&data, 2, 1, 6, PixelFormat::Rgb8);
        let scaled =
            scale_packed_image(source, size(4, 1), ScaleFilter::Nearest, PixelFormat::Rgb8)
                .unwrap();
        assert_eq!(rgb_pixel(&scaled, 0, 0), [0, 0, 0]);
        assert_eq!(rgb_pixel(&scaled, 1, 0), [0, 0, 0]);
        assert_eq!(rgb_pixel(&scaled, 2, 0), [255, 255, 255]);
        assert_eq!(rgb_pixel(&scaled, 3, 0), [255, 255, 255]);
    }

    #[test]
    fn bilinear_scaling_interpolates_channels() {
        let data = [0u8, 0, 0, 255, 255, 255];
        let source = PackedImage::new(&data, 2, 1, 6, PixelFormat::Rgb8);
        let scaled =
            scale_packed_image(source, size(4, 1), ScaleFilter::Bilinear, PixelFormat::Rgb8)
                .unwrap();
        assert_eq!(rgb_pixel(&scaled, 0, 0), [0, 0, 0]);
        assert_eq!(rgb_pixel(&scaled, 1, 0), [64, 64, 64]);
        assert_eq!(rgb_pixel(&scaled, 2, 0), [191, 191, 191]);
        assert_eq!(rgb_pixel(&scaled, 3, 0), [255, 255, 255]);
    }

    #[test]
    fn scaling_converts_bgra_to_rgba_and_checks_buffers() {
        let data = [10u8, 20, 30, 40];
        let source = PackedImage::new(&data, 1, 1, 4, PixelFormat::Bgra8);
        let scaled =
            scale_packed_image(source, size(1, 1), ScaleFilter::Nearest, PixelFormat::Rgba8)
                .unwrap();
        assert_eq!(rgba_pixel(&scaled, 0, 0), [30, 20, 10, 255]);

        let malformed = PackedImage::new(&[0u8; 16], 4, 2, 8, PixelFormat::Rgba8);
        assert!(matches!(
            scale_packed_image(
                malformed,
                size(4, 2),
                ScaleFilter::Nearest,
                PixelFormat::Rgba8
            ),
            Err(RenderError::InvalidStride {
                stride: 8,
                minimum: 16
            })
        ));
        let short = PackedImage::new(&[0u8; 20], 4, 2, 16, PixelFormat::Rgba8);
        assert!(matches!(
            scale_packed_image(short, size(4, 2), ScaleFilter::Nearest, PixelFormat::Rgba8),
            Err(RenderError::BufferTooSmall {
                required: 32,
                actual: 20
            })
        ));
        let yuv = PackedImage::new(&[0u8; 6], 2, 2, 2, PixelFormat::Nv12);
        assert!(matches!(
            scale_packed_image(yuv, size(2, 2), ScaleFilter::Nearest, PixelFormat::Rgba8),
            Err(RenderError::UnsupportedFormat(PixelFormat::Nv12))
        ));
        let source = PackedImage::new(&[0u8; 16], 2, 2, 8, PixelFormat::Rgba8);
        assert!(matches!(
            scale_packed_region(
                source,
                rf_capture::Rect::new(1, 1, 2, 2).unwrap(),
                size(2, 2),
                ScaleFilter::Nearest,
                PixelFormat::Rgba8
            ),
            Err(RenderError::InvalidSourceRegion)
        ));
    }

    #[test]
    fn scale_frame_wrapper_uses_capture_layout() {
        let source = rgb_frame(2, 1, [0, 0, 0]);
        let scaled = scale_frame(&source, size(4, 1), ScaleFilter::Nearest).unwrap();
        assert_eq!(scaled.format(), PixelFormat::Rgb8);
        assert_eq!(scaled.stride(), 12);
        assert_eq!(rgb_pixel(&scaled, 0, 0), [0, 0, 0]);
    }

    #[test]
    fn yuv_limited_black_white_and_full_red() {
        let y = [16u8; 4];
        let uv = [128u8; 2];
        let image = nv12_image(&y, &uv, 2, 2);
        let mut out = [0u8; 16];
        convert_yuv_to_rgb(
            &image,
            YuvMatrix::Bt601,
            ColorRange::Limited,
            PixelFormat::Rgba8,
            &mut out,
            8,
        )
        .unwrap();
        assert_eq!(
            out,
            [0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255]
        );

        let y = [235u8; 4];
        let image = nv12_image(&y, &uv, 2, 2);
        convert_yuv_to_rgb(
            &image,
            YuvMatrix::Bt709,
            ColorRange::Limited,
            PixelFormat::Rgba8,
            &mut out,
            8,
        )
        .unwrap();
        assert_eq!(
            out,
            [
                255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255
            ]
        );

        let y = [76u8; 4];
        let uv = [85u8, 255];
        let image = nv12_image(&y, &uv, 2, 2);
        convert_yuv_to_rgb(
            &image,
            YuvMatrix::Bt601,
            ColorRange::Full,
            PixelFormat::Rgba8,
            &mut out,
            8,
        )
        .unwrap();
        assert_eq!(out[0], 254);
        assert_eq!(out[1], 0);
        assert_eq!(out[2], 0);
        assert_eq!(out[3], 255);
    }

    #[test]
    fn nv12_and_i420_produce_the_same_rgb() {
        let luma = [76u8; 4];
        let uv = [85u8, 255];
        let u = [85u8];
        let v = [255u8];
        let nv12 = nv12_image(&luma, &uv, 2, 2);
        let i420 = i420_image(&luma, &u, &v, 2, 2);
        let mut nv12_out = [0u8; 12];
        let mut i420_out = [0u8; 12];
        convert_yuv_to_rgb(
            &nv12,
            YuvMatrix::Bt601,
            ColorRange::Full,
            PixelFormat::Rgb8,
            &mut nv12_out,
            6,
        )
        .unwrap();
        convert_yuv_to_rgb(
            &i420,
            YuvMatrix::Bt601,
            ColorRange::Full,
            PixelFormat::Rgb8,
            &mut i420_out,
            6,
        )
        .unwrap();
        assert_eq!(nv12_out, i420_out);
        assert!(nv12_out[0] >= 250);
        assert!(nv12_out[1] <= 2);
        assert!(nv12_out[2] <= 2);
    }

    #[test]
    fn yuv_conversion_checks_strides_buffers_and_formats() {
        let y = [16u8; 4];
        let uv = [128u8; 2];
        let short_y = YuvImage::new(
            2,
            2,
            YuvPlaneData::Nv12 {
                y: &y,
                uv: &uv,
                y_stride: 1,
                uv_stride: 2,
            },
        );
        let mut out = [0u8; 16];
        assert!(matches!(
            convert_yuv_to_rgb(
                &short_y,
                YuvMatrix::Bt601,
                ColorRange::Limited,
                PixelFormat::Rgba8,
                &mut out,
                8
            ),
            Err(RenderError::InvalidStride {
                stride: 1,
                minimum: 2
            })
        ));
        let short_uv = YuvImage::new(
            2,
            2,
            YuvPlaneData::Nv12 {
                y: &y,
                uv: &uv,
                y_stride: 2,
                uv_stride: 1,
            },
        );
        assert!(matches!(
            convert_yuv_to_rgb(
                &short_uv,
                YuvMatrix::Bt601,
                ColorRange::Limited,
                PixelFormat::Rgba8,
                &mut out,
                8
            ),
            Err(RenderError::InvalidStride {
                stride: 1,
                minimum: 2
            })
        ));
        let short_data = YuvImage::new(
            2,
            2,
            YuvPlaneData::Nv12 {
                y: &y[..2],
                uv: &uv,
                y_stride: 2,
                uv_stride: 2,
            },
        );
        assert!(matches!(
            convert_yuv_to_rgb(
                &short_data,
                YuvMatrix::Bt601,
                ColorRange::Limited,
                PixelFormat::Rgba8,
                &mut out,
                8
            ),
            Err(RenderError::BufferTooSmall {
                required: 4,
                actual: 2
            })
        ));
        let odd = YuvImage::new(
            3,
            2,
            YuvPlaneData::Nv12 {
                y: &y,
                uv: &uv,
                y_stride: 3,
                uv_stride: 3,
            },
        );
        assert!(matches!(
            convert_yuv_to_rgb(
                &odd,
                YuvMatrix::Bt601,
                ColorRange::Limited,
                PixelFormat::Rgba8,
                &mut out,
                8
            ),
            Err(RenderError::OddDimensions {
                width: 3,
                height: 2
            })
        ));
        let image = nv12_image(&y, &uv, 2, 2);
        assert!(matches!(
            convert_yuv_to_rgb(
                &image,
                YuvMatrix::Bt601,
                ColorRange::Limited,
                PixelFormat::Nv12,
                &mut out,
                8
            ),
            Err(RenderError::UnsupportedFormat(PixelFormat::Nv12))
        ));
        assert!(matches!(
            convert_yuv_to_rgb(
                &image,
                YuvMatrix::Bt601,
                ColorRange::Limited,
                PixelFormat::Rgba8,
                &mut out,
                4
            ),
            Err(RenderError::InvalidStride {
                stride: 4,
                minimum: 8
            })
        ));
        assert!(matches!(
            convert_yuv_to_rgb(
                &image,
                YuvMatrix::Bt601,
                ColorRange::Limited,
                PixelFormat::Rgba8,
                &mut out[..4],
                8
            ),
            Err(RenderError::BufferTooSmall {
                required: 16,
                actual: 4
            })
        ));
    }

    #[test]
    fn yuv_frame_conversion_wraps_capture_frame() {
        let frame = nv12_frame(2, 2, 235, 128, 128);
        let converted = convert_yuv_frame(
            &frame,
            YuvMatrix::Bt709,
            ColorRange::Limited,
            PixelFormat::Rgba8,
        )
        .unwrap();
        assert_eq!(converted.format(), PixelFormat::Rgba8);
        assert_eq!(rgba_pixel(&converted, 0, 0), [255, 255, 255, 255]);
        let rgb = rgb_frame(2, 2, [1, 2, 3]);
        assert!(matches!(
            convert_yuv_frame(
                &rgb,
                YuvMatrix::Bt709,
                ColorRange::Limited,
                PixelFormat::Rgba8
            ),
            Err(RenderError::UnsupportedFormat(PixelFormat::Rgb8))
        ));
    }

    #[test]
    fn presenter_keeps_only_newer_sequences() {
        let mut presenter =
            CpuPresenter::new(size(4, 4), ScaleFilter::Nearest, AspectFit::Contain).unwrap();
        let red = rgba_frame(2, 2, [255, 0, 0, 255]);
        assert_eq!(
            presenter
                .present(SequencedFrame {
                    sequence: 2,
                    frame: &red
                })
                .unwrap(),
            PresentOutcome::Presented { sequence: 2 }
        );
        assert_eq!(rgba_pixel(presenter.output(), 0, 0), [255, 0, 0, 255]);
        let stale = rgba_frame(2, 2, [0, 255, 0, 255]);
        assert_eq!(
            presenter
                .present(SequencedFrame {
                    sequence: 1,
                    frame: &stale
                })
                .unwrap(),
            PresentOutcome::DroppedStale {
                sequence: 1,
                latest: 2
            }
        );
        assert_eq!(rgba_pixel(presenter.output(), 0, 0), [255, 0, 0, 255]);
        let green = rgba_frame(2, 2, [0, 255, 0, 255]);
        presenter
            .present(SequencedFrame {
                sequence: 3,
                frame: &green,
            })
            .unwrap();
        assert_eq!(rgba_pixel(presenter.output(), 0, 0), [0, 255, 0, 255]);
        assert_eq!(presenter.last_sequence(), Some(3));
        assert_eq!(presenter.presented_count(), 2);
        assert_eq!(presenter.dropped_stale(), 1);
    }

    #[test]
    fn presenter_letterboxes_and_cover_fills() {
        let red = rgba_frame(2, 2, [255, 0, 0, 255]);
        let mut presenter =
            CpuPresenter::new(size(8, 4), ScaleFilter::Bilinear, AspectFit::Contain).unwrap();
        presenter
            .present(SequencedFrame {
                sequence: 1,
                frame: &red,
            })
            .unwrap();
        assert_eq!(rgba_pixel(presenter.output(), 0, 0), [0, 0, 0, 255]);
        assert_eq!(rgba_pixel(presenter.output(), 1, 1), [0, 0, 0, 255]);
        assert_eq!(rgba_pixel(presenter.output(), 2, 0), [255, 0, 0, 255]);
        assert_eq!(rgba_pixel(presenter.output(), 5, 3), [255, 0, 0, 255]);
        assert_eq!(rgba_pixel(presenter.output(), 6, 0), [0, 0, 0, 255]);

        let wide = rgba_frame(4, 2, [0, 0, 255, 255]);
        let mut cover =
            CpuPresenter::new(size(8, 4), ScaleFilter::Nearest, AspectFit::Cover).unwrap();
        cover
            .present(SequencedFrame {
                sequence: 1,
                frame: &wide,
            })
            .unwrap();
        for y in 0..4 {
            for x in 0..8 {
                assert_eq!(rgba_pixel(cover.output(), x, y), [0, 0, 255, 255]);
            }
        }
    }

    #[test]
    fn presenter_accepts_yuv_and_decoded_frames() {
        let yuv = nv12_frame(2, 2, 235, 128, 128);
        let mut presenter =
            CpuPresenter::new(size(2, 2), ScaleFilter::Nearest, AspectFit::Contain).unwrap();
        assert_eq!(
            presenter
                .present(SequencedFrame {
                    sequence: 1,
                    frame: &yuv
                })
                .unwrap(),
            PresentOutcome::Presented { sequence: 1 }
        );
        assert_eq!(rgba_pixel(presenter.output(), 0, 0), [255, 255, 255, 255]);

        let decoded = DecodedFrame::new(rgba_frame(2, 2, [0, 128, 255, 255]), 5, 99, true);
        assert_eq!(
            presenter.present_decoded(&decoded).unwrap(),
            PresentOutcome::Presented { sequence: 5 }
        );
        assert_eq!(presenter.last_sequence(), Some(5));
        assert_eq!(rgba_pixel(presenter.output(), 0, 0), [0, 128, 255, 255]);
    }

    #[test]
    fn presenter_reset_clears_schedule_and_output() {
        let mut presenter =
            CpuPresenter::new(size(2, 2), ScaleFilter::Nearest, AspectFit::Contain).unwrap();
        let red = rgba_frame(2, 2, [255, 0, 0, 255]);
        presenter
            .present(SequencedFrame {
                sequence: 9,
                frame: &red,
            })
            .unwrap();
        presenter.reset();
        assert_eq!(presenter.last_sequence(), None);
        assert_eq!(rgba_pixel(presenter.output(), 0, 0), [0, 0, 0, 255]);
        assert_eq!(
            presenter
                .present(SequencedFrame {
                    sequence: 1,
                    frame: &red
                })
                .unwrap(),
            PresentOutcome::Presented { sequence: 1 }
        );
    }
}
