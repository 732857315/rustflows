use rf_capture::{DisplayId, Rect};

use crate::error::RenderError;
use crate::size::PixelSize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AspectFit {
    Contain,
    Cover,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileRequest {
    display: DisplayId,
    source: PixelSize,
}

impl TileRequest {
    pub const fn new(display: DisplayId, source: PixelSize) -> Self {
        Self { display, source }
    }

    pub const fn display(self) -> DisplayId {
        self.display
    }

    pub const fn source(self) -> PixelSize {
        self.source
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TilePlacement {
    pub display: DisplayId,
    pub cell: Rect,
    pub destination: Rect,
    pub source: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridLayout {
    viewport: PixelSize,
    columns: u16,
    gap: u32,
    padding: u32,
    fit: AspectFit,
}

impl GridLayout {
    pub fn new(
        viewport: PixelSize,
        columns: u16,
        gap: u32,
        padding: u32,
        fit: AspectFit,
    ) -> Result<Self, RenderError> {
        if columns == 0 {
            return Err(RenderError::InvalidColumns(columns));
        }
        let horizontal = u64::from(padding)
            .checked_mul(2)
            .and_then(|value| value.checked_add(u64::from(gap) * u64::from(columns - 1)))
            .ok_or(RenderError::InvalidGridSpacing)?;
        if horizontal
            .checked_add(u64::from(columns))
            .is_none_or(|required| required > u64::from(viewport.width()))
        {
            return Err(RenderError::InsufficientGridSpace);
        }
        Ok(Self {
            viewport,
            columns,
            gap,
            padding,
            fit,
        })
    }

    pub const fn viewport(&self) -> PixelSize {
        self.viewport
    }

    pub const fn columns(&self) -> u16 {
        self.columns
    }

    pub const fn gap(&self) -> u32 {
        self.gap
    }

    pub const fn padding(&self) -> u32 {
        self.padding
    }

    pub const fn fit(&self) -> AspectFit {
        self.fit
    }

    pub fn layout(&self, tiles: &[TileRequest]) -> Result<Vec<TilePlacement>, RenderError> {
        if tiles.is_empty() {
            return Ok(Vec::new());
        }
        let columns = u64::from(self.columns);
        let count = tiles.len() as u64;
        let rows = count.div_ceil(columns);
        if rows > u64::from(u32::MAX) {
            return Err(RenderError::InsufficientGridSpace);
        }
        let horizontal_spacing = u64::from(self.padding) * 2 + u64::from(self.gap) * (columns - 1);
        let vertical_spacing = u64::from(self.padding) * 2 + u64::from(self.gap) * (rows - 1);
        let available_width = u64::from(self.viewport.width())
            .checked_sub(horizontal_spacing)
            .ok_or(RenderError::InsufficientGridSpace)?;
        let available_height = u64::from(self.viewport.height())
            .checked_sub(vertical_spacing)
            .ok_or(RenderError::InsufficientGridSpace)?;
        let cell_width = available_width / columns;
        let cell_height = available_height / rows;
        if cell_width == 0 || cell_height == 0 {
            return Err(RenderError::InsufficientGridSpace);
        }
        let mut placements = Vec::with_capacity(tiles.len());
        for (index, tile) in tiles.iter().enumerate() {
            let column = index as u64 % columns;
            let row = index as u64 / columns;
            let x = u64::from(self.padding) + column * (cell_width + u64::from(self.gap));
            let y = u64::from(self.padding) + row * (cell_height + u64::from(self.gap));
            let cell = Rect::new(
                i32::try_from(x).map_err(|_| RenderError::InsufficientGridSpace)?,
                i32::try_from(y).map_err(|_| RenderError::InsufficientGridSpace)?,
                u32::try_from(cell_width).map_err(|_| RenderError::InsufficientGridSpace)?,
                u32::try_from(cell_height).map_err(|_| RenderError::InsufficientGridSpace)?,
            )
            .map_err(|_| RenderError::InsufficientGridSpace)?;
            let (source, destination) = fit_tile(tile.source(), cell, self.fit)?;
            placements.push(TilePlacement {
                display: tile.display(),
                cell,
                destination,
                source,
            });
        }
        Ok(placements)
    }
}

pub fn fit_tile(
    source: PixelSize,
    cell: Rect,
    fit: AspectFit,
) -> Result<(Rect, Rect), RenderError> {
    let source_rect = Rect::from_size(source.width(), source.height()).map_err(|_| {
        RenderError::InvalidDimensions {
            width: source.width(),
            height: source.height(),
        }
    })?;
    match fit {
        AspectFit::Contain => {
            let source_w = u64::from(source.width());
            let source_h = u64::from(source.height());
            let cell_w = u64::from(cell.width());
            let cell_h = u64::from(cell.height());
            let (destination_w, destination_h) = if source_w * cell_h > source_h * cell_w {
                let height = round_div(source_h * cell_w, source_w).max(1).min(cell_h);
                (cell_w, height)
            } else {
                let width = round_div(source_w * cell_h, source_h).max(1).min(cell_w);
                (width, cell_h)
            };
            let cell_x = u64::try_from(cell.x()).map_err(|_| RenderError::InsufficientGridSpace)?;
            let cell_y = u64::try_from(cell.y()).map_err(|_| RenderError::InsufficientGridSpace)?;
            let x = cell_x + (cell_w - destination_w) / 2;
            let y = cell_y + (cell_h - destination_h) / 2;
            let destination = Rect::new(
                i32::try_from(x).map_err(|_| RenderError::InsufficientGridSpace)?,
                i32::try_from(y).map_err(|_| RenderError::InsufficientGridSpace)?,
                u32::try_from(destination_w).map_err(|_| RenderError::InsufficientGridSpace)?,
                u32::try_from(destination_h).map_err(|_| RenderError::InsufficientGridSpace)?,
            )
            .map_err(|_| RenderError::InsufficientGridSpace)?;
            Ok((source_rect, destination))
        }
        AspectFit::Cover => {
            let source_w = u64::from(source.width());
            let source_h = u64::from(source.height());
            let cell_w = u64::from(cell.width());
            let cell_h = u64::from(cell.height());
            let (crop_w, crop_h) = if source_w * cell_h > source_h * cell_w {
                let width = round_div(source_h * cell_w, cell_h).max(1).min(source_w);
                (width, source_h)
            } else {
                let height = round_div(source_w * cell_h, cell_w).max(1).min(source_h);
                (source_w, height)
            };
            let x = (source_w - crop_w) / 2;
            let y = (source_h - crop_h) / 2;
            let crop = Rect::new(
                i32::try_from(x).map_err(|_| RenderError::InvalidSourceRegion)?,
                i32::try_from(y).map_err(|_| RenderError::InvalidSourceRegion)?,
                u32::try_from(crop_w).map_err(|_| RenderError::InvalidSourceRegion)?,
                u32::try_from(crop_h).map_err(|_| RenderError::InvalidSourceRegion)?,
            )
            .map_err(|_| RenderError::InvalidSourceRegion)?;
            Ok((crop, cell))
        }
    }
}

fn round_div(numerator: u64, denominator: u64) -> u64 {
    (numerator + denominator / 2) / denominator
}
