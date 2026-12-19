//! RustFlows 异构多设备编排与三方控制面核心库（人类 / AI / SI）。
//!
//! 严格遵循架构不变量：零 UI（不依赖 `rf-ui`/`winit`/`wgpu`）、零 Tokio、零 `unsafe`。

pub mod cdp;
pub mod lease;
pub mod pool;
pub mod spec;
pub mod vision;

pub use cdp::{CdpProbeResult, CdpTarget, probe_cdp, rewrite_ws_url};
pub use lease::{ActorKind, ActorLease, AuditEntry, LeaseGuard, LeaseSnapshot, op_category};
pub use pool::{
    ActiveTunnelRecord, ExecResult, FleetPool, InputStep, PooledOsPeer,
    spawn_virtual_bare_tcp_server,
};
pub use spec::{BareTargetSpec, FabricSpec, FabricStepSpec, FabricTunnelSpec};
pub use vision::{CapturedFrame, hamming_distance, pixel_diff_ratio};

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("rf-fabric-{tag}-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn fabric_applies_bare_virtual_board_and_runs_multi_device_steps_with_lease_guard() {
        let dir = temp_dir("end-to-end");
        let pool = FleetPool::open(dir.clone()).unwrap();
        let lease = pool.leases().issue(
            "ai:tester",
            ActorKind::Ai,
            vec!["*".to_owned()],
            vec!["read".to_owned(), "exec".to_owned(), "bare".to_owned(), "tunnel".to_owned()],
            Some(600),
        );

        let toml = r#"
[fabric.dev_lab]
description = "本地主机 + 无 OS 裸机板卡协同验证"

[fabric.dev_lab.roles]
host = "local"
mcu = "esp32-s3"

[fabric.dev_lab.groups]
all_nodes = ["host", "mcu"]

[[bare]]
alias = "esp32-s3"
transport = "virtual://esp32-s3"

[[steps]]
name = "uart-boot-check"
target = "mcu"
action = "bare_serial"
arg = "status\n"
expect = "OS=NONE"

[[steps]]
name = "gpio-power-on"
target = "mcu"
action = "bare_gpio"
arg = "pin=7,high=true"

[[steps]]
name = "monitor-echo"
target = "mcu"
action = "bare_monitor"
arg = "echo fabric-ok"
"#;
        let spec = FabricSpec::parse(toml).unwrap();
        let applied = pool
            .apply_fabric("ai:tester", ActorKind::Ai, Some(&lease.lease_id), spec, true)
            .unwrap();
        assert_eq!(applied["fabric"], "dev_lab");
        assert_eq!(applied["bare"][0]["ok"], true);
        assert_eq!(applied["steps"][0]["ok"], true);
        assert_eq!(applied["steps"][1]["ok"], true);
        assert_eq!(applied["steps"][2]["ok"], true);

        // 裸机 OLED 帧缓冲也可通过统一 `screen_capture` 抓成 PNG + dHash！
        let cap = pool
            .screen_capture(
                "ai:tester",
                ActorKind::Ai,
                Some(&lease.lease_id),
                "mcu",
                0,
                None,
                None,
                true,
                Duration::from_secs(3),
            )
            .unwrap();
        assert_eq!(cap["width"], 64);
        assert_eq!(cap["height"], 32);
        assert!(cap["png_base64"].as_str().is_some_and(|s| !s.is_empty()));

        // 验证人类紧急接管立刻阻止 AI 操作，但人类本人依然放行。
        pool.leases().set_global_paused(true);
        assert!(
            pool.bare_gpio(
                "ai:tester",
                ActorKind::Ai,
                Some(&lease.lease_id),
                "mcu",
                7,
                Some(false),
                Duration::from_secs(2),
            )
            .is_err()
        );
        let human_gpio = pool
            .bare_gpio(
                "human:admin",
                ActorKind::Human,
                None,
                "mcu",
                7,
                Some(false),
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(human_gpio["high"], false);

        // 验证真 TCP 裸机节点跨 socket 挂载 + MMIO 读写。
        let (addr, fp, stop) =
            spawn_virtual_bare_tcp_server("riscv-fpga".to_owned(), "127.0.0.1:0".parse().unwrap(), None)
                .unwrap();
        let fp_hex = fp.to_hex();
        let fp_str = std::str::from_utf8(&fp_hex).unwrap();
        pool.leases().set_global_paused(false);
        let attached = pool
            .bare_attach(
                "ai:tester",
                ActorKind::Ai,
                Some(&lease.lease_id),
                "fpga",
                &format!("tcp://{addr}"),
                Some(fp_str),
            )
            .unwrap();
        assert_eq!(attached["name"], "riscv-fpga");
        let w = pool
            .bare_mem(
                "ai:tester",
                ActorKind::Ai,
                Some(&lease.lease_id),
                "fpga",
                0x10,
                0,
                Some("deadbeef"),
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(w["written"], 4);
        let r = pool
            .bare_mem(
                "ai:tester",
                ActorKind::Ai,
                Some(&lease.lease_id),
                "fpga",
                0x10,
                4,
                None,
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(r["hex"], "deadbeef");

        stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
