# Vendored `vello_cpu 0.3.0`: signed scene-origin transport

Bead: `glisk-2hp.19.11`. This is an exact copy of crates.io `vello_cpu 0.3.0`
(`Cargo.lock` pins `0.3.0`) plus the opt-in origin API below. The default
`render()`/`render_with(RasterizerSettings::default())` paths are unchanged.

## API

```rust
pub struct RasterizerSettings {
    // existing fields...
    /// Scene pixel sampled at the destination origin.
    pub scene_origin: (i32, i32),
}

pub enum RasterizeError {
    SceneOriginOverflow,
    UnsupportedHorizontalSceneOrigin,
}

impl RenderContext {
    pub fn try_render_with(
        &self,
        target: impl Into<PixmapMut<'_>>,
        resources: &mut Resources,
        settings: RasterizerSettings,
    ) -> Result<(), RasterizeError>;
}
```

Target pixel `(x, y)` samples scene pixel
`(x - offset.x + scene_origin.x, y - offset.y + scene_origin.y)`. Sampling stays
at absolute scene coordinates; only the target row/column mapping changes.
Negative `scene_origin.y` crops scene rows above the target. Horizontal scene
cropping is rejected because the bucketer would need to skip scene columns; the
Glisk transport only scrolls vertically.

`render_with` keeps its signature and panics with the `RasterizeError` display
message on rejection. `effective_target_offset()` exposes the validated signed
placement.

## Row mapping

`Regions` now maps scene tiles to arbitrary target rows:

- target row `r` shows scene row `r - offset.y`;
- each region keeps its absolute scene tile index for the bucketer;
- the first and last visible tiles may expose a contiguous subset of a 4-row
  tile and carry `Region::row_offset` so fine packing/unpacking writes the
  matching tile-local rows (`lowp` and `highp` pack/unpack updated);
- target rows outside the scene are left to the normal `TargetInit` clear path.

No `viewport + 3` intermediate band or row copy is needed.

## Bounds

- Target allocation: `target_width * target_height * 4` bytes, independent of
  scene height.
- Coarse row state: `estimated_scene_row_state_bytes(scene_height)` =
  `ceil(scene_height / 4) * size_of::<RowState>()`.
- Region vectors are `O(visible tiles)`; no per-document pixmap is allocated.
- `scene_origin` subtraction is computed in `i64` and rejected if the effective
  offset does not fit `i32`; no wrapping.

## Verification

`tests/vello_scene_origin.rs` at the repository root proves sub-tile row mapping
at 1x/1.5x/2x, positive/negative/unaligned origins, edge clipping, all-outside
targets, overflow/horizontal rejection, bounded target data length, and
byte-identical default output.

## Known limitation: default glyph coverage is not translation-invariant

`glisk-2hp.19.13` measured that the default (non-atlas) glyph path is not
integer-translation invariant. `vello_common` flattens transformed paths into
absolute `f32` coordinates, so one sparse antialiased sample can move by one
8-bit level when the same hinted outline is painted at a different absolute
scene coordinate. The same effect reproduces with fractional circular paths, so
it is path coverage, not font code. Atlas-cached glyph runs are
translation-exact, but switching the default path to the atlas changes default
bytes. The scene-origin crop itself stays exact because it samples one recorded
scene without moving paint coordinates. Details and measurements:
`docs/evidence/glyph-scene-origin.md`; focused tests:
`tests/glyph_scene_origin.rs`.
