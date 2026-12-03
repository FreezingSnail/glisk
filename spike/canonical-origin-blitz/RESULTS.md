# Results: canonical-origin sampling through Blitz paint (glisk-2hp.19.10)

Date: 2026-12-01. Platform: macOS (darwin), release build. Dependency copies:
`vendor/vello_cpu` is the 19.9 signed-offset patch; `vendor/anyrender_vello_cpu`
is 0.18.0 plus a spike-only scene/target-size split and
`finish_with_scene_origin`. Raw runs: `RESULTS.no-filters.raw.txt`,
`RESULTS.filters.raw.txt`.

## Method

Fixtures are real Blitz documents built from HTML + inline CSS:

- viewport 192x160 physical px; document 340 CSS px; scales 1x/1.5x/2x;
- scroll positions `[0, 13, 37, 61, 97]` physical px (only `0` is a multiple of
  the 4-row Vello tile);
- text uses macOS system fonts, images are an embedded 72x40 PNG loaded through
  a data-URI `NetProvider`, filters are exercised with the backend's `filters`
  feature;
- the canonical path records `blitz_paint::paint_scene` into `anyrender::Scene`,
  translates every recorded command by `scroll * scale`, and rasterizes a
  viewport crop with `finish_with_scene_origin((0, -aligned_scroll))`, then
  copies the requested rows out of a `viewport + 3` band;
- the legacy path is the unchanged product path
  (`VelloCpuScenePainter::new` + `paint_scene` + `finish`).

Two comparisons are reported:

- **same-row drift**: every target pixel that shows the same physical document
  row at two scroll positions. Exact parity requires 0.
- **cross-frame drift**: canonical full frame vs legacy full frame at the same
  scroll. Any nonzero pixel is a legacy visual change and therefore a fallback
  unless a new baseline is approved.

An **interior seal** column reports the smallest fixed number of rows next to
either framebuffer edge that must be re-rendered (not copied) before the
retained interior rows become byte-identical.

## Matrix summary (filters feature off, matching the product pin)

`--` means the class is style-gated to fallback; raw rows are still measured.

| class | 1x same-row / cross | 1.5x same-row / cross | 2x same-row / cross | verdict |
|---|---|---|---|---|
| fractional-gradient | 0 / 0 | 0 / 0 | 0 / 0 | fallback (style: gradient conservative) |
| text | 0 / 0 | 0 / 15 px (δ≤255), legacy drift 60 | 0 / 0 | safe only at `scroll % 4 == 0` |
| raster-image | 0 / 0 | 0 / 24 px (δ≤1), legacy drift 16 | 0 / 0 | safe only at `scroll % 4 == 0` |
| clipping | 0 / 0 | 0 / 173 px (δ≤1), legacy drift 72 | 0 / 0 | safe only at `scroll % 4 == 0` |
| box-shadow (12 px blur) | 2544 / 0, seal 4–8 | 3540 / 0, seal 8–16 | 0 / 0 | safe only at `scroll % 4 == 0` + seal |
| box-shadow (40 px blur) | 33520 / 0, seal 64 | 31560 / 0, seal 64 | 0 / 0 | fallback (shadow extent > budget) |
| css-filter | 0 / 0 (ignored) | 0 / 0 (ignored) | 0 / 0 (ignored) | fallback (style: filter) |
| root-background-solid | 0 / 0 | 0 / 0 | 0 / 0 | safe only at `scroll % 4 == 0` |
| root-background-gradient-doc | 0 / 0 | 0 / 0 | 0 / 0 | fallback (style: gradient conservative) |
| root-background-gradient-fixed | 180449 / 0 | 40030 / 0 | 0 / 0 | fallback (style: viewport background) |
| body-background-gradient-fixed | 180449 / 0 | 40030 / 0 | 0 / 0 | fallback (style: viewport background) |
| position-fixed | 150148 / 0 | 167703 / 0 | 146918 / 0 | fallback (style: fixed position) |

With `--features vello-filters`, the filter class becomes real:

| scale | legacy same-row drift | canonical same-row drift | canonical vs legacy full frame | detector |
|---|---:|---:|---:|---|
| 1x | 9880 px | 0 px | 14540 px, max delta 2 | `filter(div)` |
| 1.5x | 0 px | 0 px | 5072 px, max delta 2 | `filter(div)` |
| 2x | 0 px | 0 px | 0 px | `filter(div)` |

The product pins `anyrender_vello_cpu` without `filters`, so CSS filter effects
are currently recorded by Blitz but ignored by the painter. If the feature is
enabled, the canonical same-row result is exact but the legacy frame still
changes, so filters must stay in fallback.

## Tile-alignment gate

The current `vello_cpu` prototype can only crop at a 4-row-aligned scene origin.
The harness therefore renders a `viewport + 3` band and copies rows. That changes
which **target** row a document row lands on by `scroll % 4` when the scroll is
not tile-aligned. At fractional scale this is observable:

| scale | class | max cross diff, `scroll % 4 == 0` | max cross diff, `scroll % 4 != 0` |
|---|---|---:|---:|
| 1x | text / image / clipping / shadow / solid root | 0 | 0 |
| 1.5x | text | 0 | 15 px |
| 1.5x | raster-image | 0 | 18 px |
| 1.5x | clipping | 0 | 47 px |
| 1.5x | box-shadow / solid root | 0 | 0 |
| 2x | all probed classes | 0 | 0 |

At tile-aligned scrolls (`scroll % 4 == 0`), text, raster images, clipping,
solid/document root backgrounds, and gradients are byte-identical across scroll
positions and identical to the legacy full frame. This is the exact-safe subset.

## Culling/overflow probe (diagnostic)

An earlier text fixture used fixed-height boxes whose wrapped second line
overflowed the box. When the box moved offscreen, Blitz culled the element even
though its overflowing line still intersected the viewport. That produced
12,258 same-row differing pixels at 2x in both legacy and canonical paths. The
final text fixture uses single-line boxes so the matrix measures glyph
translation, not culling. This is a real residual risk: Blitz culls by box /
`scrollable_overflow` without including paint overflow or effect margins. A
canonical reuse path needs either an overflow-aware culling fix or a fallback
when paint overflow can reach the viewport.

## Cost and bounds

| scale | doc px | raster target | band overhead | scene row state | legacy paint median | canonical paint median | detector median |
|---|---:|---:|---:|---:|---:|---:|---:|
| 1x | 340 | 122880 B | 2304 B | 8160 B | 0.41 ms | 0.44 ms | 0.017 ms |
| 1.5x | 510 | 122880 B | 2304 B | 12288 B | 0.32 ms | 0.33 ms | 0.017 ms |
| 2x | 680 | 122880 B | 2304 B | 16320 B | 0.25 ms | 0.26 ms | 0.017 ms |

Peak process RSS on the tiny fixture was 28.5–29.0 MB (whole Blitz stack plus
document), not a per-frame raster measurement. The raster allocation is
`viewport * 4` bytes plus at most 3 rows for the tile-aligned band; there is no
document-height backing image. Bucketer row state is `O(scene_height / 4)`:
8–16 KB at 340–680 physical rows. The u16 scene height caps canonical documents
at 65,535 / 43,690 / 32,768 CSS px at 1x/1.5x/2x; taller documents need chunking
or fallback.

## Findings

1. **The real Blitz scene preserves canonical same-document-row parity.** At
   tile-aligned scrolls, every document-row class measured 0 differing pixels
   across scroll positions at 1x/1.5x/2x. Text, images, clipping, solid root
   backgrounds, and gradients also matched the unchanged legacy full frame.
   This validates the 19.9 mechanism through actual `blitz_paint` output.

2. **Sub-tile scene origins are not implementation-safe yet.** The current
   `Regions` crop requires a tile-aligned origin. The band-plus-copy workaround
   changes target-row sampling, and at 1.5x this changes legacy pixels for text
   (15 px), images (24 px), and clipping (173 px) when `scroll % 4 != 0`.
   Conservative rule: canonical adoption requires `scroll_phys % 4 == 0` until
   `Regions` maps target rows to arbitrary scene rows without moving the target
   row. At 1x/2x the tested fixture showed no difference, but that is not a
   proof for arbitrary fractional glyph/image positions.

3. **Viewport-attached non-solid backgrounds are target-row content.** Root and
   body `background-attachment: fixed` produced 180,449 / 40,030 same-row
   differences at 1x/1.5x, and `position: fixed` produced up to 167,703.
   Canonical and legacy full frames match at the same scroll (cross 0), but
   retained pixels cannot be reused. Existing resolved style
   (`background-attachment` + `background-image`, `position`) catches html,
   body, and fixed-position content reliably.

4. **Filters are document-anchored in Blitz but still change legacy output.**
   Unlike the 19.9 viewport-clipped prototype, Blitz records effect-layer bounds
   in element/document space, so canonical same-row drift is 0. With the backend
   `filters` feature enabled, the legacy full frame still changes by up to
   14,540 px (δ≤2) at 1x and 5,072 px at 1.5x. Nonzero => fallback. The product
   currently disables the feature, but the detector still routes `filter` /
   `backdrop-filter` to fallback.

5. **Box-shadow needs an edge seal, and large blur needs fallback.** Ordinary
   12 px blur needed an 8-row seal at 1x and 16 rows at 1.5x; 40 px blur needed
   64 rows. The resolved `box-shadow` string exposes all lengths; a conservative
   extent check (`max px length * scale > 32`) separated ordinary from large
   shadows. A production rule should use a typed effect-extent helper (offset +
   1.5×blur + spread) and fall back above a fixed row budget. Seal rows must be
   freshly rendered, never copied.

6. **Blitz culling can break row invariance for overflow.** An element whose box
   is outside the viewport but whose overflowing content paints inside is
   culled, so the same document row changes as the element crosses the edge.
   This is independent of canonical sampling and affects the legacy frame too.
   It needs an upstream culling/overflow fix or an eligibility fallback.

7. **Gradients measured exact but are not proven.** The actual Blitz fixture
   showed 0 same-row and 0 cross-frame drift at all scales. The 19.9 low-level
   fixture showed a 1-level drift for a fractional gradient under integer
   translation. Until gradient sampling is re-expressed in scene/device space
   (or a runtime device-space check exists), the conservative rule keeps
   gradients in fallback. Nothing in the resolved-style string proves integer
   device-space gradient endpoints.

8. **Resolved-style metadata is sufficient for the style gate, not for seal
   budgets.** `BaseDocument::resolved_style_value` cleanly reports
   `background-image` (`gradient`/`url`/`none`), `background-attachment`
   (`fixed`), `position` (`fixed`/`sticky`), `filter`, `backdrop-filter`,
   `mask-image`, and `box-shadow`. Walking ~30 nodes costs ~15–20 µs. It cannot
   directly report a safe paint-overflow or effect-extent margin; `box-shadow`
   parsing is heuristic. `is_animating` / pending-resource checks remain in the
   product path and should stay.

## Required upstream API/plumbing

### `vello_cpu`

- Add an explicit signed `scene_origin: (i32, i32)` to `RasterizerSettings`
  rather than overloading `offset`; keep the default `(0, 0)` legacy path
  byte-identical.
- Thread it through `FineRenderParams` and `Regions`; map target row `r` to
  scene row `r + scene_origin.y` for **arbitrary** integer origins, without
  requiring tile alignment and without changing the target row.
- Keep scene size separate from target size (`RenderContext` scene bounds vs
  `PixmapMut` crop), which this harness already needs.
- Keep filter/effect layer bounds in scene coordinates; do not intersect them
  with the target. A bounded layer-pixmap budget is still required.

### `anyrender_vello_cpu`

- Add `VelloCpuScenePainter::with_scene_size(scene_w, scene_h, target_w,
  target_h)` (or equivalent) so a document-space scene can be cropped.
- Add `finish_with_scene_origin(origin)`; leave `finish()` on the legacy path.
- Expose the chosen rasterizer settings so callers can request signed origins
  without vendoring the backend.

### `blitz_paint` / Blitz

- Emit document-space commands directly, or expose an f64
  `initial_x`/`initial_y` / post-translate hook. The harness post-translates
  every `RenderCommand` variant, which works because brush and glyph transforms
  are relative to the command transform. Note that the root background-color
  fill is already emitted at document coordinates; it must not be shifted twice.
- Fix culling to include paint overflow / effect margins, or expose a
  `paint_overflow_bbox` so an eligibility check can detect the case.
- Effect-layer bounds are already document-local in this build (good);
  keep them that way and add a layer-pixmap budget.
- Expose one aggregate paint-safety helper, for example
  `document.paint_safety(scale) -> { fallback_reasons, required_seal_rows,
  max_effect_extent }`, combining resolved backgrounds/position/filters/masks/
  shadows/overflow. This avoids re-parsing computed-style strings in Glisk.

## Conservative eligibility rule supported by this evidence

Use canonical reuse only when all hold:

1. No fallback-style hit: non-solid viewport-attached background (html/body or
   any element), `position: fixed`/`sticky`, `filter`/`backdrop-filter`,
   `mask-image`, gradient paint (until proven), animation/pending resources.
2. `scroll_phys % 4 == 0` with the current `Regions` (or an upstream arbitrary
   scene origin).
3. A freshly rendered seal band covers the framebuffer edges; seal size is
   `max(8, effect_extent * scale)` and is capped by a fixed row budget. Above
   the budget, fall back.
4. No known paint-overflow culling case (until upstream culling is fixed).

Under that rule, text, raster images, clipping, solid/document-anchored root
backgrounds, and small box-shadows are exact; filters, fixed/viewport
backgrounds, fixed/sticky content, gradients (conservatively), and large shadows
fall back to the existing full-frame paint.

## Status

`glisk-2hp.19.10` remains **OPEN**. The exact-safe subset is proven through
actual Blitz paint only for tile-aligned scrolls and non-effect content. No
exact-safe strategy is proven for filters, non-solid viewport-attached
backgrounds, gradients (device-space proof missing), unaligned scrolls at
fractional scale, large shadows, or paint-overflow culling. No product code,
root Cargo configuration, renderer oracle, or pager was changed. No commit or
push was made.
