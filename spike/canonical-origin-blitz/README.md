# Canonical-origin sampling through Blitz paint (glisk-2hp.19.10)

Scratch feasibility harness for the `glisk-2hp.19.9` follow-on. It answers one
question: does the signed scene-origin mechanism still make the **same
document row byte-identical across scroll positions** when the scene is produced
by the real `blitz_paint::paint_scene` pipeline instead of hand-built Vello
fixtures?

This directory is isolated. It does not modify product code, root Cargo
configuration, the renderer oracle, the pager, or `spike/canonical-origin/`.

## Layout

- `src/main.rs` — Blitz fixtures, canonical/legacy render paths, parity and
  cost measurements, conservative eligibility detector, permanent unit tests.
- `vendor/vello_cpu/` — copy of the 19.9 patched `vello_cpu 0.3.0` (signed
  scene offset). See `vendor/vello_cpu/PATCH.md`.
- `vendor/anyrender_vello_cpu/` — `anyrender_vello_cpu 0.18.0` with a spike-only
  `with_scene_size` constructor and `finish_with_scene_origin`. `finish()` is
  unchanged.
- `RESULTS.md` — findings, tables, API/plumbing, next beads.
- `RESULTS.no-filters.raw.txt` / `RESULTS.filters.raw.txt` — raw matrix runs.

## Run

```sh
cd spike/canonical-origin-blitz
cargo run --release --offline
cargo run --release --offline --features vello-filters
cargo test --release --offline
cargo test --release --offline --features vello-filters
```

The binary exits 0 when every class is either proven safe under the conservative
rule or routed to the full-paint fallback. It exits non-zero if a class has no
safe path and no fallback reason.

## Method

For each class, scale, and scroll position the harness:

1. builds a real Blitz document (HTML + inline CSS, data-URI raster image, system
   fonts) with a 340 CSS px document and a 192x160 physical viewport;
2. renders the current product path (`VelloCpuScenePainter::new` +
   `blitz_paint::paint_scene` + `finish`);
3. records the same scene into `anyrender::Scene`, post-translates every
   command by `scroll * scale`, and rasterizes a viewport crop through the
   patched `finish_with_scene_origin` at a tile-aligned scene origin plus a row
   copy;
4. compares overlapping document rows across scroll positions and compares the
   canonical full frame against the unchanged legacy frame;
5. runs the conservative eligibility detector against existing resolved-style
   metadata and computes the minimum edge seal that makes retained interior rows
   exact.

Scroll positions are `[0, 13, 37, 61, 97]` physical px. Only `0` is
tile-aligned; the rest exercise the current prototype's `viewport + 3` band and
row-copy path.
