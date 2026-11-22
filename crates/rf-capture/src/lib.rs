mod cursor;
mod display;
mod error;
mod frame;
mod geometry;
mod id;
mod source;

pub use cursor::CursorState;
pub use display::{DisplayChange, DisplayDescriptor, DisplayTopology, TopologyDiff};
pub use error::CaptureError;
pub use frame::{Frame, FrameLayout, MAX_FRAME_DIMENSION, MAX_STRIDE, PixelFormat, Plane};
pub use geometry::{DamageRect, MAX_RECT_EXTENT, Point, Rect};
pub use id::{
    DisplayId, MAX_DISPLAY_DIMENSION, MAX_LOGICAL_DIMENSION, MAX_REFRESH_MILLI_HZ,
    MAX_SCALE_PERMILLE, MIN_REFRESH_MILLI_HZ, MIN_SCALE_PERMILLE, RefreshRate, Rotation,
    ScaleFactor, TopologyEpoch,
};
pub use source::{CaptureSource, CapturedFrame, MemoryCaptureSource, SyntheticCaptureSource};

#[cfg(test)]
mod tests {
    use super::*;

    fn display_id(raw: u64) -> DisplayId {
        DisplayId::new(raw).unwrap()
    }

    fn epoch(raw: u64) -> TopologyEpoch {
        TopologyEpoch::new(raw).unwrap()
    }

    fn scale(permille: u32) -> ScaleFactor {
        ScaleFactor::from_permille(permille).unwrap()
    }

    fn refresh(hz: u32) -> RefreshRate {
        RefreshRate::from_hz(hz).unwrap()
    }

    fn descriptor(
        raw_id: u64,
        physical: Rect,
        logical: Rect,
        scale_permille: u32,
        rotation: Rotation,
        epoch_raw: u64,
    ) -> DisplayDescriptor {
        DisplayDescriptor::new(
            display_id(raw_id),
            physical,
            logical,
            scale(scale_permille),
            rotation,
            refresh(60),
            epoch(epoch_raw),
        )
        .unwrap()
    }

    fn simple_descriptor(
        raw_id: u64,
        width: u32,
        height: u32,
        epoch_raw: u64,
    ) -> DisplayDescriptor {
        descriptor(
            raw_id,
            Rect::from_size(width, height).unwrap(),
            Rect::from_size(width, height).unwrap(),
            1000,
            Rotation::None,
            epoch_raw,
        )
    }

    fn topology(epoch_raw: u64, displays: Vec<DisplayDescriptor>) -> DisplayTopology {
        DisplayTopology::new(epoch(epoch_raw), displays).unwrap()
    }

    fn frame(
        display: DisplayId,
        epoch_raw: u64,
        sequence: u64,
        at_ns: u64,
        width: u32,
        height: u32,
        fill: u8,
    ) -> CapturedFrame {
        let layout = FrameLayout::tight(PixelFormat::Bgra8, width, height).unwrap();
        CapturedFrame::new(
            display,
            epoch(epoch_raw),
            sequence,
            at_ns,
            Frame::filled(layout, fill),
            vec![DamageRect::full(width, height).unwrap()],
        )
        .unwrap()
    }

    #[test]
    fn ids_scales_and_refresh_are_validated() {
        assert!(DisplayId::new(0).is_err());
        assert_eq!(DisplayId::new(42).unwrap().raw(), 42);
        assert!(TopologyEpoch::new(0).is_err());
        assert!(ScaleFactor::from_permille(249).is_err());
        assert!(ScaleFactor::from_permille(8001).is_err());
        assert_eq!(ScaleFactor::from_percent(150).unwrap().permille(), 1500);
        assert_eq!(scale(1500).scaled(1920), 2880);
        assert!(RefreshRate::from_hz(0).is_err());
        assert_eq!(refresh(60).milli_hz(), 60_000);
        assert!(RefreshRate::from_milli_hz(999).is_err());
    }

    #[test]
    fn rect_validation_intersection_and_clamping() {
        let bounds = Rect::new(0, 0, 100, 50).unwrap();
        let inner = Rect::new(50, 25, 100, 100).unwrap();
        assert_eq!(
            inner.clamp_to(bounds),
            Some(Rect::new(50, 25, 50, 25).unwrap())
        );
        assert!(bounds.contains_point(Point::new(99, 49)));
        assert!(!bounds.contains_point(Point::new(100, 49)));
        assert!(bounds.contains_rect(Rect::new(10, 10, 20, 20).unwrap()));
        assert_eq!(
            bounds.intersection(Rect::new(100, 0, 10, 10).unwrap()),
            None
        );
        assert!(Rect::new(0, 0, 0, 10).is_err());
        assert!(Rect::new(i32::MAX, 0, 2, 2).is_err());
        assert!(Rect::new(0, 0, MAX_RECT_EXTENT + 1, 1).is_err());
        assert_eq!(
            bounds.translated(5, 5).unwrap(),
            Rect::new(5, 5, 100, 50).unwrap()
        );
    }

    #[test]
    fn damage_validation_and_clamping() {
        let damage = DamageRect::new(90, 40, 20, 20).unwrap();
        assert!(damage.validate_within(100, 50).is_err());
        assert_eq!(
            damage.clamp_to(100, 50),
            Some(DamageRect::new(90, 40, 10, 10).unwrap())
        );
        assert_eq!(damage.clamp_to(80, 30), None);
        assert_eq!(
            DamageRect::new(0, 0, 10, 10)
                .unwrap()
                .intersection(DamageRect::new(5, 5, 10, 10).unwrap()),
            Some(DamageRect::new(5, 5, 5, 5).unwrap())
        );
        assert!(DamageRect::new(0, 0, 0, 1).is_err());
    }

    #[test]
    fn frame_layouts_check_stride_size_and_planes() {
        let layout = FrameLayout::new(PixelFormat::Bgra8, 2, 2, 8).unwrap();
        assert_eq!(layout.required_len(), 16);
        assert!(matches!(
            FrameLayout::new(PixelFormat::Bgra8, 2, 2, 4),
            Err(CaptureError::InvalidStride {
                stride: 4,
                minimum: 8
            })
        ));
        let packed = Frame::filled(layout, 7);
        assert_eq!(packed.plane(Plane::Packed).unwrap().len(), 16);
        assert!(packed.plane(Plane::Y).is_err());
        assert!(matches!(
            Frame::new(layout, vec![0; 15]),
            Err(CaptureError::InvalidFrameBuffer {
                expected: 16,
                actual: 15
            })
        ));

        let nv12 = FrameLayout::new(PixelFormat::Nv12, 2, 2, 2).unwrap();
        assert_eq!(nv12.required_len(), 6);
        assert_eq!(nv12.chroma_stride(), Some(2));
        let nv12_frame = Frame::filled(nv12, 1);
        assert_eq!(nv12_frame.plane(Plane::Y).unwrap().len(), 4);
        assert_eq!(nv12_frame.plane(Plane::Uv).unwrap().len(), 2);
        assert!(nv12_frame.plane(Plane::U).is_err());

        let i420 = FrameLayout::new(PixelFormat::I420, 2, 2, 2).unwrap();
        assert_eq!(i420.required_len(), 6);
        let i420_frame = Frame::filled(i420, 2);
        assert_eq!(i420_frame.plane(Plane::Y).unwrap().len(), 4);
        assert_eq!(i420_frame.plane(Plane::U).unwrap().len(), 1);
        assert_eq!(i420_frame.plane(Plane::V).unwrap().len(), 1);
        assert!(i420_frame.plane(Plane::Uv).is_err());

        assert!(matches!(
            FrameLayout::new(PixelFormat::I420, 3, 2, 4),
            Err(CaptureError::OddYuvDimensions {
                width: 3,
                height: 2
            })
        ));
        assert!(FrameLayout::new(PixelFormat::Nv12, 2, 2, 3).is_err());
        assert!(FrameLayout::new(PixelFormat::Rgb8, 0, 2, 3).is_err());
    }

    #[test]
    fn descriptor_checks_scale_and_rotation() {
        let normal = descriptor(
            1,
            Rect::from_size(1920, 1080).unwrap(),
            Rect::from_size(1920, 1080).unwrap(),
            1000,
            Rotation::None,
            3,
        );
        assert_eq!(normal.pixel_size(), (1920, 1080));
        assert_eq!(normal.logical_size(), (1920, 1080));

        let hidpi = descriptor(
            2,
            Rect::from_size(3840, 2160).unwrap(),
            Rect::from_size(1920, 1080).unwrap(),
            2000,
            Rotation::None,
            3,
        );
        assert_eq!(hidpi.scale().permille(), 2000);

        let rotated = descriptor(
            3,
            Rect::from_size(1920, 1080).unwrap(),
            Rect::from_size(1080, 1920).unwrap(),
            1000,
            Rotation::Rotate90,
            3,
        );
        assert_eq!(rotated.rotation().degrees(), 90);

        assert!(matches!(
            DisplayDescriptor::new(
                display_id(9),
                Rect::from_size(1000, 800).unwrap(),
                Rect::from_size(800, 800).unwrap(),
                scale(1000),
                Rotation::None,
                refresh(60),
                epoch(3)
            ),
            Err(CaptureError::DisplayGeometryMismatch { .. })
        ));
    }

    #[test]
    fn topology_matching_uses_stable_ids() {
        let first = topology(
            7,
            vec![
                simple_descriptor(1, 1920, 1080, 7),
                simple_descriptor(2, 1280, 720, 7),
            ],
        );
        let moved = descriptor(
            1,
            Rect::new(100, 0, 1920, 1080).unwrap(),
            Rect::new(100, 0, 1920, 1080).unwrap(),
            1000,
            Rotation::None,
            8,
        );
        let added = simple_descriptor(3, 2560, 1440, 8);
        let second = topology(8, vec![added.clone(), moved]);
        let diff = first.diff(&second);
        assert_eq!(diff.from_epoch, 7);
        assert_eq!(diff.to_epoch, 8);
        assert_eq!(diff.changed.len(), 1);
        assert_eq!(diff.changed[0].id, display_id(1));
        assert_eq!(diff.removed.len(), 1);
        assert_eq!(diff.removed[0].id(), display_id(2));
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.added[0].id(), display_id(3));
        assert!(diff.unchanged.is_empty());
        assert!(diff.has_changes());
        assert_eq!(second.find(display_id(3)).unwrap(), &added);
        assert!(second.contains(display_id(1)));
        assert!(!second.contains(display_id(2)));
    }

    #[test]
    fn topology_rejects_duplicates_and_epoch_mismatch() {
        let one = simple_descriptor(1, 100, 100, 5);
        assert!(matches!(
            DisplayTopology::new(epoch(5), vec![one.clone(), one]),
            Err(CaptureError::DuplicateDisplay { .. })
        ));
        assert!(matches!(
            DisplayTopology::new(epoch(6), vec![simple_descriptor(1, 100, 100, 5)]),
            Err(CaptureError::DisplayEpochMismatch { .. })
        ));
    }

    #[test]
    fn cursor_clamps_to_display_bounds() {
        let cursor = CursorState::new(true, Point::new(200, -10), Point::new(2, 2), 9);
        let clamped = cursor.clamped_to(Rect::new(0, 0, 100, 50).unwrap());
        assert_eq!(clamped.position(), Point::new(99, 0));
        assert_eq!(clamped.hotspot(), Point::new(2, 2));
        assert_eq!(clamped.shape_id(), 9);
        assert!(clamped.is_visible());
        assert!(!CursorState::hidden().is_visible());
    }

    #[test]
    fn memory_source_gates_on_caller_time_and_validates_frames() {
        let topo = topology(4, vec![simple_descriptor(1, 4, 4, 4)]);
        let id = display_id(1);
        let mut source = MemoryCaptureSource::new(topo);
        source.push(frame(id, 4, 1, 1_000, 4, 4, 9)).unwrap();
        assert_eq!(source.queued(id), 1);
        assert!(source.poll_capture(id, 999).unwrap().is_none());
        let captured = source.poll_capture(id, 1_000).unwrap().unwrap();
        assert_eq!(captured.sequence(), 1);
        assert_eq!(captured.frame().data()[0], 9);
        assert!(source.poll_capture(id, 2_000).unwrap().is_none());

        assert!(matches!(
            source.push(frame(display_id(2), 4, 2, 0, 4, 4, 0)),
            Err(CaptureError::UnknownDisplay { .. })
        ));
        assert!(matches!(
            source.push(frame(id, 3, 2, 0, 4, 4, 0)),
            Err(CaptureError::FrameEpochMismatch { .. })
        ));
        assert!(matches!(
            source.push(frame(id, 4, 2, 0, 8, 8, 0)),
            Err(CaptureError::FrameSizeMismatch { .. })
        ));
        assert!(source.poll_capture(display_id(2), 0).is_err());
    }

    #[test]
    fn memory_source_applies_hotplug_by_stable_id() {
        let topo = topology(4, vec![simple_descriptor(1, 4, 4, 4)]);
        let id = display_id(1);
        let mut source = MemoryCaptureSource::new(topo);
        source.push(frame(id, 4, 1, 0, 4, 4, 1)).unwrap();
        let next = topology(
            5,
            vec![descriptor(
                1,
                Rect::new(10, 0, 4, 4).unwrap(),
                Rect::new(10, 0, 4, 4).unwrap(),
                1000,
                Rotation::None,
                5,
            )],
        );
        let diff = source.replace_topology(next).unwrap();
        assert_eq!(diff.changed.len(), 1);
        assert_eq!(source.queued(id), 0);
        assert!(source.poll_capture(id, 100).unwrap().is_none());
        assert!(matches!(
            source.replace_topology(topology(4, vec![simple_descriptor(1, 4, 4, 4)])),
            Err(CaptureError::StaleTopology {
                current: 5,
                offered: 4
            })
        ));
    }

    #[test]
    fn synthetic_source_is_deterministic_and_uses_caller_time() {
        let topo = topology(2, vec![simple_descriptor(1, 4, 4, 2)]);
        let id = display_id(1);
        let mut source = SyntheticCaptureSource::new(topo, 10).unwrap();
        source.set_cursor(CursorState::new(
            true,
            Point::new(1, 2),
            Point::new(0, 0),
            3,
        ));
        let first = source.poll_capture(id, 0).unwrap().unwrap();
        assert_eq!(first.sequence(), 1);
        assert_eq!(first.captured_at_ns(), 0);
        assert_eq!(first.damage(), &[DamageRect::full(4, 4).unwrap()]);
        assert_eq!(first.frame().data()[3], 255);
        assert_eq!(first.frame().data()[0], 1);
        assert!(source.poll_capture(id, 5).unwrap().is_none());
        let second = source.poll_capture(id, 10).unwrap().unwrap();
        assert_eq!(second.sequence(), 2);
        assert_eq!(second.frame().data()[0], 2);
        let third = source.poll_capture(id, 100).unwrap().unwrap();
        assert_eq!(third.sequence(), 3);
        assert!(source.poll_capture(id, 105).unwrap().is_none());
        assert_eq!(source.interval_ns(), 10);
        assert_eq!(source.cursor().position(), Point::new(1, 2));
        assert!(source.poll_capture(display_id(9), 0).is_err());
        assert!(matches!(
            SyntheticCaptureSource::new(topology(2, vec![]), 0),
            Err(CaptureError::InvalidInterval)
        ));
    }
}
