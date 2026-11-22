use std::fmt;

use crate::error::MediaError;

pub const MAX_SUBSCRIPTION_DIMENSION: u32 = 16_384;
pub const MAX_SUBSCRIPTION_FPS: u16 = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ViewId(u64);

impl ViewId {
    pub fn new(raw: u64) -> Result<Self, MediaError> {
        if raw == 0 {
            Err(MediaError::InvalidViewId)
        } else {
            Ok(Self(raw))
        }
    }

    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for ViewId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum QualityTier {
    Low,
    #[default]
    Medium,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    view: ViewId,
    width: u32,
    height: u32,
    fps: u16,
    quality: QualityTier,
}

impl Subscription {
    pub fn new(
        view: ViewId,
        width: u32,
        height: u32,
        fps: u16,
        quality: QualityTier,
    ) -> Result<Self, MediaError> {
        if width == 0
            || height == 0
            || width > MAX_SUBSCRIPTION_DIMENSION
            || height > MAX_SUBSCRIPTION_DIMENSION
        {
            return Err(MediaError::InvalidDimensions { width, height });
        }
        if !(1..=MAX_SUBSCRIPTION_FPS).contains(&fps) {
            return Err(MediaError::InvalidFps(fps));
        }
        Ok(Self {
            view,
            width,
            height,
            fps,
            quality,
        })
    }

    pub const fn view(&self) -> ViewId {
        self.view
    }

    pub const fn width(&self) -> u32 {
        self.width
    }

    pub const fn height(&self) -> u32 {
        self.height
    }

    pub const fn fps(&self) -> u16 {
        self.fps
    }

    pub const fn quality(&self) -> QualityTier {
        self.quality
    }
}

#[derive(Debug, Clone, Default)]
pub struct SubscriptionBook {
    items: Vec<Subscription>,
}

impl SubscriptionBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, subscription: Subscription) -> Option<Subscription> {
        let view = subscription.view();
        match self.items.binary_search_by_key(&view, |item| item.view()) {
            Ok(index) => {
                let previous = std::mem::replace(&mut self.items[index], subscription);
                Some(previous)
            }
            Err(index) => {
                self.items.insert(index, subscription);
                None
            }
        }
    }

    pub fn remove(&mut self, view: ViewId) -> Option<Subscription> {
        match self.items.binary_search_by_key(&view, |item| item.view()) {
            Ok(index) => Some(self.items.remove(index)),
            Err(_) => None,
        }
    }

    pub fn get(&self, view: ViewId) -> Option<&Subscription> {
        self.items
            .binary_search_by_key(&view, |item| item.view())
            .ok()
            .map(|index| &self.items[index])
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Subscription> {
        self.items.iter()
    }

    pub fn max_fps(&self) -> Option<u16> {
        self.items.iter().map(Subscription::fps).max()
    }

    pub fn total_fps(&self) -> u32 {
        self.items.iter().map(|item| u32::from(item.fps())).sum()
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}
