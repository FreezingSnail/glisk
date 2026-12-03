# Vendored `vello_cpu 0.3.0` patch: signed scene offset

Spike-only copy of upstream `vello_cpu 0.3.0`. The only behavioural change is
a signed scene offset so a document-space scene can be cropped to a
viewport-sized target while paint is sampled at scene coordinates.

## Diff

1. `src/render.rs`
   - `RasterizerSettings::offset: (u16, u16)` → `(i32, i32)`.
   - `target_fully_covered` still compares against `(0, 0)`.
2. `src/fine/mod.rs`
   - `FineRenderParams::target_offset: (u16, u16)` → `(i32, i32)`.
3. `src/region.rs`
   - `Regions::new` accepts a signed offset.
   - It enumerates the visible **local scene rows**
     `[max(0, -dst_y), min(scene_height, target_height - dst_y))`, gives each
     region the absolute/local scene tile index (`Region::row_idx`) and points
     the region's buffer at target row `scene_row + dst_y`.
   - `rasterize_region` already does `scene_y = region.row_idx * 4` and
     `fine.set_row_y(scene_y)`, so the fine rasterizer evaluates masks and
     paints at scene coordinates, not target coordinates.
   - Negative x offsets are asserted unsupported (Glisk scrolls vertically).
   - The visible scene origin must be tile-aligned; the harness supplies that
     by rendering a tile-aligned band and copying out the requested rows.
4. `src/lib.rs`
   - `estimated_scene_row_state_bytes(height)` helper used only by the harness
     to report `O(scene_height / 4)` row state.

Dispatch code needs no further edits: `settings.offset` flows into
`FineRenderParams::target_offset` and `Regions::new` in both single- and
multi-threaded dispatch (the multi-threaded path was not exercised; the harness
disables it).

## Upstream-shaped recommendation

Instead of a signed `offset` that also changes placement, add an explicit
`scene_origin` to `RasterizerSettings`:

```rust
pub struct RasterizerSettings {
    // existing fields...
    /// Scene coordinate placed at the destination origin. May be negative.
    pub scene_origin: (i32, i32),
}
```

and thread it as a `scene_origin`/`target_row_origin` field through
`FineRenderParams` and `Regions`. Semantics:

- target pixel `(x, y)` corresponds to scene pixel `(x + scene_origin.x,
  y + scene_origin.y)`;
- bucketer rows and strips stay at absolute scene coordinates;
- fine sampling uses absolute scene coordinates;
- `Regions` maps target rows to scene rows and skips/clips rows outside the
  target. Sub-tile origins need either a scratch tile row for clipped rows or
  the tile-aligned intermediate used by this harness (`viewport + 3` rows).

Production callers also need:

- `anyrender_vello_cpu::VelloCpuScenePainter::finish_with_scene_origin`
  (today `finish` calls `render`, i.e. offset `(0, 0)`);
- `blitz_paint::paint_scene` to emit document-space commands at a fractional
  origin (`initial_x`/`initial_y` are `u32`; post-translating recorded commands
  by `scroll * scale: f64` preserves the fractional part);
- Blitz to keep filter/effect layer bounds scroll-invariant (do not intersect
  the recorded layer bbox with the viewport), with a pixmap-budget fallback;
- detection/fallback for non-solid viewport-attached root canvas backgrounds.
