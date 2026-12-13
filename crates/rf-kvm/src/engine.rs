use std::collections::BTreeSet;

use rf_input::{EscapeHotkey, HeldSet, HidUsage, InputEvent, InputRouter, MouseButton, Routed};
use rf_proto::DeviceId;

use crate::DisplayId;
use crate::topology::{
    DesktopTopology, DisplayInfo, Edge, EdgeOutcome, LogicalPoint, TopologyError,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTarget {
    Local,
    Remote(DeviceId),
}

impl ActiveTarget {
    pub const fn is_local(self) -> bool {
        matches!(self, ActiveTarget::Local)
    }

    pub const fn device(self) -> Option<DeviceId> {
        match self {
            ActiveTarget::Local => None,
            ActiveTarget::Remote(device) => Some(device),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalAction {
    WarpPointer { display: DisplayId, x: u16, y: u16 },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KvmOutput {
    pub routed: Vec<Routed<DeviceId>>,
    pub local: Vec<LocalAction>,
    pub switched: Option<ActiveTarget>,
}

impl KvmOutput {
    pub fn is_empty(&self) -> bool {
        self.routed.is_empty() && self.local.is_empty() && self.switched.is_none()
    }

    pub fn escaped(&self) -> bool {
        self.routed
            .iter()
            .any(|event| matches!(event, Routed::Escape))
    }

    pub fn forwarded(&self) -> impl Iterator<Item = (DeviceId, InputEvent)> + '_ {
        self.routed.iter().filter_map(|event| match event {
            Routed::Forward { target, event } => Some((*target, *event)),
            Routed::Escape => None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossingPolicy {
    pub dwell_ms: u64,
    pub required_modifiers: BTreeSet<HidUsage>,
    pub drag_suppression: bool,
}

impl Default for CrossingPolicy {
    fn default() -> Self {
        Self {
            dwell_ms: 0,
            required_modifiers: BTreeSet::new(),
            drag_suppression: true,
        }
    }
}

impl CrossingPolicy {
    pub fn immediate() -> Self {
        Self::default()
    }

    pub fn with_dwell(dwell_ms: u64) -> Self {
        Self {
            dwell_ms,
            ..Self::default()
        }
    }

    pub fn with_modifiers(modifiers: impl IntoIterator<Item = HidUsage>) -> Self {
        Self {
            required_modifiers: modifiers.into_iter().collect(),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PointerState {
    display: DisplayId,
    point: LogicalPoint,
}

#[derive(Debug, Clone, Copy)]
struct PendingCrossing {
    display: DisplayId,
    edge: Edge,
    point: LogicalPoint,
    started_at: u64,
}

#[derive(Debug)]
pub struct KvmEngine {
    local_device: DeviceId,
    topology: DesktopTopology,
    router: InputRouter<DeviceId>,
    target: ActiveTarget,
    pointer: Option<PointerState>,
    physical_keys: BTreeSet<HidUsage>,
    physical_buttons: BTreeSet<MouseButton>,
    pending: Option<PendingCrossing>,
    locked: bool,
    policy: CrossingPolicy,
}

impl KvmEngine {
    pub fn new(
        local_device: DeviceId,
        topology: DesktopTopology,
        escape: Option<EscapeHotkey>,
        policy: CrossingPolicy,
    ) -> Self {
        let pointer = topology
            .displays()
            .find(|display| display.device() == local_device)
            .map(|display| PointerState {
                display: display.id(),
                point: display.rect().center(),
            });
        Self {
            local_device,
            topology,
            router: InputRouter::new(escape),
            target: ActiveTarget::Local,
            pointer,
            physical_keys: BTreeSet::new(),
            physical_buttons: BTreeSet::new(),
            pending: None,
            locked: false,
            policy,
        }
    }

    pub fn topology(&self) -> &DesktopTopology {
        &self.topology
    }

    pub fn target(&self) -> ActiveTarget {
        self.target
    }

    pub fn active_display(&self) -> Option<DisplayId> {
        self.pointer.map(|pointer| pointer.display)
    }

    pub fn pointer(&self) -> Option<LogicalPoint> {
        self.pointer.map(|pointer| pointer.point)
    }

    /// 光标在本机时，用系统报告的真实光标位置校准虚拟指针。
    ///
    /// 本机多块屏幕之间的移动由系统完成，引擎只需跟随；只有光标被推到没有本机邻居的
    /// 边缘时，才需要再用 [`KvmEngine::pointer_input`] 补上被系统挡住的位移来判断越边。
    /// 控制对方期间或该点不在本机任何屏幕上时不做改变，返回 false。
    pub fn sync_local_pointer(&mut self, point: LogicalPoint) -> bool {
        if !self.target.is_local() {
            return false;
        }
        let Some(display) = self
            .topology
            .display_at(point)
            .filter(|display| display.device() == self.local_device)
            .map(|display| display.id())
        else {
            return false;
        };
        self.pointer = Some(PointerState { display, point });
        true
    }

    pub fn is_locked(&self) -> bool {
        self.locked
    }

    pub fn is_dragging(&self) -> bool {
        !self.physical_buttons.is_empty()
    }

    pub fn held_on(&self, device: DeviceId) -> HeldSet {
        self.router.held_on(device)
    }

    /// 收到远端 `InputReset` 时清除路由器对该远端设备的按住记录（对方已自行释放，不重复发送松键）。
    pub fn forget_remote(&mut self, device: DeviceId) {
        self.router.forget_target(device);
    }

    pub fn set_locked(&mut self, locked: bool) {
        self.locked = locked;
        if locked {
            self.pending = None;
        }
    }

    pub fn key(&mut self, usage: HidUsage, pressed: bool) -> KvmOutput {
        if pressed {
            self.physical_keys.insert(usage);
        } else {
            self.physical_keys.remove(&usage);
        }
        let mut out = KvmOutput::default();
        let routed = self
            .router
            .route(InputEvent::Key { usage, pressed }, self.target.device());
        let escaped = routed.iter().any(|event| matches!(event, Routed::Escape));
        out.routed = routed;
        if escaped {
            self.return_local(&mut out);
        }
        out
    }

    pub fn button(&mut self, button: MouseButton, pressed: bool) -> KvmOutput {
        if pressed {
            self.physical_buttons.insert(button);
        } else {
            self.physical_buttons.remove(&button);
        }
        KvmOutput {
            routed: self
                .router
                .route(InputEvent::Button { button, pressed }, self.target.device()),
            ..KvmOutput::default()
        }
    }

    pub fn wheel(&mut self, dx: i32, dy: i32) -> KvmOutput {
        KvmOutput {
            routed: self
                .router
                .route(InputEvent::Wheel { dx, dy }, self.target.device()),
            ..KvmOutput::default()
        }
    }

    pub fn pointer_input(&mut self, dx: i32, dy: i32, now: u64) -> KvmOutput {
        let mut out = KvmOutput::default();
        let Some(active) = self.pointer.map(|pointer| pointer.display) else {
            return out;
        };
        let Some(info) = self.topology.display(active).cloned() else {
            return out;
        };
        let origin = self
            .pointer
            .map_or_else(|| info.rect().center(), |pointer| pointer.point);
        let target = LogicalPoint::new(origin.x + i64::from(dx), origin.y + i64::from(dy));
        if let Some(edge) = exit_edge(info.rect(), target) {
            let clamped = info.rect().clamp_point(target);
            self.handle_edge(active, &info, edge, clamped, now, &mut out);
        } else {
            self.pointer = Some(PointerState {
                display: active,
                point: target,
            });
            self.pending = None;
            if let ActiveTarget::Remote(device) = self.target {
                out.routed.push(Routed::Forward {
                    target: device,
                    event: InputEvent::PointerRelative { dx, dy },
                });
            }
        }
        out
    }

    pub fn tick(&mut self, now: u64) -> KvmOutput {
        let mut out = KvmOutput::default();
        if self.locked
            || (self.policy.drag_suppression && !self.physical_buttons.is_empty())
            || !self.policy.required_modifiers.is_empty()
        {
            self.pending = None;
            return out;
        }
        let Some(pending) = self.pending else {
            return out;
        };
        if now.saturating_sub(pending.started_at) < self.policy.dwell_ms {
            return out;
        }
        match self
            .topology
            .probe_edge(pending.display, pending.edge, pending.point)
        {
            Ok(EdgeOutcome::Cross(crossing)) => {
                self.switch_to(crossing.to, crossing.entry, &mut out);
            }
            Ok(EdgeOutcome::DeadZone { .. } | EdgeOutcome::NoNeighbor) => {}
            Err(_) => {}
        }
        self.pending = None;
        out
    }

    pub fn focus_lost(&mut self) -> KvmOutput {
        self.physical_keys.clear();
        self.physical_buttons.clear();
        self.pending = None;
        let mut out = KvmOutput {
            routed: self.router.focus_lost(),
            ..KvmOutput::default()
        };
        self.return_local(&mut out);
        out
    }

    pub fn force_local(&mut self) -> KvmOutput {
        let mut out = KvmOutput {
            routed: self.router.release_all(),
            ..KvmOutput::default()
        };
        self.pending = None;
        self.return_local(&mut out);
        out
    }

    pub fn disconnect_device(&mut self, device: DeviceId) -> KvmOutput {
        let mut out = KvmOutput {
            routed: self.router.release_target(device),
            ..KvmOutput::default()
        };
        if self.target == ActiveTarget::Remote(device) {
            self.return_local(&mut out);
        }
        out
    }

    pub fn add_display(&mut self, info: DisplayInfo) -> Result<KvmOutput, TopologyError> {
        self.topology.add_display(info.clone())?;
        let mut out = KvmOutput::default();
        if self.pointer.is_none() && self.target.is_local() && info.device() == self.local_device {
            let point = info.rect().center();
            let normalized = info.rect().normalize(point);
            self.pointer = Some(PointerState {
                display: info.id(),
                point,
            });
            out.local.push(LocalAction::WarpPointer {
                display: info.id(),
                x: normalized.x,
                y: normalized.y,
            });
        }
        Ok(out)
    }

    pub fn remove_display(&mut self, id: DisplayId) -> Result<KvmOutput, TopologyError> {
        let previous = self.pointer;
        self.topology
            .remove_display(id)
            .ok_or(TopologyError::UnknownDisplay(id))?;
        let mut out = KvmOutput::default();
        let Some(previous) = previous else {
            return Ok(out);
        };
        if previous.display != id {
            return Ok(out);
        }
        self.pending = None;
        match self.target {
            ActiveTarget::Remote(device) => {
                if let Some(alternative) = self
                    .topology
                    .nearest_display_for_device(device, previous.point)
                {
                    if let Some(info) = self.topology.display(alternative).cloned() {
                        self.switch_to(alternative, info.rect().center(), &mut out);
                    }
                } else {
                    out.routed.extend(self.router.release_target(device));
                    self.return_local(&mut out);
                }
            }
            ActiveTarget::Local => {
                self.choose_local_fallback(Some(previous.point), &mut out);
            }
        }
        Ok(out)
    }

    pub fn replace_display(&mut self, info: DisplayInfo) -> Result<KvmOutput, TopologyError> {
        let old = self
            .topology
            .display(info.id())
            .cloned()
            .ok_or(TopologyError::UnknownDisplay(info.id()))?;
        self.topology.replace_display(info)?;
        let updated = self
            .topology
            .display(old.id())
            .cloned()
            .ok_or(TopologyError::UnknownDisplay(old.id()))?;
        let mut out = KvmOutput::default();
        if let Some(pointer) = self.pointer
            && pointer.display == updated.id()
        {
            let mapped = remap_point(old.rect(), updated.rect(), pointer.point);
            self.switch_to(updated.id(), mapped, &mut out);
        }
        Ok(out)
    }

    fn handle_edge(
        &mut self,
        active: DisplayId,
        info: &DisplayInfo,
        edge: Edge,
        point: LogicalPoint,
        now: u64,
        out: &mut KvmOutput,
    ) {
        let outcome = match self.topology.probe_edge(active, edge, point) {
            Ok(outcome) => outcome,
            Err(_) => {
                self.pin_at_edge(info, point, out);
                return;
            }
        };
        match outcome {
            EdgeOutcome::Cross(crossing) => {
                if crossing.to_device == info.device()
                    || self.crossing_allowed(active, edge, point, now)
                {
                    self.switch_to(crossing.to, crossing.entry, out);
                } else {
                    self.arm_pending(active, edge, point, now);
                    self.pin_at_edge(info, point, out);
                }
            }
            EdgeOutcome::DeadZone { .. } | EdgeOutcome::NoNeighbor => {
                self.pending = None;
                self.pin_at_edge(info, point, out);
            }
        }
    }

    fn crossing_allowed(
        &mut self,
        display: DisplayId,
        edge: Edge,
        _point: LogicalPoint,
        now: u64,
    ) -> bool {
        if self.locked {
            self.pending = None;
            return false;
        }
        if self.policy.drag_suppression && !self.physical_buttons.is_empty() {
            self.pending = None;
            return false;
        }
        if !self.policy.required_modifiers.is_empty() {
            self.pending = None;
            return self
                .policy
                .required_modifiers
                .is_subset(&self.physical_keys);
        }
        if self.policy.dwell_ms == 0 {
            self.pending = None;
            return true;
        }
        let allowed = self.pending.is_some_and(|pending| {
            pending.display == display
                && pending.edge == edge
                && now.saturating_sub(pending.started_at) >= self.policy.dwell_ms
        });
        if allowed {
            self.pending = None;
        }
        allowed
    }

    fn arm_pending(&mut self, display: DisplayId, edge: Edge, point: LogicalPoint, now: u64) {
        if self.locked
            || (self.policy.drag_suppression && !self.physical_buttons.is_empty())
            || !self.policy.required_modifiers.is_empty()
            || self.policy.dwell_ms == 0
        {
            self.pending = None;
            return;
        }
        match self.pending {
            Some(pending) if pending.display == display && pending.edge == edge => {}
            _ => {
                self.pending = Some(PendingCrossing {
                    display,
                    edge,
                    point,
                    started_at: now,
                });
            }
        }
    }

    fn pin_at_edge(&mut self, info: &DisplayInfo, point: LogicalPoint, out: &mut KvmOutput) {
        self.pointer = Some(PointerState {
            display: info.id(),
            point,
        });
        if let ActiveTarget::Remote(device) = self.target {
            let normalized = info.rect().normalize(point);
            out.routed.push(Routed::Forward {
                target: device,
                event: InputEvent::PointerAbsolute {
                    display: info.id(),
                    x: normalized.x,
                    y: normalized.y,
                },
            });
        }
    }

    fn switch_to(&mut self, display: DisplayId, point: LogicalPoint, out: &mut KvmOutput) {
        let Some(info) = self.topology.display(display).cloned() else {
            return;
        };
        let next = if info.device() == self.local_device {
            ActiveTarget::Local
        } else {
            ActiveTarget::Remote(info.device())
        };
        if next != self.target {
            if let ActiveTarget::Remote(device) = self.target {
                out.routed.extend(self.router.release_target(device));
            }
            self.target = next;
            out.switched = Some(next);
        }
        self.pending = None;
        self.pointer = Some(PointerState { display, point });
        let normalized = info.rect().normalize(point);
        match next {
            ActiveTarget::Remote(device) => out.routed.push(Routed::Forward {
                target: device,
                event: InputEvent::PointerAbsolute {
                    display,
                    x: normalized.x,
                    y: normalized.y,
                },
            }),
            ActiveTarget::Local => out.local.push(LocalAction::WarpPointer {
                display,
                x: normalized.x,
                y: normalized.y,
            }),
        }
    }

    fn return_local(&mut self, out: &mut KvmOutput) {
        if self.target.is_local() {
            return;
        }
        self.target = ActiveTarget::Local;
        self.pending = None;
        out.switched = Some(ActiveTarget::Local);
        let anchor = self.pointer.map(|pointer| pointer.point);
        self.choose_local_fallback(anchor, out);
    }

    fn choose_local_fallback(&mut self, anchor: Option<LogicalPoint>, out: &mut KvmOutput) {
        let chosen = anchor
            .and_then(|point| {
                self.topology
                    .nearest_display_for_device(self.local_device, point)
            })
            .or_else(|| {
                self.topology
                    .displays()
                    .find(|display| display.device() == self.local_device)
                    .map(|display| display.id())
            });
        let Some(display) = chosen else {
            self.pointer = None;
            return;
        };
        let Some(info) = self.topology.display(display).cloned() else {
            self.pointer = None;
            return;
        };
        let point = info.rect().center();
        let normalized = info.rect().normalize(point);
        self.pointer = Some(PointerState { display, point });
        out.local.push(LocalAction::WarpPointer {
            display,
            x: normalized.x,
            y: normalized.y,
        });
    }
}

fn exit_edge(rect: crate::topology::LogicalRect, point: LogicalPoint) -> Option<Edge> {
    let mut best = None;
    for edge in Edge::ALL {
        let overflow = match edge {
            Edge::Left => (rect.left() - point.x).max(0) as u64,
            Edge::Right => (point.x - (rect.right() - 1)).max(0) as u64,
            Edge::Top => (rect.top() - point.y).max(0) as u64,
            Edge::Bottom => (point.y - (rect.bottom() - 1)).max(0) as u64,
        };
        if overflow > 0 && best.is_none_or(|(amount, _)| overflow > amount) {
            best = Some((overflow, edge));
        }
    }
    best.map(|(_, edge)| edge)
}

fn remap_point(
    old: crate::topology::LogicalRect,
    new: crate::topology::LogicalRect,
    point: LogicalPoint,
) -> LogicalPoint {
    LogicalPoint::new(
        new.left() + remap_axis(point.x - old.left(), old.width(), new.width()),
        new.top() + remap_axis(point.y - old.top(), old.height(), new.height()),
    )
}

fn remap_axis(offset: i64, old_size: u32, new_size: u32) -> i64 {
    if old_size <= 1 || new_size <= 1 {
        return 0;
    }
    let old_span = u128::from(old_size) - 1;
    let new_span = u128::from(new_size) - 1;
    let offset = offset.clamp(0, i64::from(old_size) - 1) as u128;
    ((offset * new_span + old_span / 2) / old_span) as i64
}
