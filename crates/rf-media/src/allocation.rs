use std::collections::BTreeSet;

use crate::error::MediaError;
use crate::subscription::ViewId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileDemand {
    view: ViewId,
    weight: u32,
    min_bps: u32,
    max_bps: u32,
    active: bool,
}

impl TileDemand {
    pub fn new(
        view: ViewId,
        weight: u32,
        min_bps: u32,
        max_bps: u32,
        active: bool,
    ) -> Result<Self, MediaError> {
        if weight == 0 {
            return Err(MediaError::InvalidTileWeight);
        }
        if min_bps > max_bps {
            return Err(MediaError::InvalidTileLimits {
                minimum: min_bps,
                maximum: max_bps,
            });
        }
        Ok(Self {
            view,
            weight,
            min_bps,
            max_bps,
            active,
        })
    }

    pub const fn view(&self) -> ViewId {
        self.view
    }

    pub const fn weight(&self) -> u32 {
        self.weight
    }

    pub const fn min_bps(&self) -> u32 {
        self.min_bps
    }

    pub const fn max_bps(&self) -> u32 {
        self.max_bps
    }

    pub const fn active(&self) -> bool {
        self.active
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileAllocation {
    pub view: ViewId,
    pub bps: u64,
    pub below_min: bool,
}

pub fn allocate_fair(
    total_bps: u64,
    demands: &[TileDemand],
) -> Result<Vec<TileAllocation>, MediaError> {
    let mut seen = BTreeSet::new();
    for demand in demands {
        if !seen.insert(demand.view()) {
            return Err(MediaError::DuplicateTile {
                view: demand.view(),
            });
        }
    }
    let active: Vec<usize> = demands
        .iter()
        .enumerate()
        .filter_map(|(index, demand)| demand.active().then_some(index))
        .collect();
    let mut allocations = vec![0u64; demands.len()];
    if active.is_empty() {
        return Ok(build_allocations(demands, &allocations, &active));
    }
    let sum_min: u128 = active
        .iter()
        .map(|&index| u128::from(demands[index].min_bps()))
        .sum();
    if sum_min > u128::from(total_bps) {
        distribute_insufficient(total_bps, demands, &active, &mut allocations);
    } else {
        for &index in &active {
            allocations[index] = u64::from(demands[index].min_bps());
        }
        let sum_min_u64 = sum_min as u64;
        fill_remaining(total_bps - sum_min_u64, demands, &active, &mut allocations);
    }
    Ok(build_allocations(demands, &allocations, &active))
}

fn build_allocations(
    demands: &[TileDemand],
    allocations: &[u64],
    active: &[usize],
) -> Vec<TileAllocation> {
    demands
        .iter()
        .enumerate()
        .map(|(index, demand)| TileAllocation {
            view: demand.view(),
            bps: allocations[index],
            below_min: active.contains(&index) && allocations[index] < u64::from(demand.min_bps()),
        })
        .collect()
}

fn distribute_insufficient(
    total_bps: u64,
    demands: &[TileDemand],
    active: &[usize],
    allocations: &mut [u64],
) {
    if total_bps == 0 {
        return;
    }
    let sum_min: u128 = active
        .iter()
        .map(|&index| u128::from(demands[index].min_bps()))
        .sum();
    if sum_min == 0 {
        return;
    }
    let mut residuals = Vec::with_capacity(active.len());
    let mut assigned = 0u64;
    for &index in active {
        let numerator = u128::from(total_bps) * u128::from(demands[index].min_bps());
        let share = numerator / sum_min;
        allocations[index] = share as u64;
        assigned = assigned.saturating_add(share as u64);
        residuals.push((index, numerator % sum_min));
    }
    let mut leftover = total_bps.saturating_sub(assigned);
    residuals.sort_by(|left, right| {
        right
            .1
            .cmp(&left.1)
            .then_with(|| demands[left.0].view().cmp(&demands[right.0].view()))
    });
    let limit = usize::try_from(leftover)
        .unwrap_or(usize::MAX)
        .min(residuals.len());
    for &(index, _) in residuals.iter().take(limit) {
        if leftover == 0 {
            break;
        }
        allocations[index] = allocations[index].saturating_add(1);
        leftover -= 1;
    }
}

fn fill_remaining(
    mut remaining: u64,
    demands: &[TileDemand],
    active: &[usize],
    allocations: &mut [u64],
) {
    while remaining > 0 {
        let eligible: Vec<usize> = active
            .iter()
            .copied()
            .filter(|&index| allocations[index] < u64::from(demands[index].max_bps()))
            .collect();
        if eligible.is_empty() {
            return;
        }
        let total_weight: u128 = eligible
            .iter()
            .map(|&index| u128::from(demands[index].weight()))
            .sum();
        let mut residuals = Vec::with_capacity(eligible.len());
        let mut distributed = 0u64;
        for &index in &eligible {
            let numerator = u128::from(remaining) * u128::from(demands[index].weight());
            let share = (numerator / total_weight) as u64;
            let capacity = u64::from(demands[index].max_bps()) - allocations[index];
            let grant = share.min(capacity);
            allocations[index] += grant;
            distributed = distributed.saturating_add(grant);
            residuals.push((index, numerator % total_weight));
        }
        remaining -= distributed;
        if distributed == 0 {
            residuals.sort_by(|left, right| {
                right
                    .1
                    .cmp(&left.1)
                    .then_with(|| demands[left.0].view().cmp(&demands[right.0].view()))
            });
            let limit = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(residuals.len());
            let mut granted = 0u64;
            for &(index, _) in residuals.iter().take(limit) {
                if remaining == 0 {
                    break;
                }
                let capacity = u64::from(demands[index].max_bps()) - allocations[index];
                if capacity > 0 {
                    allocations[index] += 1;
                    remaining -= 1;
                    granted += 1;
                }
            }
            if granted == 0 {
                return;
            }
        }
    }
}
