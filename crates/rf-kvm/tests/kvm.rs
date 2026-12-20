#![allow(clippy::panic, clippy::too_many_arguments, clippy::unwrap_used)]

use rf_input::{EscapeHotkey, HidUsage, InputEvent, MouseButton};
use rf_kvm::{
    ActiveTarget, CrossingPolicy, DesktopTopology, DisplayId, DisplayInfo, DisplayScale, Edge,
    EdgeOutcome, KvmEngine, LogicalPoint, LogicalRect, Rotation, TopologyEpochs, TopologyError,
};
use rf_proto::DeviceId as ProtoDeviceId;

fn device(value: u8) -> ProtoDeviceId {
    ProtoDeviceId([value; 16])
}

fn rect(x: i32, y: i32, width: u32, height: u32) -> LogicalRect {
    LogicalRect::new(x, y, width, height).unwrap()
}

fn display(
    id: u32,
    device: ProtoDeviceId,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: u32,
    rotation: Rotation,
) -> DisplayInfo {
    DisplayInfo::new(
        DisplayId(id),
        device,
        rect(x, y, width, height),
        DisplayScale::new(scale).unwrap(),
        rotation,
    )
}

fn escape() -> EscapeHotkey {
    EscapeHotkey::new([HidUsage::LEFT_CTRL, HidUsage::LEFT_ALT], HidUsage::PAUSE)
}

fn default_displays() -> Vec<DisplayInfo> {
    vec![
        display(10, device(1), 0, 0, 1920, 1080, 1000, Rotation::None),
        display(20, device(2), 1920, 0, 2560, 1440, 1500, Rotation::None),
        display(21, device(2), 1920, 1440, 2560, 1080, 1000, Rotation::None),
        display(30, device(3), 4480, 0, 1920, 1080, 1000, Rotation::None),
    ]
}

fn topology(displays: Vec<DisplayInfo>) -> DesktopTopology {
    DesktopTopology::with_displays(displays).unwrap()
}

fn new_engine(topology: DesktopTopology, policy: CrossingPolicy) -> KvmEngine {
    KvmEngine::new(device(1), topology, Some(escape()), policy)
}

fn has_absolute(out: &rf_kvm::KvmOutput, target: ProtoDeviceId, id: u32) -> bool {
    out.forwarded().any(|(device, event)| {
        device == target
            && matches!(
                event,
                InputEvent::PointerAbsolute { display, .. } if display == DisplayId(id)
            )
    })
}

fn has_key(out: &rf_kvm::KvmOutput, target: ProtoDeviceId, usage: HidUsage, pressed: bool) -> bool {
    out.forwarded().any(|(device, event)| {
        device == target
            && matches!(
                event,
                InputEvent::Key { usage: u, pressed: p } if u == usage && p == pressed
            )
    })
}

#[test]
fn mixed_dpi_crossing_uses_shared_edge_normalization() {
    let local = display(1, device(1), 0, 0, 1920, 1080, 1000, Rotation::None);
    let remote = display(2, device(2), 1920, 0, 2560, 1440, 1500, Rotation::None);
    assert_eq!(local.physical_size(), (1920, 1080));
    assert_eq!(remote.physical_size(), (3840, 2160));
    let topology = topology(vec![local, remote]);
    match topology
        .probe_edge(DisplayId(1), Edge::Right, LogicalPoint::new(1919, 540))
        .unwrap()
    {
        EdgeOutcome::Cross(crossing) => {
            assert_eq!(crossing.to, DisplayId(2));
            assert_eq!(crossing.to_device, device(2));
            assert_eq!(crossing.entry, LogicalPoint::new(1920, 540));
            assert_eq!(crossing.shared_fraction, 32768);
            assert_eq!(crossing.target_normalized.x, 0);
            assert_eq!(crossing.target_normalized.y, 24593);
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[test]
fn rotation_is_reflected_in_physical_size() {
    let rotated = display(2, device(2), 0, 0, 2560, 1440, 1500, Rotation::Cw90);
    assert_eq!(rotated.physical_size(), (2160, 3840));
    let upside_down = display(3, device(2), 0, 0, 2560, 1440, 1000, Rotation::Cw180);
    assert_eq!(upside_down.physical_size(), (2560, 1440));
}

#[test]
fn topology_epochs_track_rect_scale_and_rotation() {
    let mut topology = DesktopTopology::new();
    assert_eq!(topology.epochs(), TopologyEpochs::default());
    topology
        .add_display(display(
            1,
            device(1),
            0,
            0,
            1920,
            1080,
            1000,
            Rotation::None,
        ))
        .unwrap();
    assert_eq!(
        topology.epochs(),
        TopologyEpochs {
            topology: 1,
            scale: 0,
            rotation: 0
        }
    );
    let replacement = display(1, device(1), 10, 0, 1280, 720, 1200, Rotation::Cw90);
    topology.replace_display(replacement.clone()).unwrap();
    assert_eq!(
        topology.epochs(),
        TopologyEpochs {
            topology: 2,
            scale: 1,
            rotation: 1
        }
    );
    assert_eq!(topology.display(DisplayId(1)).unwrap().scale_epoch(), 1);
    assert_eq!(topology.display(DisplayId(1)).unwrap().rotation_epoch(), 1);
    topology.replace_display(replacement).unwrap();
    assert_eq!(
        topology.epochs(),
        TopologyEpochs {
            topology: 2,
            scale: 1,
            rotation: 1
        }
    );
}

#[test]
fn gaps_corner_contact_and_partial_edges_do_not_cross() {
    let gap = topology(vec![
        display(1, device(1), 0, 0, 100, 100, 1000, Rotation::None),
        display(2, device(2), 102, 0, 100, 100, 1000, Rotation::None),
    ]);
    assert_eq!(
        gap.probe_edge(DisplayId(1), Edge::Right, LogicalPoint::new(99, 50))
            .unwrap(),
        EdgeOutcome::NoNeighbor
    );

    let corner = topology(vec![
        display(1, device(1), 0, 0, 100, 100, 1000, Rotation::None),
        display(2, device(2), 100, 100, 100, 100, 1000, Rotation::None),
    ]);
    assert_eq!(
        corner
            .probe_edge(DisplayId(1), Edge::Right, LogicalPoint::new(99, 99))
            .unwrap(),
        EdgeOutcome::NoNeighbor
    );
    assert_eq!(
        corner
            .probe_edge(DisplayId(1), Edge::Bottom, LogicalPoint::new(99, 99))
            .unwrap(),
        EdgeOutcome::NoNeighbor
    );

    let partial = topology(vec![
        display(1, device(1), 0, 0, 100, 100, 1000, Rotation::None),
        display(2, device(2), 100, 0, 100, 20, 1000, Rotation::None),
    ]);
    assert_eq!(
        partial
            .probe_edge(DisplayId(1), Edge::Right, LogicalPoint::new(99, 50))
            .unwrap(),
        EdgeOutcome::NoNeighbor
    );
    assert!(matches!(
        partial
            .probe_edge(DisplayId(1), Edge::Right, LogicalPoint::new(99, 10))
            .unwrap(),
        EdgeOutcome::Cross(_)
    ));
}

#[test]
fn corner_dead_zone_suppresses_only_the_ends() {
    let mut topology = topology(vec![
        display(1, device(1), 0, 0, 100, 100, 1000, Rotation::None),
        display(2, device(2), 100, 0, 100, 100, 1000, Rotation::None),
    ]);
    topology.set_corner_dead_zone(100).unwrap();
    assert_eq!(
        topology
            .probe_edge(DisplayId(1), Edge::Right, LogicalPoint::new(99, 5))
            .unwrap(),
        EdgeOutcome::DeadZone {
            neighbor: DisplayId(2)
        }
    );
    assert_eq!(
        topology
            .probe_edge(DisplayId(1), Edge::Right, LogicalPoint::new(99, 95))
            .unwrap(),
        EdgeOutcome::DeadZone {
            neighbor: DisplayId(2)
        }
    );
    assert!(matches!(
        topology
            .probe_edge(DisplayId(1), Edge::Right, LogicalPoint::new(99, 50))
            .unwrap(),
        EdgeOutcome::Cross(_)
    ));
}

#[test]
fn overlapping_and_duplicate_displays_are_rejected() {
    let mut topology = topology(vec![display(
        1,
        device(1),
        0,
        0,
        100,
        100,
        1000,
        Rotation::None,
    )]);
    assert_eq!(
        topology.add_display(display(1, device(1), 0, 0, 100, 100, 1000, Rotation::None)),
        Err(TopologyError::DuplicateDisplay(DisplayId(1)))
    );
    assert!(matches!(
        topology.add_display(display(
            2,
            device(2),
            50,
            50,
            100,
            100,
            1000,
            Rotation::None
        )),
        Err(TopologyError::OverlappingDisplays(_, _))
    ));
    assert!(topology.display(DisplayId(2)).is_none());
}

#[test]
fn immediate_crossing_switches_target_and_returns_home() {
    let mut engine = new_engine(topology(default_displays()), CrossingPolicy::immediate());
    assert_eq!(engine.target(), ActiveTarget::Local);
    assert_eq!(engine.active_display(), Some(DisplayId(10)));
    let out = engine.pointer_input(2000, 0, 0);
    assert_eq!(out.switched, Some(ActiveTarget::Remote(device(2))));
    assert_eq!(engine.target(), ActiveTarget::Remote(device(2)));
    assert_eq!(engine.active_display(), Some(DisplayId(20)));
    assert!(has_absolute(&out, device(2), 20));
    let out = engine.pointer_input(-2000, 0, 10);
    assert_eq!(out.switched, Some(ActiveTarget::Local));
    assert_eq!(engine.target(), ActiveTarget::Local);
    assert_eq!(engine.active_display(), Some(DisplayId(10)));
    assert!(out.local.iter().any(
        |action| matches!(action, rf_kvm::LocalAction::WarpPointer { display, .. } if *display == DisplayId(10))
    ));
}

#[test]
fn multiple_monitors_switch_between_remote_devices() {
    let mut engine = new_engine(topology(default_displays()), CrossingPolicy::immediate());
    engine.pointer_input(2000, 0, 0);
    assert_eq!(engine.target(), ActiveTarget::Remote(device(2)));
    let out = engine.pointer_input(3000, 0, 1);
    assert_eq!(engine.target(), ActiveTarget::Remote(device(3)));
    assert_eq!(engine.active_display(), Some(DisplayId(30)));
    assert!(has_absolute(&out, device(3), 30));
    let down = engine.key(HidUsage::A, true);
    assert!(has_key(&down, device(3), HidUsage::A, true));
    let up = engine.key(HidUsage::A, false);
    assert!(has_key(&up, device(3), HidUsage::A, false));
}

#[test]
fn same_device_monitor_transition_keeps_target() {
    let mut engine = new_engine(topology(default_displays()), CrossingPolicy::immediate());
    engine.pointer_input(2000, 0, 0);
    let out = engine.pointer_input(0, 2000, 1);
    assert_eq!(engine.target(), ActiveTarget::Remote(device(2)));
    assert_eq!(engine.active_display(), Some(DisplayId(21)));
    assert_eq!(out.switched, None);
    assert!(has_absolute(&out, device(2), 21));
}

#[test]
fn dwell_is_required_and_moving_away_cancels() {
    let mut engine = new_engine(
        topology(default_displays()),
        CrossingPolicy::with_dwell(300),
    );
    let out = engine.pointer_input(2000, 0, 100);
    assert_eq!(engine.target(), ActiveTarget::Local);
    assert_eq!(out.switched, None);
    assert!(engine.tick(399).switched.is_none());
    let out = engine.tick(400);
    assert_eq!(out.switched, Some(ActiveTarget::Remote(device(2))));
    assert!(has_absolute(&out, device(2), 20));

    let mut moving = new_engine(
        topology(default_displays()),
        CrossingPolicy::with_dwell(300),
    );
    moving.pointer_input(2000, 0, 0);
    moving.pointer_input(-10, 0, 100);
    assert!(moving.tick(1000).switched.is_none());
    assert_eq!(moving.target(), ActiveTarget::Local);
}

#[test]
fn modifier_policy_requires_the_modifier() {
    let mut engine = new_engine(
        topology(default_displays()),
        CrossingPolicy::with_modifiers([HidUsage::LEFT_CTRL]),
    );
    assert!(engine.pointer_input(2000, 0, 0).switched.is_none());
    assert!(engine.tick(10_000).switched.is_none());
    assert!(engine.key(HidUsage::LEFT_CTRL, true).routed.is_empty());
    let out = engine.pointer_input(1, 0, 0);
    assert_eq!(out.switched, Some(ActiveTarget::Remote(device(2))));
    assert_eq!(engine.target(), ActiveTarget::Remote(device(2)));
    assert!(engine.held_on(device(2)).is_empty());
}

#[test]
fn lock_blocks_crossing_until_released() {
    let mut engine = new_engine(topology(default_displays()), CrossingPolicy::immediate());
    engine.set_locked(true);
    assert!(engine.pointer_input(2000, 0, 0).switched.is_none());
    assert!(engine.tick(5000).switched.is_none());
    assert_eq!(engine.target(), ActiveTarget::Local);
    engine.set_locked(false);
    let out = engine.pointer_input(1, 0, 0);
    assert_eq!(out.switched, Some(ActiveTarget::Remote(device(2))));
}

#[test]
fn drag_suppression_blocks_switching_until_buttons_release() {
    let mut engine = new_engine(topology(default_displays()), CrossingPolicy::immediate());
    engine.pointer_input(2000, 0, 0);
    let down = engine.button(MouseButton::Left, true);
    assert!(down.forwarded().any(|(target, event)| {
        target == device(2) && event == InputEvent::button_down(MouseButton::Left)
    }));
    assert!(engine.is_dragging());
    let blocked = engine.pointer_input(-2000, 0, 1);
    assert_eq!(blocked.switched, None);
    assert_eq!(engine.target(), ActiveTarget::Remote(device(2)));
    let up = engine.button(MouseButton::Left, false);
    assert!(up.forwarded().any(|(target, event)| {
        target == device(2) && event == InputEvent::button_up(MouseButton::Left)
    }));
    let out = engine.pointer_input(-2000, 0, 2);
    assert_eq!(out.switched, Some(ActiveTarget::Local));
}

#[test]
fn escape_hotkey_releases_remote_and_never_forwards_trigger() {
    let mut engine = new_engine(topology(default_displays()), CrossingPolicy::immediate());
    engine.pointer_input(2000, 0, 0);
    engine.key(HidUsage::A, true);
    engine.key(HidUsage::LEFT_CTRL, true);
    engine.key(HidUsage::LEFT_ALT, true);
    let out = engine.key(HidUsage::PAUSE, true);
    assert!(out.escaped());
    assert_eq!(out.switched, Some(ActiveTarget::Local));
    assert_eq!(engine.target(), ActiveTarget::Local);
    assert!(engine.held_on(device(2)).is_empty());
    assert!(!out.forwarded().any(|(_, event)| matches!(
        event,
        InputEvent::Key {
            usage: HidUsage::PAUSE,
            ..
        }
    )));
    assert!(has_key(&out, device(2), HidUsage::A, false));
    assert!(has_key(&out, device(2), HidUsage::LEFT_CTRL, false));
    assert!(has_key(&out, device(2), HidUsage::LEFT_ALT, false));
    assert!(out.local.iter().any(
        |action| matches!(action, rf_kvm::LocalAction::WarpPointer { display, .. } if *display == DisplayId(10))
    ));
    assert!(engine.key(HidUsage::PAUSE, false).routed.is_empty());
    assert!(engine.key(HidUsage::LEFT_CTRL, false).routed.is_empty());
}

#[test]
fn switch_releases_keys_and_late_key_up_is_not_forwarded() {
    let mut engine = new_engine(topology(default_displays()), CrossingPolicy::immediate());
    engine.pointer_input(2000, 0, 0);
    engine.key(HidUsage::A, true);
    engine.pointer_input(-2000, 0, 1);
    assert_eq!(engine.target(), ActiveTarget::Local);
    assert!(engine.held_on(device(2)).is_empty());
    assert!(engine.key(HidUsage::A, false).routed.is_empty());

    engine.pointer_input(2000, 0, 2);
    engine.key(HidUsage::A, true);
    let out = engine.pointer_input(3000, 0, 3);
    assert_eq!(engine.target(), ActiveTarget::Remote(device(3)));
    assert!(has_key(&out, device(2), HidUsage::A, false));
    assert!(engine.held_on(device(2)).is_empty());
    assert!(engine.key(HidUsage::A, false).routed.is_empty());
}

#[test]
fn focus_loss_and_disconnect_release_all_remote_state() {
    let mut engine = new_engine(topology(default_displays()), CrossingPolicy::immediate());
    engine.pointer_input(2000, 0, 0);
    engine.key(HidUsage::A, true);
    engine.button(MouseButton::Right, true);
    let out = engine.focus_lost();
    assert_eq!(out.switched, Some(ActiveTarget::Local));
    assert_eq!(engine.target(), ActiveTarget::Local);
    assert!(engine.held_on(device(2)).is_empty());
    assert!(!engine.is_dragging());
    assert!(has_key(&out, device(2), HidUsage::A, false));
    assert!(out.forwarded().any(|(target, event)| {
        target == device(2) && event == InputEvent::button_up(MouseButton::Right)
    }));

    engine.pointer_input(2000, 0, 1);
    engine.key(HidUsage::C, true);
    let out = engine.disconnect_device(device(2));
    assert_eq!(out.switched, Some(ActiveTarget::Local));
    assert_eq!(engine.target(), ActiveTarget::Local);
    assert!(engine.held_on(device(2)).is_empty());
    assert!(has_key(&out, device(2), HidUsage::C, false));
    assert_eq!(engine.disconnect_device(device(3)).switched, None);
}

#[test]
fn hotplug_reanchors_then_falls_back_to_local() {
    let mut engine = new_engine(topology(default_displays()), CrossingPolicy::immediate());
    engine.pointer_input(2000, 0, 0);
    engine.key(HidUsage::A, true);
    assert_eq!(engine.topology().epochs().topology, 4);
    let out = engine.remove_display(DisplayId(20)).unwrap();
    assert_eq!(engine.target(), ActiveTarget::Remote(device(2)));
    assert_eq!(engine.active_display(), Some(DisplayId(21)));
    assert!(has_absolute(&out, device(2), 21));
    assert!(engine.held_on(device(2)).contains_key(HidUsage::A));
    let out = engine.remove_display(DisplayId(21)).unwrap();
    assert_eq!(out.switched, Some(ActiveTarget::Local));
    assert_eq!(engine.target(), ActiveTarget::Local);
    assert_eq!(engine.active_display(), Some(DisplayId(10)));
    assert!(engine.held_on(device(2)).is_empty());
    assert!(has_key(&out, device(2), HidUsage::A, false));
    assert_eq!(engine.topology().epochs().topology, 6);
    assert_eq!(
        engine.remove_display(DisplayId(99)),
        Err(TopologyError::UnknownDisplay(DisplayId(99)))
    );
}

#[test]
fn display_replacement_remaps_pointer_and_updates_epochs() {
    let mut engine = new_engine(topology(default_displays()), CrossingPolicy::immediate());
    engine.pointer_input(2000, 0, 0);
    let pointer = engine.pointer().unwrap();
    assert_eq!(pointer, LogicalPoint::new(1920, 539));
    let replacement = display(20, device(2), 2000, 0, 2000, 1000, 2000, Rotation::Cw90);
    let out = engine.replace_display(replacement).unwrap();
    assert_eq!(engine.target(), ActiveTarget::Remote(device(2)));
    assert_eq!(engine.active_display(), Some(DisplayId(20)));
    let remapped = engine.pointer().unwrap();
    assert_eq!(remapped, LogicalPoint::new(2000, 374));
    assert!(has_absolute(&out, device(2), 20));
    let epochs = engine.topology().epochs();
    assert_eq!(epochs.topology, 5);
    assert_eq!(epochs.scale, 1);
    assert_eq!(epochs.rotation, 1);
}

#[test]
fn removing_the_last_local_display_safely_drops_pointer_and_can_recover() {
    let mut engine = new_engine(topology(default_displays()), CrossingPolicy::immediate());
    let out = engine.remove_display(DisplayId(10)).unwrap();
    assert_eq!(out.switched, None);
    assert!(engine.pointer().is_none());
    assert_eq!(engine.target(), ActiveTarget::Local);
    let replacement = display(10, device(1), 0, 0, 1280, 720, 1000, Rotation::None);
    let out = engine.add_display(replacement).unwrap();
    assert_eq!(engine.pointer(), Some(LogicalPoint::new(639, 359)));
    assert!(out.local.iter().any(
        |action| matches!(action, rf_kvm::LocalAction::WarpPointer { display, .. } if *display == DisplayId(10))
    ));
}

#[test]
fn gap_at_the_edge_clamps_without_switching() {
    let mut engine = new_engine(
        topology(vec![
            display(1, device(1), 0, 0, 1000, 1000, 1000, Rotation::None),
            display(2, device(2), 1020, 0, 1000, 1000, 1000, Rotation::None),
        ]),
        CrossingPolicy::immediate(),
    );
    let out = engine.pointer_input(2000, 0, 0);
    assert_eq!(out.switched, None);
    assert_eq!(engine.target(), ActiveTarget::Local);
    assert_eq!(engine.active_display(), Some(DisplayId(1)));
    assert_eq!(engine.pointer().unwrap().x, 999);
}

#[test]
fn local_pointer_sync_follows_os_cursor_across_local_monitors() {
    let mut displays = default_displays();
    displays.push(display(
        11,
        device(1),
        -1440,
        0,
        1440,
        900,
        1000,
        Rotation::None,
    ));
    let mut engine = new_engine(topology(displays), CrossingPolicy::immediate());
    // 系统把光标移到了本机左侧屏幕：引擎跟随，不产生任何转发或切换。
    assert!(engine.sync_local_pointer(LogicalPoint::new(-100, 300)));
    assert_eq!(engine.active_display(), Some(DisplayId(11)));
    assert_eq!(engine.target(), ActiveTarget::Local);
    // 不在本机屏幕上的点（对方屏幕区域）被忽略。
    assert!(!engine.sync_local_pointer(LogicalPoint::new(2000, 10)));
    assert_eq!(engine.active_display(), Some(DisplayId(11)));
    // 回到主屏右边缘后补上被挡住的位移即越边到对方。
    assert!(engine.sync_local_pointer(LogicalPoint::new(1919, 500)));
    let out = engine.pointer_input(6, 0, 0);
    assert_eq!(out.switched, Some(ActiveTarget::Remote(device(2))));
    // 控制对方期间不跟随本机光标。
    assert!(!engine.sync_local_pointer(LogicalPoint::new(100, 100)));
    assert_eq!(engine.active_display(), Some(DisplayId(20)));
}

#[test]
fn forget_remote_clears_held_keys_after_input_reset() {
    let mut engine = new_engine(topology(default_displays()), CrossingPolicy::immediate());
    let out = engine.pointer_input(1000, 0, 0);
    assert_eq!(out.switched, Some(ActiveTarget::Remote(device(2))));
    let down = engine.key(HidUsage::A, true);
    assert_eq!(
        down.forwarded().collect::<Vec<_>>(),
        vec![(device(2), InputEvent::key_down(HidUsage::A))]
    );
    assert!(!engine.held_on(device(2)).is_empty());

    // 被控端发送 InputReset 后，路由器忘记远端按住键；后续物理松键不再发孤立释放，新按键正常转发。
    engine.forget_remote(device(2));
    assert!(engine.held_on(device(2)).is_empty());
    let orphan_up = engine.key(HidUsage::A, false);
    assert!(orphan_up.forwarded().next().is_none());
    let next_down = engine.key(HidUsage::A, true);
    assert_eq!(
        next_down.forwarded().collect::<Vec<_>>(),
        vec![(device(2), InputEvent::key_down(HidUsage::A))]
    );
}

#[test]
fn remote_to_remote_switch_releases_held_modifier_and_respects_drag_suppression() {
    let mut engine = new_engine(topology(default_displays()), CrossingPolicy::immediate());
    // A(1) -> B(2)
    let out = engine.pointer_input(2000, 0, 0);
    assert_eq!(out.switched, Some(ActiveTarget::Remote(device(2))));
    // Hold Left Shift + Left Mouse Button on B(2): active drag blocks accidental edge crossing to C(3)
    let shift_down = engine.key(HidUsage::LEFT_SHIFT, true);
    assert!(has_key(&shift_down, device(2), HidUsage::LEFT_SHIFT, true));
    let btn_down = engine.button(MouseButton::Left, true);
    assert!(btn_down.forwarded().any(|(d, ev)| {
        d == device(2) && ev == InputEvent::button_down(MouseButton::Left)
    }));
    let blocked = engine.pointer_input(3000, 0, 1);
    assert_eq!(blocked.switched, None);
    assert_eq!(engine.target(), ActiveTarget::Remote(device(2)));

    // Release Left Mouse Button while keeping Left Shift held, then cross directly B(2) -> C(3)
    let btn_up = engine.button(MouseButton::Left, false);
    assert!(btn_up.forwarded().any(|(d, ev)| {
        d == device(2) && ev == InputEvent::button_up(MouseButton::Left)
    }));
    let cross = engine.pointer_input(3000, 0, 2);
    assert_eq!(cross.switched, Some(ActiveTarget::Remote(device(3))));
    assert_eq!(engine.target(), ActiveTarget::Remote(device(3)));
    // B(2) must receive synthetic release for Left Shift
    assert!(has_key(&cross, device(2), HidUsage::LEFT_SHIFT, false));
    // C(3) must NEVER receive Shift or Left Button from B(2), only pointer entry
    assert!(!cross.forwarded().any(|(d, ev)| {
        d == device(3)
            && matches!(ev, InputEvent::Key { .. } | InputEvent::Button { .. })
    }));
    assert!(has_absolute(&cross, device(3), 30));
    // Local host must stay suppressed (no LocalAction::WarpPointer or ReleaseLocal)
    assert!(cross.local.is_empty());
    assert!(engine.held_on(device(2)).is_empty());
    assert!(engine.held_on(device(3)).is_empty());

    // On C(3), holding a mouse button and disconnecting must release that button cleanly
    let c_btn = engine.button(MouseButton::Left, true);
    assert!(c_btn.forwarded().any(|(d, ev)| {
        d == device(3) && ev == InputEvent::button_down(MouseButton::Left)
    }));
    let disc = engine.disconnect_device(device(3));
    assert_eq!(disc.switched, Some(ActiveTarget::Local));
    assert!(disc.forwarded().any(|(d, ev)| {
        d == device(3) && ev == InputEvent::button_up(MouseButton::Left)
    }));
}

#[test]
fn disconnect_one_remote_keeps_other_reachable() {
    let mut engine = new_engine(topology(default_displays()), CrossingPolicy::immediate());
    // Cross A(1) -> B(2) -> C(3), hold key B on C(3)
    engine.pointer_input(2000, 0, 0);
    engine.pointer_input(3000, 0, 1);
    assert_eq!(engine.target(), ActiveTarget::Remote(device(3)));
    let down = engine.key(HidUsage::A, true);
    assert!(has_key(&down, device(3), HidUsage::A, true));

    // Disconnect C(3) and remove its display from topology
    let disc = engine.disconnect_device(device(3));
    assert_eq!(disc.switched, Some(ActiveTarget::Local));
    assert!(has_key(&disc, device(3), HidUsage::A, false));
    engine.remove_display(DisplayId(30)).unwrap();

    // B(2) remains reachable from A(1)
    let enter_b = engine.pointer_input(2000, 0, 2);
    assert_eq!(enter_b.switched, Some(ActiveTarget::Remote(device(2))));
    assert_eq!(engine.target(), ActiveTarget::Remote(device(2)));
    // Moving past B(2)'s right edge no longer switches to removed C(3)
    let clamped = engine.pointer_input(4000, 0, 3);
    assert_eq!(clamped.switched, None);
    assert_eq!(engine.target(), ActiveTarget::Remote(device(2)));
    assert_eq!(engine.active_display(), Some(DisplayId(20)));
}
