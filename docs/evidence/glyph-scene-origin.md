# Glyph coverage under canonical scene origins (`glisk-2hp.19.13`)

Date: 2026-12-02. Platform: macOS (darwin), debug test builds. Scope:
vendored `vello_cpu 0.3.0` / `anyrender_vello_cpu 0.18.0` and focused tests.
No Glisk pager or viewport integration was added or enabled.

## Result

- The opt-in signed scene origin is **exact for glyphs**: cropping one recorded
  scene keeps every shared row byte-identical at 1x, 1.5x, and 2x, including
  positive/negative and tile-aligned/sub-tile origins.
- The default glyph path is **not integer-translation invariant**. Painting the
  same document line at a different absolute scene coordinate moves one sparse
  antialiased coverage sample by one 8-bit level. This is the remaining blocker
  for retained-row reuse, and it is why `glisk-2hp.19.12` keeps every text
  document on the full-frame oracle.
- The drift is not glyph-specific: the same input-independent effect reproduces
  with fractional circular paths.
- No renderer change was made. Making the default path invariant would change
  default glyph pixels, which `glisk-2hp.19.13` forbids, and no opt-in change
  can reconcile retained pixels produced by the unchanged default path.

The bead stays open.

## Reproduction in the real pipeline

A Blitz/anyrender scene with `font: 16px monospace` and the usual report
fixture records a link glyph run at scene transform `y = 72`. Scrolling 20 CSS
px at 1x moves the same document row from target row 77 to row 57. The recorded
glyph commands are exact integer translations: every glyph origin differs by
exactly `(0, -20)` (checked over all runs). Rendering the two recorded scenes
with fresh `VelloCpuScenePainter`s still differs:

```
full scene, doc row 77, x = 61:   (36, 80, 182) -> (35, 79, 181)
glyph runs only:                 146 -> 147 (one channel)
link run only, fresh Resources:  219 -> 220 (one channel)
```

The drifting sample belongs to a single hinted outline glyph (`Menlo`-class
monospace, glyph origin `x = 57.609375`, baseline `y = 84`; the same glyph at
`y = 64`).

## Isolating the source

Renderer-only probes (see `tests/glyph_scene_origin.rs`):

| Variant | Reported deltas (16/20/24/40 px) |
|---|---|
| Default outline glyph run (`atlas_cache(false)`, `hint(true)`) | 1 channel differs at every reported delta |
| Same run with `atlas_cache(true)` | 0 channels differ at 4/8/12/16/20/24/40/80 px |
| Same run with `hint(false)`, no atlas | 0 channels differ for the tested deltas |
| Fractional circle path (independent of glyphs) | 2 of 64 sampled configurations differ by 1 channel |

The circle probe shows the limitation is in path coverage, not font code: a
circle translated by exactly 20 px can move one antialiased sample by one
level. Example configurations that drift at 1x: centre `(113.3, 84.823)`,
radius `9.19`; centre `(128.6, 84.166)`, radius `3.98`.

Source level: `vello_common 0.3.0` flattens transformed paths into
`flatten::Point { x: f32, y: f32 }` (`src/flatten.rs`). Coverage is therefore
computed from absolute scene coordinates rounded to f32. Two integer-translated
copies of the same path can land on opposite sides of a 1/255 coverage rounding
boundary. The atlas path avoids this because each glyph is rasterised once into
a stable slot phase and then sampled at integer positions.

## Why no bounded fix was applied

- **Make the default path invariant.** Any change that removes the 1-level flip
  changes bytes emitted by `render()` for some inputs. The bead requires the
  default `render()`/`finish()` output to stay byte-identical and forbids
  changing default glyph appearance.
- **Enable atlas caching for glyphs in the opt-in origin path.** That path is
  translation-exact, but it produces different pixels from the unchanged
  default path. Retained rows come from the previous default `paint()` frame,
  so the reconstructed frame would still differ by the same sparse samples.
- **Canonical document-space scene.** Recording glyphs at absolute document
  coordinates makes the same row deterministic across scrolls (the 19.9/19.10
  result), but it requires the caller to record a document-space scene and to
  make the full-frame oracle canonical too. That is Blitz/anyrender/Glisk
  integration work, changes full-frame bytes, and is explicitly outside this
  renderer-only bead.
- **Tolerance or rounding the comparison.** Forbidden by the bead.

A future fix needs either (a) an opt-in flatten/coverage path that subtracts a
tile/document origin before the f32 conversion, with a matching canonical
oracle, or (b) the document-space scene and full-frame oracle switch.

## Tests

`tests/glyph_scene_origin.rs`:

- `same_scene_glyph_rows_are_exact_across_scene_origins` — exact shared-row
  parity for a glyph scene cropped at positive/negative and tile-aligned/
  sub-tile origins at 1x/1.5x/2x.
- `default_render_matches_render_with_default_settings` — default path parity.
- `documented_limitation_hinted_glyphs_drift_without_the_atlas` — records the
  1-level direct-path drift at the reported deltas and proves the atlas path is
  translation-exact, with the same bounded fixture.
- `documented_limitation_fractional_paths_move_by_one_level` — source-level
  evidence that ordinary fractional paths share the limitation.
- `default_glyph_rows_are_byte_identical_across_integer_scroll` — the unmet
  acceptance criterion, ignored with the blocker reason.

Verify:

```sh
cargo test --offline --test glyph_scene_origin
cargo test --offline --test vello_scene_origin
cargo test --offline --test renderer_translation
```
