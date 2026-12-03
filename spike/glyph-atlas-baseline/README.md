# Glyph atlas baseline spike (`glisk-2hp.19.14`)

Isolated scratch experiment comparing the current default Vello CPU direct glyph
path (`atlas_cache(false)`) with `atlas_cache(true)` for the Glisk text fixtures,
plus fractional non-text paths.

This directory does **not** modify the product renderer, pager, config, generated
artifacts, default oracle, or acceptance tests. There are no commits or pushes
from this work.

## Files

- `src/main.rs` — fixture recording, replay, exact diff/parity measurements,
  allocator accounting, timing, and 6 permanent tests.
- `RESULTS.md` — measured findings, tradeoffs, and the explicit approval gate.
- `RESULTS.raw.txt` — full output of the last release run.
- `RESULTS.stderr.txt` — build/run diagnostics (vendored crate warning only).

## Run

```sh
cd spike/glyph-atlas-baseline
cargo run --release --offline
cargo test --release --offline
```

The harness records the decision-report fixture through Blitz at 1x/1.5x/2x,
then replays the recorded glyph runs with atlas off/on. It measures:

- full-frame default-vs-atlas pixel/channel deltas, max, bbox, sample locations;
- exact overlapping same-document-row parity over both directions and the
  scroll deltas 4/8/12/16/20/24/40/80 physical px;
- default, cold-atlas, and warm/persistent-atlas modes;
- hinting on/off and monospace vs sans faces;
- fractional circles alone and mixed with glyphs;
- release timing and net/peak allocation for cold and warm atlas frames.

## Bottom line

Atlas makes glyph rows translation-exact and removes the sparse one-level default
drift, but it changes the full-frame visual baseline by thousands of pixels, costs
a 64 MiB page and ~5.7-6.1 ms per cold frame, remains slot-order sensitive when
resources are per-frame, and does not fix fractional-path drift. The product is
currently cold because it creates a new painter/resources per paint. Any switch
needs a persistent-resource follow-on, a stable path-coverage solution, and an
explicit user decision on the visual baseline. See `RESULTS.md`.
