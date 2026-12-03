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
            width,
            height: self.height,
            areas,
        }
    }

    pub(crate) fn areas(&mut self) -> &mut [&'a mut [u8]; Tile::HEIGHT as usize] {
        &mut self.areas
    }

    fn from_rows(
        row_idx: usize,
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
            width,
            height,
            areas,
        }
    }
}

/// Split a pixmap into an array of regions.
pub(crate) struct Regions<'a> {
    regions: Vec<Region<'a>>,
}

impl<'a> Regions<'a> {
    /// Split `target` into tile-row regions for the visible part of a scene.
    ///
    /// `offset` is the signed position of the scene origin in the target. A
    /// negative `dst_y` crops the scene to rows `-dst_y..-dst_y + target.height()`
    /// while still exposing absolute scene row indices (`Region::row_idx`) to
    /// the bucketer and the fine rasterizer. This is what lets a document-space
    /// scene be rasterized into a viewport-sized target with paint sampled at
    /// scene coordinates instead of target coordinates.
    ///
    /// Spike limitation: the visible scene origin must be tile-aligned along y
    /// and `dst_x` must be non-negative. Sub-tile crop offsets need a row-shift
    /// copy step that this prototype does not implement.
    pub(crate) fn new(
        target: &'a mut PixmapMut<'_>,
        scene_size: (u16, u16),
        offset: (i32, i32),
        row_count: usize,
    ) -> Self {
        let (dst_x, dst_y) = offset;

        assert!(
            dst_x >= 0,
            "negative x scene offsets are not supported by this spike patch"
        );

        let scene_width = i32::from(scene_size.0);
        let scene_height = i32::from(scene_size.1);
        let target_width = i32::from(target.width());
        let target_height = i32::from(target.height());

        let width = scene_width.min(target_width.saturating_sub(dst_x));
        if width <= 0 {
            return Self {
                regions: Vec::new(),
            };
        }

        // Target row `r_t` shows scene row `r_s = r_t - dst_y`.
        let first_scene_row = (-dst_y).max(0);
        let last_scene_row = (target_height - dst_y).min(scene_height);
        if last_scene_row <= first_scene_row {
            return Self {
                regions: Vec::new(),
            };
        }

        assert_eq!(
            first_scene_row % i32::from(Tile::HEIGHT),
            0,
            "sub-tile scene crop offsets are not supported by this spike patch"
        );

        let target_y = dst_y + first_scene_row;
        let visible_height = (last_scene_row - first_scene_row) as usize;
        let row_count = row_count.min(visible_height.div_ceil(Tile::HEIGHT as usize));
        let stride = usize::from(target.width()) * COLOR_COMPONENTS;
        let x_offset = usize::try_from(dst_x).expect("non-negative x offset") * COLOR_COMPONENTS;
        let render_bytes = visible_height * stride;
        let target = target.data_mut();
        let mut remaining =
            &mut target[usize::try_from(target_y).expect("non-negative target y") * stride..]
                [..render_bytes];
        let mut regions = Vec::with_capacity(row_count);

        let first_tile = first_scene_row / i32::from(Tile::HEIGHT);
        for idx in 0..row_count {
            let scene_row = first_scene_row + idx as i32 * i32::from(Tile::HEIGHT);
            let row_height =
                ((last_scene_row - scene_row) as u16).min(Tile::HEIGHT);
            let band_len = usize::from(row_height) * stride;
            let (buffer, rest) = remaining.split_at_mut(band_len);
            let row_idx = usize::try_from(first_tile).expect("non-negative first tile") + idx;
            regions.push(Region::from_rows(
                row_idx,
                width as u16,
                row_height,
                stride,
                x_offset,
                buffer,
            ));
            remaining = rest;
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
}
