// Copyright 2025 the Vello Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Splitting a single mutable buffer into regions that can be accessed concurrently.

use crate::fine::COLOR_COMPONENTS;
use alloc::vec::Vec;
use vello_common::geometry::RectU16;
use vello_common::pixmap::PixmapMut;
use vello_common::tile::Tile;

/// A view into a part of a single strip row of a pixmap.
#[derive(Default, Debug)]
pub struct Region<'a> {
    pub(crate) row_idx: usize,
    /// First scene row inside the tile that this region exposes.
    ///
    /// Zero for a full tile and for a tile clipped at the bottom. A tile
    /// clipped at the top exposes scene rows `row_offset..Tile::HEIGHT` in
    /// its target rows `0..height`, so packing and unpacking must shift the
    /// tile-local row index.
    pub(crate) row_offset: u16,
    width: u16,
    pub(crate) height: u16,
    areas: [&'a mut [u8]; Tile::HEIGHT as usize],
}

impl<'a> Region<'a> {
    #[doc(hidden)]
    pub fn new(pixmap: &'a mut PixmapMut<'_>, rect: RectU16) -> Self {
        Self::new_from_row(pixmap, rect, 0)
    }

    pub(crate) fn new_from_row(
        pixmap: &'a mut PixmapMut<'_>,
        rect: RectU16,
        row_idx: usize,
    ) -> Self {
        let width = rect.width();
        let height = rect.height().min(Tile::HEIGHT);
        let row_stride = usize::from(pixmap.width()) * COLOR_COMPONENTS;
        let start_offset = usize::from(rect.y0) * row_stride;
        let x_offset = usize::from(rect.x0) * COLOR_COMPONENTS;
        let buffer = pixmap.data_mut();
        Self::from_rows(
            row_idx,
            0,
            width,
            height,
            row_stride,
            x_offset,
            &mut buffer[start_offset..],
        )
    }

    pub(crate) fn row_mut(&mut self, y: u16) -> &mut [u8] {
        self.areas[usize::from(y)]
    }

    pub(crate) fn width(&self) -> u16 {
        self.width
    }

    /// Return a horizontal sub-span of the region.
    pub(crate) fn sub_span(&mut self, x: u16, width: u16) -> Region<'_> {
        let x_offset = usize::from(x) * COLOR_COMPONENTS;
        let row_width_bytes = usize::from(width) * COLOR_COMPONENTS;
        let mut areas: [&mut [u8]; Tile::HEIGHT as usize] = [&mut [], &mut [], &mut [], &mut []];

        for (source, area) in self
            .areas
            .iter_mut()
            .take(usize::from(self.height))
            .zip(areas.iter_mut())
        {
            let (_, source) = source.split_at_mut(x_offset);
            let (source, _) = source.split_at_mut(row_width_bytes);
            *area = source;
        }

        Region {
            row_idx: self.row_idx,
            row_offset: self.row_offset,
            width,
            height: self.height,
            areas,
        }
    }

    pub(crate) fn areas(&mut self) -> &mut [&'a mut [u8]; Tile::HEIGHT as usize] {
        &mut self.areas
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "region geometry is explicit to keep row mapping in one place"
    )]
    fn from_rows(
        row_idx: usize,
        row_offset: u16,
        width: u16,
        height: u16,
        row_stride: usize,
        x_offset: usize,
        mut rows: &'a mut [u8],
    ) -> Self {
        let row_width_bytes = usize::from(width) * COLOR_COMPONENTS;
        let mut areas: [&mut [u8]; Tile::HEIGHT as usize] = [&mut [], &mut [], &mut [], &mut []];

        for area in areas.iter_mut().take(usize::from(height)) {
            let (row, rest) = rows.split_at_mut(row_stride);
            let (_, row) = row.split_at_mut(x_offset);
            let (row, _) = row.split_at_mut(row_width_bytes);
            *area = row;
            rows = rest;
        }

        Self {
            row_idx,
            row_offset,
            width,
            height,
            areas,
        }
    }
}

/// Split a pixmap into an array of regions.
///
/// `offset` is the signed position of the scene origin in the target. A
/// negative `y` crops scene rows above the target, so target row `r` shows
/// scene row `r - offset.y`. Region boundaries stay at scene tile boundaries;
/// the first and last visible tiles therefore expose a contiguous subset of a
/// tile and carry [`Region::row_offset`] so fine rasterization can pack the
/// matching scene rows into fixed target rows.
pub(crate) struct Regions<'a> {
    regions: Vec<Region<'a>>,
}

impl<'a> Regions<'a> {
    pub(crate) fn new(
        target: &'a mut PixmapMut<'_>,
        scene_size: (u16, u16),
        offset: (i32, i32),
        row_count: usize,
    ) -> Self {
        let empty = Self {
            regions: Vec::new(),
        };

        let dst_x = i64::from(offset.0);
        let dst_y = i64::from(offset.1);
        // Horizontal cropping would need the bucketer to skip scene columns.
        // The canonical-origin path only scrolls vertically, so reject rather
        // than silently aliasing scene columns.
        if dst_x < 0 {
            return empty;
        }

        let scene_width = i64::from(scene_size.0);
        let scene_height = i64::from(scene_size.1);
        let target_width = i64::from(target.width());
        let target_height = i64::from(target.height());

        let width = scene_width.min(target_width.saturating_sub(dst_x));
        if width <= 0 || scene_height == 0 || target_height == 0 {
            return empty;
        }

        // Scene row `s` is placed at target row `s + dst_y`. Clip the scene
        // rows that intersect the target.
        let first_scene_y = (-dst_y).max(0);
        let last_scene_y = (target_height - dst_y).min(scene_height);
        if last_scene_y <= first_scene_y {
            return empty;
        }

        let tile_height = i64::from(Tile::HEIGHT);
        let first_tile = first_scene_y.div_euclid(tile_height);
        let last_tile = (last_scene_y + tile_height - 1).div_euclid(tile_height);
        let visible_tiles = last_tile - first_tile;
        let row_count = row_count.min(usize::try_from(visible_tiles).unwrap_or(usize::MAX));
        if row_count == 0 {
            return empty;
        }

        let stride = usize::try_from(target_width * COLOR_COMPONENTS as i64)
            .expect("target stride fits in usize");
        let x_offset = usize::try_from(dst_x * COLOR_COMPONENTS as i64)
            .expect("validated non-negative x offset");
        let first_target_row = first_scene_y + dst_y;
        let visible_rows = last_scene_y - first_scene_y;
        let start = usize::try_from(first_target_row * stride as i64)
            .expect("validated non-negative target row");
        let len = usize::try_from(visible_rows * stride as i64).expect("visible rows fit in usize");

        let target = target.data_mut();
        let mut remaining = &mut target[start..start + len];
        let mut regions = Vec::with_capacity(row_count);

        for tile_idx in first_tile..first_tile + row_count as i64 {
            let tile_start = tile_idx * tile_height;
            let target_start = tile_start + dst_y;
            let clip_top = (-target_start).max(0).max(first_scene_y - tile_start);
            let clip_bottom = (target_start + tile_height - target_height)
                .max(0)
                .max(tile_start + tile_height - scene_height);
            let height = tile_height - clip_top - clip_bottom;
            if height <= 0 {
                continue;
            }

            let band_len = usize::try_from(height * stride as i64).expect("band fits in usize");
            let (buffer, rest) = remaining.split_at_mut(band_len);
            remaining = rest;

            regions.push(Region::from_rows(
                usize::try_from(tile_idx).expect("non-negative tile index"),
                u16::try_from(clip_top).expect("tile clip fits u16"),
                u16::try_from(width).expect("visible width fits u16"),
                u16::try_from(height).expect("tile height fits u16"),
                stride,
                x_offset,
                buffer,
            ));
        }

        Self { regions }
    }

    pub(crate) fn update(&mut self, func: impl FnMut(&mut Region<'_>)) {
        self.regions.iter_mut().for_each(func);
    }

    #[cfg(feature = "multithreading")]
    pub(crate) fn update_par(&mut self, func: impl Fn(&mut Region<'_>) + Send + Sync) {
        use rayon::iter::{IntoParallelRefMutIterator, ParallelIterator};

        self.regions.par_iter_mut().for_each(func);
    }
}

#[cfg(test)]
mod tests {
    use super::Regions;
    use vello_common::pixmap::Pixmap;

    #[test]
    fn regions_with_off_target_offsets_do_not_panic() {
        for offset in [(20, 0), (0, 20)] {
            let mut pixmap = Pixmap::new(10, 10);
            let mut pixmap = pixmap.as_mut();
            let _regions = Regions::new(&mut pixmap, (4, 4), offset, 1);
        }
    }

    #[test]
    fn sub_tile_scene_origin_keeps_target_rows_fixed() {
        // Scene is 8 rows, target is 4 rows. Origin -1 means target row 0
        // shows scene row 1 and target row 3 shows scene row 4. The first
        // region is clipped at the top (scene rows 1..4); the second exposes
        // only scene row 4.
        let mut pixmap = Pixmap::new(2, 4);
        let mut pixmap = pixmap.as_mut();
        let regions = Regions::new(&mut pixmap, (2, 8), (0, -1), 2);
        assert_eq!(regions.regions.len(), 2);
        assert_eq!(regions.regions[0].row_idx, 0);
        assert_eq!(regions.regions[0].row_offset, 1);
        assert_eq!(regions.regions[0].height, 3);
        assert_eq!(regions.regions[1].row_idx, 1);
        assert_eq!(regions.regions[1].row_offset, 0);
        assert_eq!(regions.regions[1].height, 1);
    }

    #[test]
    fn sub_tile_origin_above_scene_is_empty() {
        let mut pixmap = Pixmap::new(2, 4);
        let mut pixmap = pixmap.as_mut();
        let regions = Regions::new(&mut pixmap, (2, 4), (0, 20), 1);
        assert!(regions.regions.is_empty());
    }

    #[test]
    fn negative_horizontal_origin_is_empty() {
        let mut pixmap = Pixmap::new(2, 4);
        let mut pixmap = pixmap.as_mut();
        let regions = Regions::new(&mut pixmap, (2, 4), (-1, 0), 1);
        assert!(regions.regions.is_empty());
    }
}
