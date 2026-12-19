use std::collections::{BTreeMap, BTreeSet};

use rf_proto::{DeviceId, GroupId};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct DeviceCapabilities(u32);

impl DeviceCapabilities {
    pub const VIEW: Self = Self(1 << 0);
    pub const INPUT: Self = Self(1 << 1);
    pub const CLIPBOARD_IN: Self = Self(1 << 2);
    pub const CLIPBOARD_OUT: Self = Self(1 << 3);
    pub const FILE_IN: Self = Self(1 << 4);
    pub const FILE_OUT: Self = Self(1 << 5);
    pub const TERMINAL: Self = Self(1 << 6);
    pub const SSH_FORWARD: Self = Self(1 << 7);
    pub const AUDIO: Self = Self(1 << 8);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn all() -> Self {
        Self(0b1_1111_1111)
    }

    pub const fn contains(self, required: Self) -> bool {
        self.0 & required.0 == required.0
    }

    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn insert(&mut self, capability: Self) {
        self.0 |= capability.0;
    }
}

impl std::ops::BitOr for DeviceCapabilities {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}

impl std::ops::BitOrAssign for DeviceCapabilities {
    fn bitor_assign(&mut self, other: Self) {
        self.insert(other);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    id: DeviceId,
    groups: BTreeSet<GroupId>,
    capabilities: DeviceCapabilities,
    granted: DeviceCapabilities,
    online: bool,
}

impl Device {
    pub fn new(
        id: DeviceId,
        groups: impl IntoIterator<Item = GroupId>,
        capabilities: DeviceCapabilities,
        granted: DeviceCapabilities,
        online: bool,
    ) -> Self {
        Self {
            id,
            groups: groups.into_iter().collect(),
            capabilities,
            granted,
            online,
        }
    }

    pub const fn id(&self) -> DeviceId {
        self.id
    }

    pub fn groups(&self) -> &BTreeSet<GroupId> {
        &self.groups
    }

    pub const fn capabilities(&self) -> DeviceCapabilities {
        self.capabilities
    }

    pub const fn granted(&self) -> DeviceCapabilities {
        self.granted
    }

    pub const fn is_online(&self) -> bool {
        self.online
    }

    pub fn set_online(&mut self, online: bool) {
        self.online = online;
    }

    pub fn grant(&mut self, capabilities: DeviceCapabilities) {
        self.granted = self.granted.union(capabilities);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupMatch {
    Any,
    All,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleRequest {
    groups: BTreeSet<GroupId>,
    required: DeviceCapabilities,
    group_match: GroupMatch,
    explicit: Option<BTreeSet<DeviceId>>,
    max_devices: usize,
}

impl ScheduleRequest {
    pub fn by_groups(
        groups: impl IntoIterator<Item = GroupId>,
        required: DeviceCapabilities,
    ) -> Self {
        Self {
            groups: groups.into_iter().collect(),
            required,
            group_match: GroupMatch::Any,
            explicit: None,
            max_devices: 1,
        }
    }

    pub fn explicit(
        devices: impl IntoIterator<Item = DeviceId>,
        required: DeviceCapabilities,
        max_devices: usize,
    ) -> Self {
        Self {
            groups: BTreeSet::new(),
            required,
            group_match: GroupMatch::Any,
            explicit: Some(devices.into_iter().collect()),
            max_devices,
        }
    }

    pub const fn with_group_match(mut self, group_match: GroupMatch) -> Self {
        self.group_match = group_match;
        self
    }

    pub const fn with_max_devices(mut self, max_devices: usize) -> Self {
        self.max_devices = max_devices;
        self
    }

    pub fn groups(&self) -> &BTreeSet<GroupId> {
        &self.groups
    }

    pub const fn required(&self) -> DeviceCapabilities {
        self.required
    }

    pub const fn group_match(&self) -> GroupMatch {
        self.group_match
    }

    pub fn explicit_devices(&self) -> Option<&BTreeSet<DeviceId>> {
        self.explicit.as_ref()
    }

    pub const fn max_devices(&self) -> usize {
        self.max_devices
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ScheduleError {
    #[error("scheduling request has neither groups, capabilities, nor explicit devices")]
    EmptySelector,
    #[error("max_devices must be greater than zero")]
    ZeroLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExcludeReason {
    Offline,
    MissingCapability,
    Unauthorized,
    GroupMismatch,
    UnknownDevice,
    Limit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExcludedDevice {
    pub device: DeviceId,
    pub reason: ExcludeReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulePlan {
    pub selected: Vec<DeviceId>,
    pub excluded: Vec<ExcludedDevice>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeviceScheduler;

impl DeviceScheduler {
    pub fn schedule(
        devices: &[Device],
        request: &ScheduleRequest,
    ) -> Result<SchedulePlan, ScheduleError> {
        if request.max_devices == 0 {
            return Err(ScheduleError::ZeroLimit);
        }
        if request.explicit.is_none() && request.groups.is_empty() && request.required.is_empty() {
            return Err(ScheduleError::EmptySelector);
        }
        let mut indexed: BTreeMap<DeviceId, &Device> = BTreeMap::new();
        for device in devices {
            indexed.entry(device.id()).or_insert(device);
        }

        let mut candidates = Vec::new();
        let mut excluded = Vec::new();
        match request.explicit.as_ref() {
            Some(explicit) => {
                for id in explicit {
                    match indexed.get(id) {
                        Some(device) => {
                            if let Some(reason) = Self::exclusion(device, request) {
                                excluded.push(ExcludedDevice {
                                    device: *id,
                                    reason,
                                });
                            } else {
                                candidates.push(*id);
                            }
                        }
                        None => excluded.push(ExcludedDevice {
                            device: *id,
                            reason: ExcludeReason::UnknownDevice,
                        }),
                    }
                }
            }
            None => {
                for device in indexed.values() {
                    if let Some(reason) = Self::exclusion(device, request) {
                        excluded.push(ExcludedDevice {
                            device: device.id(),
                            reason,
                        });
                    } else {
                        candidates.push(device.id());
                    }
                }
            }
        }

        candidates.sort_unstable();
        let mut selected = Vec::new();
        for id in candidates {
            if selected.len() < request.max_devices {
                selected.push(id);
            } else {
                excluded.push(ExcludedDevice {
                    device: id,
                    reason: ExcludeReason::Limit,
                });
            }
        }
        excluded.sort_by(|left, right| {
            left.device
                .cmp(&right.device)
                .then_with(|| Self::reason_rank(left.reason).cmp(&Self::reason_rank(right.reason)))
        });
        Ok(SchedulePlan { selected, excluded })
    }

    fn exclusion(device: &Device, request: &ScheduleRequest) -> Option<ExcludeReason> {
        if !device.online {
            return Some(ExcludeReason::Offline);
        }
        if !device.capabilities.contains(request.required) {
            return Some(ExcludeReason::MissingCapability);
        }
        if !device.granted.contains(request.required) {
            return Some(ExcludeReason::Unauthorized);
        }
        if request.explicit.is_none() && !request.groups.is_empty() {
            let matched = match request.group_match {
                GroupMatch::Any => device
                    .groups
                    .iter()
                    .any(|group| request.groups.contains(group)),
                GroupMatch::All => request
                    .groups
                    .iter()
                    .all(|group| device.groups.contains(group)),
            };
            if !matched {
                return Some(ExcludeReason::GroupMismatch);
            }
        }
        None
    }

    fn reason_rank(reason: ExcludeReason) -> u8 {
        match reason {
            ExcludeReason::Offline => 0,
            ExcludeReason::MissingCapability => 1,
            ExcludeReason::Unauthorized => 2,
            ExcludeReason::GroupMismatch => 3,
            ExcludeReason::UnknownDevice => 4,
            ExcludeReason::Limit => 5,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(byte: u8) -> DeviceId {
        DeviceId([byte; 16])
    }

    fn group(byte: u8) -> GroupId {
        GroupId([byte; 16])
    }

    fn entry(
        byte: u8,
        groups: &[GroupId],
        capabilities: DeviceCapabilities,
        granted: DeviceCapabilities,
        online: bool,
    ) -> Device {
        Device::new(
            device(byte),
            groups.iter().copied(),
            capabilities,
            granted,
            online,
        )
    }

    #[test]
    fn group_and_capability_selection_is_deterministic() {
        let g1 = group(1);
        let g2 = group(2);
        let devices = vec![
            entry(
                2,
                &[g1],
                DeviceCapabilities::VIEW,
                DeviceCapabilities::VIEW,
                true,
            ),
            entry(
                1,
                &[g1],
                DeviceCapabilities::VIEW,
                DeviceCapabilities::VIEW,
                true,
            ),
            entry(
                3,
                &[g2],
                DeviceCapabilities::VIEW,
                DeviceCapabilities::VIEW,
                true,
            ),
        ];
        let request =
            ScheduleRequest::by_groups([g1], DeviceCapabilities::VIEW).with_max_devices(2);
        let plan = DeviceScheduler::schedule(&devices, &request).unwrap();
        assert_eq!(plan.selected, vec![device(1), device(2)]);
        assert_eq!(plan.excluded.len(), 1);
        assert_eq!(plan.excluded[0].device, device(3));
        assert_eq!(plan.excluded[0].reason, ExcludeReason::GroupMismatch);
    }

    #[test]
    fn all_group_match_requires_every_group() {
        let g1 = group(1);
        let g2 = group(2);
        let devices = vec![
            entry(
                1,
                &[g1, g2],
                DeviceCapabilities::VIEW,
                DeviceCapabilities::VIEW,
                true,
            ),
            entry(
                2,
                &[g1],
                DeviceCapabilities::VIEW,
                DeviceCapabilities::VIEW,
                true,
            ),
        ];
        let request = ScheduleRequest::by_groups([g1, g2], DeviceCapabilities::VIEW)
            .with_group_match(GroupMatch::All);
        let plan = DeviceScheduler::schedule(&devices, &request).unwrap();
        assert_eq!(plan.selected, vec![device(1)]);
        assert_eq!(plan.excluded[0].reason, ExcludeReason::GroupMismatch);
    }

    #[test]
    fn offline_missing_capability_and_unauthorized_are_excluded() {
        let g = group(1);
        let devices = vec![
            entry(
                1,
                &[g],
                DeviceCapabilities::VIEW,
                DeviceCapabilities::VIEW,
                false,
            ),
            entry(
                2,
                &[g],
                DeviceCapabilities::INPUT,
                DeviceCapabilities::INPUT,
                true,
            ),
            entry(
                3,
                &[g],
                DeviceCapabilities::VIEW | DeviceCapabilities::INPUT,
                DeviceCapabilities::FILE_OUT,
                true,
            ),
        ];
        let request = ScheduleRequest::by_groups([g], DeviceCapabilities::VIEW);
        let plan = DeviceScheduler::schedule(&devices, &request).unwrap();
        assert!(plan.selected.is_empty());
        let reasons: Vec<_> = plan.excluded.iter().map(|entry| entry.reason).collect();
        assert!(reasons.contains(&ExcludeReason::Offline));
        assert!(reasons.contains(&ExcludeReason::MissingCapability));
        assert!(reasons.contains(&ExcludeReason::Unauthorized));
    }

    #[test]
    fn explicit_selection_never_grants_permission() {
        let g = group(1);
        let devices = vec![
            entry(
                1,
                &[g],
                DeviceCapabilities::VIEW | DeviceCapabilities::INPUT,
                DeviceCapabilities::VIEW,
                true,
            ),
            entry(
                2,
                &[g],
                DeviceCapabilities::VIEW | DeviceCapabilities::INPUT,
                DeviceCapabilities::VIEW | DeviceCapabilities::INPUT,
                true,
            ),
        ];
        let request = ScheduleRequest::explicit(
            [device(1), device(2), device(9)],
            DeviceCapabilities::INPUT,
            4,
        );
        let plan = DeviceScheduler::schedule(&devices, &request).unwrap();
        assert_eq!(plan.selected, vec![device(2)]);
        assert!(plan.excluded.iter().any(|entry| {
            entry.device == device(1) && entry.reason == ExcludeReason::Unauthorized
        }));
        assert!(plan.excluded.iter().any(|entry| {
            entry.device == device(9) && entry.reason == ExcludeReason::UnknownDevice
        }));
    }

    #[test]
    fn limits_and_empty_selectors_are_validated() {
        let devices = vec![entry(
            1,
            &[],
            DeviceCapabilities::VIEW,
            DeviceCapabilities::VIEW,
            true,
        )];
        let request = ScheduleRequest::by_groups([], DeviceCapabilities::VIEW).with_max_devices(0);
        assert_eq!(
            DeviceScheduler::schedule(&devices, &request),
            Err(ScheduleError::ZeroLimit)
        );
        let request =
            ScheduleRequest::by_groups([group(5)], DeviceCapabilities::VIEW).with_max_devices(1);
        assert!(
            DeviceScheduler::schedule(&devices, &request)
                .unwrap()
                .selected
                .is_empty()
        );
        let empty = ScheduleRequest::by_groups([], DeviceCapabilities::empty());
        assert_eq!(
            DeviceScheduler::schedule(&devices, &empty),
            Err(ScheduleError::EmptySelector)
        );
    }

    #[test]
    fn capability_bitsets_are_composable() {
        let combined = DeviceCapabilities::VIEW.union(DeviceCapabilities::INPUT);
        assert!(combined.contains(DeviceCapabilities::VIEW));
        assert!(combined.contains(DeviceCapabilities::INPUT));
        assert!(combined.intersects(DeviceCapabilities::INPUT));
        assert!(!combined.contains(DeviceCapabilities::FILE_IN));
        assert!(!DeviceCapabilities::all().is_empty());
        let mut caps = DeviceCapabilities::empty();
        caps.insert(DeviceCapabilities::AUDIO);
        assert!(caps.contains(DeviceCapabilities::AUDIO));
    }
}
