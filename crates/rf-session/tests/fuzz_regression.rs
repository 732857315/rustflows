//! `rf-session` 确定性畸形输入、剪贴板分片放大防护与弱网路由震荡回归测试。

use std::sync::Mutex;

use rf_platform::{BackendInfo, Permission, PermissionState, PlatformBackend, PlatformError};
use rf_proto::DeviceId;
use rf_session::video::{
    decode_capture_error, decode_h264, decode_pause, decode_pong, decode_privacy_set,
    decode_privacy_state, decode_select, decode_sleep_on_disconnect_set,
    decode_sleep_on_disconnect_state,
};
use rf_session::{
    AuthStrength, ClipboardSync, CryptoProfile, PathCandidate, PathId, PathSecurity,
    RoutePathKind, RoutePolicy, RouteUpdate, RouterConfig, SecurityContext, SessionId,
    SessionRouter, Workload, decode_audio_frame, decode_audio_set, decode_file_browser,
    decode_remote_settings, decode_shell, decode_system_ctl, wire,
};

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

#[derive(Default)]
struct MemBoard(Mutex<(u64, String, Option<Vec<u8>>)>);

impl PlatformBackend for MemBoard {
    fn info(&self) -> BackendInfo {
        BackendInfo::unimplemented("mem-board")
    }
    fn permission(&self, _p: Permission) -> PermissionState {
        PermissionState::Granted
    }
    fn clipboard_change_count(&self) -> Option<u64> {
        Some(self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).0)
    }
    fn clipboard_text(&self) -> Option<String> {
        let t = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).1.clone();
        (!t.is_empty()).then_some(t)
    }
    fn set_clipboard_text(&self, text: &str) -> Result<(), PlatformError> {
        let mut g = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.0 += 1;
        g.1 = text.to_owned();
        g.2 = None;
        Ok(())
    }
    fn clipboard_png(&self) -> Option<Vec<u8>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).2.clone()
    }
    fn set_clipboard_png(&self, png: &[u8]) -> Result<(), PlatformError> {
        let mut g = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.0 += 1;
        g.1.clear();
        g.2 = Some(png.to_vec());
        Ok(())
    }
}

#[test]
fn fuzz_all_session_decoders_never_panic() {
    let mut rng = Rng(0xA076_1D64_78BD_642F);
    let board = MemBoard::default();
    let mut clip = ClipboardSync::new(&board).unwrap();
    let prefixes: &[&[u8]] = &[
        b"RFSH",
        b"RFSY",
        b"RFFB",
        b"RFAU",
        b"RFAUC",
        b"RFRS",
        b"RFCLIP\x00",
        b"RFCLIP\x01",
        b"RFCLIP\x02",
        b"RFH264",
        b"RFVID",
        b"",
    ];

    for i in 0..3_000usize {
        let len = (rng.next_u64() as usize) % 300;
        let mut buf = vec![0u8; len];
        rng.fill(&mut buf);
        let p = prefixes[i % prefixes.len()];
        if buf.len() >= p.len() {
            buf[..p.len()].copy_from_slice(p);
        }
        let _ = decode_shell(&buf);
        let _ = decode_system_ctl(&buf);
        let _ = decode_file_browser(&buf);
        let _ = decode_audio_frame(&buf);
        let _ = decode_audio_set(&buf);
        let _ = decode_remote_settings(&buf);
        let _ = decode_h264(&buf);
        let _ = decode_capture_error(&buf);
        let _ = decode_privacy_state(&buf);
        let _ = decode_privacy_set(&buf);
        let _ = decode_pause(&buf);
        let _ = decode_select(&buf);
        let _ = decode_pong(&buf);
        let _ = decode_sleep_on_disconnect_set(&buf);
        let _ = decode_sleep_on_disconnect_state(&buf);
        let _ = wire::decode_control(&buf);
        let _ = wire::decode_input(&buf);
        let _ = wire::decode_displays(&buf);
        let _ = clip.apply(&board, &buf);
    }
}

#[test]
fn clipboard_chunk_rejects_amplification_and_bad_png() {
    let board = MemBoard::default();
    let mut clip = ClipboardSync::new(&board).unwrap();

    // 恶意 total = 65535 必须在分配前被拒绝。
    let mut amp = Vec::from(*b"RFCLIP\x02");
    amp.extend_from_slice(&1u32.to_be_bytes());
    amp.extend_from_slice(&0u16.to_be_bytes());
    amp.extend_from_slice(&u16::MAX.to_be_bytes());
    amp.extend_from_slice(b"tiny");
    assert!(!clip.apply(&board, &amp));

    // index >= total 被拒绝。
    let mut oob = Vec::from(*b"RFCLIP\x02");
    oob.extend_from_slice(&2u32.to_be_bytes());
    oob.extend_from_slice(&2u16.to_be_bytes());
    oob.extend_from_slice(&2u16.to_be_bytes());
    oob.extend_from_slice(b"abc");
    assert!(!clip.apply(&board, &oob));

    // 拼装完成但非 PNG 魔数必须被拒绝且不污染剪贴板。
    let mut bad = Vec::from(*b"RFCLIP\x02");
    bad.extend_from_slice(&3u32.to_be_bytes());
    bad.extend_from_slice(&0u16.to_be_bytes());
    bad.extend_from_slice(&1u16.to_be_bytes());
    bad.extend_from_slice(b"NOT_A_PNG_FILE");
    assert!(!clip.apply(&board, &bad));
    assert_eq!(clip.received, 0);
}

#[test]
fn session_router_handles_network_impairment_without_flapping() {
    let dev = DeviceId([7u8; 16]);
    let sec = SecurityContext::new(dev, CryptoProfile::Intl, AuthStrength::Mutual);
    let p_sec = PathSecurity::secure(dev, CryptoProfile::Intl, AuthStrength::Mutual);
    let config = RouterConfig {
        min_dwell_ms: 2_000,
        switch_margin: 10,
        failure_cooldown_ms: 5_000,
        max_candidates: 8,
    };
    let mut router = SessionRouter::new(
        SessionId::new(1).unwrap(),
        sec,
        RoutePolicy::default(),
        Workload::Desktop,
        config,
    );
    let lan = PathId::new(1).unwrap();
    let p2p = PathId::new(2).unwrap();
    let relay = PathId::new(3).unwrap();
    router
        .register_candidate(PathCandidate::new(lan, RoutePathKind::Lan, p_sec, None))
        .unwrap();
    router
        .register_candidate(PathCandidate::new(p2p, RoutePathKind::P2p, p_sec, None))
        .unwrap();
    router
        .register_candidate(PathCandidate::new(relay, RoutePathKind::Relay, p_sec, None))
        .unwrap();

    router.record_rtt(lan, 5, 100).unwrap();
    router.record_rtt(p2p, 250, 100).unwrap();
    router.record_rtt(relay, 400, 100).unwrap();
    assert_eq!(router.select(100).unwrap().active(), Some(lan));

    // 在 min_dwell_ms (2000ms) 内 LAN 轻微抖动不得触发频繁切换。
    let mut switches = 0usize;
    for step in 1..=10u64 {
        let now = 100 + step * 150;
        let rtt = if step % 2 == 0 { 22 } else { 15 };
        router.record_rtt(lan, rtt, now).unwrap();
        if matches!(router.select(now).unwrap(), RouteUpdate::Switched { .. }) {
            switches += 1;
        }
    }
    assert_eq!(switches, 0, "抖动窗口内不应发生乒乓切换");

    // LAN 彻底故障 -> 自动切到 P2P，冷却期内不会切回 LAN。
    let failed = router.record_failure(lan, 3_000).unwrap();
    assert_eq!(failed.active(), Some(p2p));
    assert_eq!(router.select(5_000).unwrap().active(), Some(p2p));

    // 冷却期结束后 LAN 恢复低延迟 -> 可切回 LAN。
    router.tick(9_000);
    router.start_probe(lan).unwrap();
    router.report_probe(lan, true, 9_020).unwrap();
    router.record_rtt(lan, 3, 9_050).unwrap();
    assert_eq!(router.select(9_100).unwrap().active(), Some(lan));
}
