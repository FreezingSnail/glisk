# Canonical-origin sampling spike (glisk-2hp.19.9)

Scratch feasibility harness for the `glisk-2hp.19.7` option O1: rasterize a
**document-coordinate** scene into a **viewport-sized** target while paint is
sampled at the absolute document coordinate, so the same document row has the
same bytes at every scroll position.

This directory is isolated. It does not change the product renderer, pager,
root Cargo configuration, or wire scroll strips.

## Layout

- `src/main.rs` — fixture matrix, parity/strip measurements, timing/memory
  report, permanent unit tests.
- `tests/renderer_translation.rs` — copy of the product's renderer-level
  evidence test, run against the vendored crate to prove the patch does not
  change the legacy paint path.
- `vendor/vello_cpu/` — upstream `vello_cpu 0.3.0` with a prototype signed
  scene offset. See `vendor/vello_cpu/PATCH.md`.
- `RESULTS.md` / `RESULTS.raw.txt` — measured evidence.

## Run

```sh
cd spike/canonical-origin
cargo run --release --offline
cargo test --release --offline
```

The binary exits non-zero if any required class fails exact same-document-row
parity. The glyph class loads a macOS system font; on platforms without one it
is reported as skipped and counted as a failure.

## Prototype summary

The target is rendered from a document-space scene:

- `RenderContext` scene height = document height in physical pixels.
- `RasterizerSettings::offset = (0, -aligned_scroll)` (signed).
- `Regions` maps target rows to absolute scene rows; the fine rasterizer's
  `sample = row_y + origin` therefore evaluates every document row at its
  absolute document coordinate.
- Sub-tile scroll positions use a tile-aligned intermediate of
  `viewport + 3` rows and copy the requested rows out (bounded fixed overhead).
- Filter layers are recorded with scroll-invariant (document) bounds; clipping
  their layer bbox to the viewport reintroduces drift because Vello filters in
  pixmap-local space.

## Result

Exact same-document-row parity (0 differing pixels) for fractional gradients,
glyph runs, raster images, blurred rounded rects, box shadows, filter layers,
clipping, and document/solid root backgrounds at 1x, 1.5x, and 2x, including
sub-tile scroll positions and strip renders.

Not achievable by row shifting: a **non-solid viewport-attached root
background**. It is target-row content and must force a full-frame fallback or
be composited as a separate per-frame background layer.

Current upstream dependencies cannot express the signed scene origin, so
`glisk-2hp.19.9` stays open. The concrete blocker, API, and patch are in
`RESULTS.md` and `vendor/vello_cpu/PATCH.md`.
