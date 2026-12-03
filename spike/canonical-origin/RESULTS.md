# Results: canonical-origin sampling feasibility (glisk-2hp.19.9)

Date: 2026-12-01. Platform: macOS (darwin), release build. Dependency:
vendored `vello_cpu 0.3.0` with the signed scene offset in
`vendor/vello_cpu/PATCH.md`. Raw run output: `RESULTS.raw.txt`.

## Method

Fixtures are recorded in **document coordinates** into a
`RenderContext` whose scene height is the document height, then rasterized into
a `192x160` physical target with `offset = (0, -aligned_scroll)`. Scroll
positions `[0, 13, 37, 61, 97]` include non-tile-aligned values. The same
fixture is also rendered the current way (`Legacy`: viewport-space scene,
unsigned zero offset) for a baseline and for full-frame comparison.

- **same-row drift**: for two scroll positions, compare every target pixel that
  shows the same physical document row. Exact parity requires 0.
- **canonical vs legacy**: compare full frames at the same scroll.
- **strip parity**: render the newly exposed document rows into a strip-sized
  target and compare with the matching rows of a fresh canonical frame.

The harness records document-space commands, so it is a renderer-level
feasibility prototype, not a Blitz/anyrender integration.

## Matrix

```
viewport 192x160 physical px, document 340 CSS px, scroll positions [0, 13, 37, 61, 97] physical px

## scale 1x (document 340 physical px, 85 vello rows)

| class | legacy same-row drift | canonical same-row drift | canonical vs legacy full frame | required |
|---|---:|---:|---:|:---:|
| fractional-gradient | 3 px | 0 px | 1 px, max delta 1 | yes |
| glyphs | 0 px | 0 px | 0 px, max delta 0 | yes |
| raster-image | 0 px | 0 px | 0 px, max delta 0 | yes |
| blur | 0 px | 0 px | 0 px, max delta 0 | yes |
| box-shadow | 0 px | 0 px | 0 px, max delta 0 | yes |
| filter-layer | 65746 px | 0 px | 17713 px, max delta 104 | yes |
| clipping | 0 px | 0 px | 0 px, max delta 0 | yes |
| root-background-doc | 0 px | 0 px | 0 px, max delta 0 | yes |
| root-background-solid | 0 px | 0 px | 0 px, max delta 0 | yes |
| root-background-viewport | 214272 px | 214272 px | 0 px, max delta 0 | no (exclusion) |

## scale 1.5x (document 512 physical px, 128 vello rows)

| class | legacy same-row drift | canonical same-row drift | canonical vs legacy full frame | required |
|---|---:|---:|---:|:---:|
| fractional-gradient | 0 px | 0 px | 0 px, max delta 0 | yes |
| glyphs | 0 px | 0 px | 0 px, max delta 0 | yes |
| raster-image | 0 px | 0 px | 0 px, max delta 0 | yes |
| blur | 0 px | 0 px | 0 px, max delta 0 | yes |
| box-shadow | 0 px | 0 px | 0 px, max delta 0 | yes |
| filter-layer | 78636 px | 0 px | 18610 px, max delta 105 | yes |
| clipping | 0 px | 0 px | 0 px, max delta 0 | yes |
| root-background-doc | 0 px | 0 px | 0 px, max delta 0 | yes |
| root-background-solid | 0 px | 0 px | 0 px, max delta 0 | yes |
| root-background-viewport | 214272 px | 214272 px | 0 px, max delta 0 | no (exclusion) |

## scale 2x (document 680 physical px, 170 vello rows)

| class | legacy same-row drift | canonical same-row drift | canonical vs legacy full frame | required |
|---|---:|---:|---:|:---:|
| fractional-gradient | 0 px | 0 px | 0 px, max delta 0 | yes |
| glyphs | 0 px | 0 px | 0 px, max delta 0 | yes |
| raster-image | 0 px | 0 px | 0 px, max delta 0 | yes |
| blur | 0 px | 0 px | 0 px, max delta 0 | yes |
| box-shadow | 0 px | 0 px | 0 px, max delta 0 | yes |
| filter-layer | 73661 px | 0 px | 17615 px, max delta 107 | yes |
| clipping | 0 px | 0 px | 0 px, max delta 0 | yes |
| root-background-doc | 0 px | 0 px | 0 px, max delta 0 | yes |
| root-background-solid | 0 px | 0 px | 0 px, max delta 0 | yes |
| root-background-viewport | 214272 px | 214272 px | 0 px, max delta 0 | no (exclusion) |

## canonical strip parity (fractional gradient)

| scale | shift | rows | differing px | max delta |
|---|---:|---:|---:|---:|
| 1x | 13 | 2496 | 0 | 0 |
| 1x | 37 | 7104 | 0 | 0 |
| 1x | 48 | 9216 | 0 | 0 |
| 1.5x | 13 | 2496 | 0 | 0 |
| 1.5x | 37 | 7104 | 0 | 0 |
| 1.5x | 48 | 9216 | 0 | 0 |
| 2x | 13 | 2496 | 0 | 0 |
| 2x | 37 | 7104 | 0 | 0 |
| 2x | 48 | 9216 | 0 | 0 |
```

## Cost and bounds

```
| scale | mode | full frame median | target | intermediate | scene row state | rows |
|---|---|---:|---:|---:|---:|---:|
| 1x | legacy | 0.026 ms | 122880 B | 0 B | 8160 B | 85 |
| 1x | canonical | 0.025 ms | 122880 B | 2304 B | 8160 B | 85 |
| 1.5x | legacy | 0.029 ms | 122880 B | 0 B | 12288 B | 128 |
| 1.5x | canonical | 0.029 ms | 122880 B | 2304 B | 12288 B | 128 |
| 2x | legacy | 0.031 ms | 122880 B | 0 B | 16320 B | 170 |
| 2x | canonical | 0.032 ms | 122880 B | 2304 B | 16320 B | 170 |

| scale | strip shift | target | strip median | full frame median | strip/full |
|---|---:|---:|---:|---:|---:|
| 1x | 37 | 28416 B | 0.013 ms | 0.027 ms | 0.48 |
| 1.5x | 37 | 28416 B | 0.006 ms | 0.027 ms | 0.23 |
| 2x | 37 | 28416 B | 0.013 ms | 0.025 ms | 0.50 |
```

The 192x160 target is small on purpose (fast matrix). Bounds, not absolute
latency, are the result:

- Raster allocation stays `viewport * 4` plus at most 3 extra rows for the
  tile-aligned crop. No document-height backing image.
- Per-frame bucketer state is `ceil(doc_height/4) * sizeof(RowState)`
  (`RowState` is ~96 B in this build): 16 KB at 680 px, 1.44 MB at 60,000 px.
- Tall-document probe (2x, one viewport gradient):

```
| CSS height | physical rows | vello rows | scene row state | median render | target |
|---|---:|---:|---:|---:|---:|
| 340 | 680 | 170 | 16320 B | 0.026 ms | 122880 B |
| 2000 | 4000 | 1000 | 96000 B | 0.026 ms | 122880 B |
| 8000 | 16000 | 4000 | 384000 B | 0.036 ms | 122880 B |
| 30000 | 60000 | 15000 | 1440000 B | 0.067 ms | 122880 B |
```

- Scene height is a `u16`: 65,535 physical rows. Exact canonical eligibility is
  therefore 65,535 CSS px at 1x, 43,690 CSS px at 1.5x, and 32,768 CSS px at 2x.
  Longer documents need chunking or full-frame fallback.

## Findings

1. **Same-document-row parity is exact for all document-row fixtures.** With
   the signed offset and canonical filter-layer bounds, fractional gradients,
   glyph runs, raster images, blur, box shadows, filter layers, clipping, and
   document/solid root backgrounds all produce 0 differing pixels across the
   scroll matrix at 1x/1.5x/2x, including sub-tile scrolls and strips.

2. **Non-solid viewport-attached root background cannot be reused.** It is a
   function of the target row, not the document row; 214,272 differing pixels
   across the matrix, by construction. It must force a full-frame fallback or
   be painted as a separate per-frame background layer under reused content.
   The current `viewport_pinned_content` check does not catch the propagated
   root/body canvas background (`background-attachment` is not the only case).

3. **Filter layers need scroll-invariant bounds.** When the filter-layer bbox
   is clipped to the viewport (as Vello does when strips are viewport-bounded),
   canonical parity fails: 14,227 / 47,997 / 46,371 differing pixels at
   1x/1.5x/2x. Vello applies filters in pixmap-local space
   (`vello_common::filter::FilterLayerPlacement::new`), so a bbox that moves
   with scroll changes the kernel phase. Recording the layer with document
   bounds fixes parity (0 px). This is a concrete constraint for the production
   recorder: do not intersect filter/effect layer bounds with the viewport.
   Cost: the layer pixmap is bounded by the element's paint bbox, not the
   viewport; a filter on a document-sized element needs a budget/fallback.

4. **Filter-layer full-frame output changes more than one level.** Canonical vs
   legacy at nonzero scroll differs by up to 104/105/107 at 1x/1.5x/2x near
   viewport edges, because the legacy viewport-clipped layer loses offscreen
   blur contributions and uses a different kernel phase. The decision record's
   expectation of "sparse ≤1 level full-frame drift" holds for gradients
   (1 px, delta 1) but not for filters.

5. **Legacy baseline drift is coordinate-sensitive.** This harness reproduced
   the expected fractional-gradient drift at 1x (3 px, delta ≤1) but not glyph,
   image, or blur drift at its chosen coordinates (0 px). The product's known
   glyph drift is covered by the existing product fixture/evidence; the
   canonical guarantee does not depend on reproducing every legacy drift site.
   `tests/renderer_translation.rs` is kept to prove the vendored patch leaves
   the legacy path unchanged.

6. **Sub-tile scrolls are handled with a fixed overhead.** `Regions` can only
   crop at tile-aligned scene rows. Rendering a tile-aligned `viewport + 3` row
   band and copying the requested rows keeps allocation bounded and preserves
   exact parity; the copy is the only added cost. An upstream patch can fold
   this into `Regions` with a scratch tile or per-row mapping.

## Why current dependencies cannot support it

Source-level blocker in `vello_cpu 0.3.0` (registry paths):

- `src/render.rs:124` — `RasterizerSettings::offset: (u16, u16)`; only moves the
  scene down/right.
- `src/dispatch/single_threaded.rs:123` — the root viewport is hardcoded to
  `RectU16::new(0, 0, scene_width, scene_height)`.
- `src/fine/mod.rs:938-939` — paint is sampled at `target pixel + origin`.
- `src/coarse/bucketer.rs:235` — the root origin is `(0, 0)`; there is no
  signed scene origin.
- `src/region.rs:122` — `Regions::new` takes an unsigned offset and clips the
  scene to the target with `saturating_sub`.
- `anyrender_vello_cpu 0.18.0 src/scene.rs:60-62` — `finish()` calls
  `render()` (offset `(0, 0)`); there is no way to pass a scene origin.

So the current stack cannot rasterize a bounded cut-out of a canonical
document-space scene; every frame resamples the same document row at a
different target y. The prototype patch proves the missing mechanism.

## Recommended upstream change

1. Add `scene_origin: (i32, i32)` (or make `offset` signed) to
   `RasterizerSettings`; thread it through `FineRenderParams` and `Regions`.
   Scene coordinates stay absolute; target pixel `(x, y)` samples scene
   `(x + origin.x, y + origin.y)`.
2. Let `Regions` map target rows to scene rows, including sub-tile origins
   (scratch row or the `viewport + 3` aligned crop). Expose it from
   `anyrender_vello_cpu` as `finish_with_scene_origin`.
3. Emit document-space commands from `blitz_paint::paint_scene`: either extend
   `initial_x`/`initial_y` to `f64` or post-translate recorded commands by
   `scroll * scale` (fractional-capable). Culling can stay viewport-based.
4. Keep filter/effect layer bounds scroll-invariant; cap the layer pixmap and
   fall back above budget.
5. Detect non-solid propagated root/body canvas backgrounds and exclude them
   from reused rows (full-frame fallback or a separate per-frame background
   layer).
6. Cap canonical scenes at `u16::MAX` physical rows; chunk or fall back above
   that (32,768 CSS px at 2x).

## Acceptance status

- Exact same-document-row parity measured: yes, for all listed fixture classes
  except the inherently target-row viewport-attached non-solid background,
  which is accounted for as a required exclusion/fallback.
- Bounded memory/time and scene-height limits recorded: yes.
- No product behavior/config changed: yes; only `spike/canonical-origin/`.
- Concrete blocker and upstream patch/API: yes (above).
- Current unpatched dependencies support it: **no**. Product integration of the
  patched path is also unproven. `glisk-2hp.19.9` remains open.
