mod allocation;
mod bitrate;
mod decoder;
mod error;
mod latest;
mod pacing;
mod queue;
mod subscription;

pub use allocation::{TileAllocation, TileDemand, allocate_fair};
pub use bitrate::{
    BitrateChange, BitrateConfig, BitrateEstimator, BitrateUpdate, CongestionSample, MAX_LOSS_PPM,
    MAX_SAMPLE_RTT_MS,
};
pub use decoder::{DecodeMode, DecoderCounts, DecoderPolicy, DecoderSessions};
pub use error::MediaError;
pub use latest::{CapturedFrameSlot, DecodedFrameSlot, LatestFrameSlot, SlotOffer, SlotStats};
pub use pacing::{FramePacer, NANOS_PER_SECOND, PaceOutcome};
pub use queue::{BoundedQueue, CapturedFrameQueue, DropPolicy, EncodedFrameQueue, Enqueue};
pub use subscription::{
    MAX_SUBSCRIPTION_DIMENSION, MAX_SUBSCRIPTION_FPS, QualityTier, Subscription, SubscriptionBook,
    ViewId,
};

#[cfg(test)]
mod tests {
    use super::*;
    use rf_capture::PixelFormat;
    use rf_codec::{CodecKind, EncodedFrame, EncodedFrameMeta};

    fn view(raw: u64) -> ViewId {
        ViewId::new(raw).unwrap()
    }

    fn sample(loss_ppm: u32, rtt_ms: u32) -> CongestionSample {
        CongestionSample::new(loss_ppm, rtt_ms).unwrap()
    }

    fn demand(raw: u64, weight: u32, min_bps: u32, max_bps: u32, active: bool) -> TileDemand {
        TileDemand::new(view(raw), weight, min_bps, max_bps, active).unwrap()
    }

    #[test]
    fn latest_slot_keeps_only_the_newest_sequence() {
        let mut slot = LatestFrameSlot::new();
        assert!(slot.is_empty());
        assert_eq!(slot.offer(1, "one"), SlotOffer::Stored { replaced: None });
        assert_eq!(slot.offer(1, "duplicate"), SlotOffer::Stale("duplicate"));
        assert_eq!(slot.latest_sequence(), Some(1));
        assert_eq!(
            slot.offer(2, "two"),
            SlotOffer::Stored {
                replaced: Some("one")
            }
        );
        assert_eq!(slot.peek(), Some((2, &"two")));
        let stats = slot.stats();
        assert_eq!(stats.published, 2);
        assert_eq!(stats.overwritten, 1);
        assert_eq!(stats.stale_dropped, 1);
        assert_eq!(slot.take(), Some((2, "two")));
        assert!(slot.is_empty());
        assert_eq!(slot.stats().taken, 1);
        assert_eq!(
            slot.offer(2, "two-again"),
            SlotOffer::Stored { replaced: None }
        );
        assert_eq!(slot.offer(0, "old"), SlotOffer::Stale("old"));
    }

    #[test]
    fn bounded_queue_drops_capture_before_encode() {
        let mut queue = BoundedQueue::new(2).unwrap();
        assert_eq!(queue.push(1), Enqueue::Queued);
        assert_eq!(queue.push(2), Enqueue::Queued);
        assert!(queue.is_full());
        assert_eq!(queue.push(3), Enqueue::Replaced(1));
        assert_eq!(queue.iter().copied().collect::<Vec<_>>(), vec![2, 3]);
        assert_eq!(queue.accepted(), 3);
        assert_eq!(queue.dropped(), 1);
        assert_eq!(queue.pop(), Some(2));
        assert_eq!(queue.pop(), Some(3));
        assert!(queue.is_empty());

        let mut reject = BoundedQueue::with_policy(2, DropPolicy::Newest).unwrap();
        assert_eq!(reject.push(1), Enqueue::Queued);
        assert_eq!(reject.push(2), Enqueue::Queued);
        assert_eq!(reject.push(3), Enqueue::Rejected(3));
        assert_eq!(reject.iter().copied().collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(reject.dropped(), 1);
        assert!(matches!(
            BoundedQueue::<u8>::new(0),
            Err(MediaError::QueueCapacityZero)
        ));
    }

    #[test]
    fn subscriptions_are_validated_and_independent_per_view() {
        assert!(ViewId::new(0).is_err());
        assert!(matches!(
            Subscription::new(view(1), 0, 100, 60, QualityTier::Low),
            Err(MediaError::InvalidDimensions { .. })
        ));
        assert!(matches!(
            Subscription::new(
                view(1),
                MAX_SUBSCRIPTION_DIMENSION + 1,
                100,
                60,
                QualityTier::Low
            ),
            Err(MediaError::InvalidDimensions { .. })
        ));
        assert!(matches!(
            Subscription::new(view(1), 100, 100, 0, QualityTier::Low),
            Err(MediaError::InvalidFps(0))
        ));
        assert!(matches!(
            Subscription::new(view(1), 100, 100, 241, QualityTier::Low),
            Err(MediaError::InvalidFps(241))
        ));

        let mut book = SubscriptionBook::new();
        let first = Subscription::new(view(1), 800, 600, 30, QualityTier::Low).unwrap();
        let second = Subscription::new(view(2), 1920, 1080, 60, QualityTier::High).unwrap();
        assert_eq!(book.insert(first.clone()), None);
        assert_eq!(book.insert(second.clone()), None);
        assert_eq!(book.len(), 2);
        assert_eq!(book.max_fps(), Some(60));
        assert_eq!(book.total_fps(), 90);
        assert_eq!(book.get(view(2)).unwrap().quality(), QualityTier::High);
        let updated = Subscription::new(view(1), 1280, 720, 120, QualityTier::Medium).unwrap();
        assert_eq!(book.insert(updated.clone()), Some(first));
        assert_eq!(book.get(view(1)), Some(&updated));
        assert_eq!(book.remove(view(2)), Some(second));
        assert_eq!(book.len(), 1);
        assert!(!book.is_empty());
        book.clear();
        assert!(book.is_empty());
    }

    #[test]
    fn pacing_uses_exact_caller_time_and_avoids_bursts() {
        let mut pacer = FramePacer::new(60).unwrap();
        assert_eq!(pacer.interval_ns(), 16_666_666);
        assert_eq!(pacer.offer(0), PaceOutcome::Emit);
        assert_eq!(pacer.next_deadline_ns(), Some(16_666_666));
        assert_eq!(pacer.offer(16_666_665), PaceOutcome::Skip);
        assert_eq!(pacer.skipped(), 1);
        assert_eq!(pacer.offer(16_666_666), PaceOutcome::Emit);
        assert_eq!(pacer.next_deadline_ns(), Some(33_333_332));
        assert_eq!(pacer.offer(50_000_000), PaceOutcome::Emit);
        assert_eq!(pacer.next_deadline_ns(), Some(66_666_666));
        assert_eq!(pacer.offer(50_000_001), PaceOutcome::Skip);
        assert_eq!(pacer.skipped(), 2);

        pacer.reset();
        assert_eq!(pacer.last_emitted_ns(), None);
        assert_eq!(pacer.next_deadline_ns(), None);
        assert_eq!(pacer.skipped(), 0);
        pacer.set_fps(30).unwrap();
        assert_eq!(pacer.interval_ns(), 33_333_333);
        assert_eq!(pacer.offer(100), PaceOutcome::Emit);
        assert_eq!(pacer.next_deadline_ns(), Some(33_333_433));
        pacer.set_fps(60).unwrap();
        assert_eq!(pacer.next_deadline_ns(), Some(16_666_766));
        assert!(FramePacer::new(0).is_err());
        assert!(pacer.set_fps(241).is_err());
    }

    #[test]
    fn bitrate_estimator_hysteresis_and_clamps() {
        assert!(BitrateConfig::new(0, 10, 5).is_err());
        assert!(BitrateConfig::new(10, 5, 7).is_err());
        assert!(BitrateConfig::new(10, 20, 9).is_err());
        assert!(BitrateConfig::new(10, 20, 21).is_err());
        let invalid = BitrateConfig {
            increase_bps: 0,
            ..BitrateConfig::default()
        };
        assert_eq!(
            invalid.validate().unwrap_err(),
            MediaError::InvalidBitrateIncrease
        );
        let invalid = BitrateConfig {
            loss_low_ppm: BitrateConfig::default().loss_high_ppm,
            ..BitrateConfig::default()
        };
        assert!(invalid.validate().is_err());
        let invalid = BitrateConfig {
            decrease_percent: 0,
            ..BitrateConfig::default()
        };
        assert!(invalid.validate().is_err());
        let invalid = BitrateConfig {
            target_rtt_ms: 0,
            ..BitrateConfig::default()
        };
        assert!(invalid.validate().is_err());
        let invalid = BitrateConfig {
            good_samples_to_increase: 0,
            ..BitrateConfig::default()
        };
        assert!(invalid.validate().is_err());
        let invalid = BitrateConfig {
            decrease_after: 0,
            ..BitrateConfig::default()
        };
        assert!(invalid.validate().is_err());
        assert!(CongestionSample::new(MAX_LOSS_PPM + 1, 10).is_err());
        assert!(CongestionSample::new(0, MAX_SAMPLE_RTT_MS + 1).is_err());

        let mut config = BitrateConfig::new(100_000, 10_000_000, 1_000_000).unwrap();
        config.good_samples_to_increase = 2;
        config.increase_bps = 250_000;
        config.decrease_percent = 20;
        let mut estimator = BitrateEstimator::new(config).unwrap();
        let first = estimator.on_sample(&sample(0, 50));
        assert_eq!(first.change, BitrateChange::Hold);
        assert_eq!(first.target_bps, 1_000_000);
        let second = estimator.on_sample(&sample(0, 50));
        assert_eq!(second.change, BitrateChange::Increase);
        assert_eq!(second.previous_bps, 1_000_000);
        assert_eq!(second.target_bps, 1_250_000);
        assert!(second.changed());
        assert_eq!(
            estimator.on_sample(&sample(0, 50)).change,
            BitrateChange::Hold
        );
        assert_eq!(
            estimator.on_sample(&sample(30_000, 50)).change,
            BitrateChange::Hold
        );
        let congestion = estimator.on_sample(&sample(100_000, 50));
        assert_eq!(congestion.change, BitrateChange::Decrease);
        assert_eq!(congestion.target_bps, 1_000_000);
        for _ in 0..20 {
            estimator.on_sample(&sample(200_000, 500));
        }
        assert_eq!(estimator.target_bps(), 100_000);
        assert_eq!(estimator.samples(), 25);

        let mut capped = BitrateConfig::new(100_000, 2_000_000, 2_000_000).unwrap();
        capped.good_samples_to_increase = 1;
        let mut estimator = BitrateEstimator::new(capped).unwrap();
        let update = estimator.on_sample(&sample(0, 10));
        assert_eq!(update.target_bps, 2_000_000);
        assert_eq!(update.change, BitrateChange::Hold);
    }

    #[test]
    fn fair_allocation_respects_weights_caps_and_minimums() {
        let equal = allocate_fair(
            900,
            &[
                demand(1, 1, 0, 1000, true),
                demand(2, 1, 0, 1000, true),
                demand(3, 1, 0, 1000, true),
            ],
        )
        .unwrap();
        assert_eq!(equal.iter().map(|a| a.bps).sum::<u64>(), 900);
        assert_eq!(
            equal.iter().map(|a| a.bps).collect::<Vec<_>>(),
            vec![300, 300, 300]
        );
        assert!(equal.iter().all(|a| !a.below_min));

        let capped = allocate_fair(
            900,
            &[
                demand(1, 1, 0, 100, true),
                demand(2, 1, 0, 1000, true),
                demand(3, 1, 0, 1000, true),
            ],
        )
        .unwrap();
        assert_eq!(
            capped.iter().map(|a| a.bps).collect::<Vec<_>>(),
            vec![100, 400, 400]
        );

        let with_mins = allocate_fair(
            1000,
            &[
                demand(1, 1, 100, 10_000, true),
                demand(2, 1, 200, 10_000, true),
                demand(3, 1, 300, 10_000, true),
            ],
        )
        .unwrap();
        assert_eq!(
            with_mins.iter().map(|a| a.bps).collect::<Vec<_>>(),
            vec![234, 333, 433]
        );
        assert!(with_mins.iter().all(|a| !a.below_min));

        let insufficient = allocate_fair(
            100,
            &[demand(1, 1, 100, 1000, true), demand(2, 1, 100, 1000, true)],
        )
        .unwrap();
        assert_eq!(
            insufficient.iter().map(|a| a.bps).collect::<Vec<_>>(),
            vec![50, 50]
        );
        assert!(insufficient.iter().all(|a| a.below_min));

        let inactive = allocate_fair(
            1000,
            &[demand(1, 1, 0, 1000, true), demand(2, 1, 100, 500, false)],
        )
        .unwrap();
        assert_eq!(inactive[0].bps, 1000);
        assert_eq!(inactive[1].bps, 0);
        assert!(!inactive[1].below_min);

        let weighted = allocate_fair(
            800,
            &[demand(1, 3, 0, 1000, true), demand(2, 1, 0, 1000, true)],
        )
        .unwrap();
        assert_eq!(
            weighted.iter().map(|a| a.bps).collect::<Vec<_>>(),
            vec![600, 200]
        );

        assert_eq!(
            allocate_fair(100, &[demand(1, 1, 0, 10, true), demand(1, 1, 0, 10, true)])
                .unwrap_err(),
            MediaError::DuplicateTile { view: view(1) }
        );
        assert!(TileDemand::new(view(1), 0, 0, 10, true).is_err());
        assert!(TileDemand::new(view(1), 1, 20, 10, true).is_err());
    }

    #[test]
    fn decoder_sessions_enforce_limits_and_snapshot_fallback() {
        let policy = DecoderPolicy::new(1, 1, true).with_snapshot_fps(2).unwrap();
        assert_eq!(policy.snapshot_fps(), 2);
        let mut sessions = DecoderSessions::new(policy);
        assert_eq!(sessions.request(view(1)).unwrap(), DecodeMode::Hardware);
        assert_eq!(sessions.request(view(2)).unwrap(), DecodeMode::Software);
        assert_eq!(sessions.request(view(3)).unwrap(), DecodeMode::Snapshot);
        assert_eq!(
            sessions.request_with(view(4), false).unwrap(),
            DecodeMode::Snapshot
        );
        assert_eq!(sessions.request(view(1)).unwrap(), DecodeMode::Hardware);
        assert_eq!(
            sessions.counts(),
            DecoderCounts {
                hardware: 1,
                software: 1,
                snapshot: 2
            }
        );
        assert_eq!(sessions.mode(view(2)), Some(DecodeMode::Software));
        assert_eq!(sessions.release(view(1)), Some(DecodeMode::Hardware));
        assert_eq!(sessions.release(view(1)), None);
        assert_eq!(sessions.counts().hardware, 0);
        assert_eq!(sessions.request(view(4)).unwrap(), DecodeMode::Snapshot);
        assert_eq!(sessions.release(view(4)), Some(DecodeMode::Snapshot));
        assert_eq!(sessions.request(view(4)).unwrap(), DecodeMode::Hardware);

        let mut no_fallback = DecoderSessions::new(DecoderPolicy::new(1, 0, false));
        assert_eq!(no_fallback.request(view(1)).unwrap(), DecodeMode::Hardware);
        assert_eq!(
            no_fallback.request(view(2)).unwrap_err(),
            MediaError::CapacityExhausted { view: view(2) }
        );

        let mut snapshots = DecoderSessions::new(DecoderPolicy::new(0, 0, true));
        assert_eq!(snapshots.request(view(9)).unwrap(), DecodeMode::Snapshot);
        assert!(DecoderPolicy::new(0, 0, true).with_snapshot_fps(0).is_err());
        assert!(
            DecoderPolicy::new(0, 0, true)
                .with_snapshot_fps(31)
                .is_err()
        );
    }

    #[test]
    fn media_frame_aliases_accept_domain_frames() {
        let encoded = EncodedFrame::new(
            EncodedFrameMeta {
                kind: CodecKind::Raw,
                format: PixelFormat::Bgra8,
                width: 2,
                height: 2,
                sequence: 1,
                pts_ns: 0,
                keyframe: true,
                idr: true,
                depends_on: None,
                config_generation: 0,
            },
            vec![0; 16],
        );
        let slot: DecodedFrameSlot = LatestFrameSlot::new();
        assert!(slot.is_empty());
        let mut queue: EncodedFrameQueue = BoundedQueue::new(1).unwrap();
        assert_eq!(queue.push(encoded), Enqueue::Queued);
    }
}
