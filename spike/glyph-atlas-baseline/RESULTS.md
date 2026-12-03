# Glyph atlas rendering baseline (`glisk-2hp.19.14`)

Date: 2026-12-02. Platform: macOS (darwin), release scratch build. Scope:
isolated `spike/glyph-atlas-baseline/` harness. The vendored `vello_cpu 0.3.0`
public API was read; **no product renderer, pager, config, generated artifact,
or test was modified**. Raw run output: `RESULTS.raw.txt`.

## Question

Is `atlas_cache(true)` a viable replacement for the current default direct glyph
path as a stable text baseline, and does it solve retained-row parity beyond
glyphs? The current default `render()` oracle stays untouched; no tolerance was
introduced.

## Method

- Fixture: the Glisk decision-report HTML used by the viewport/glyph tests
  (`220x140` CSS px, `16px monospace`, heading + link + 12 short lines). For
  each scale, Blitz records real glyph runs at `220*scale x 140*scale` physical
  px. The harness replays those runs onto a white background, once with
  `atlas_cache(false)` (default) and once with `atlas_cache(true)`.
- Scales: 1x, 1.5x, 2x. Physical scroll deltas: 4, 8, 12, 16, 20, 24, 40, 80 px,
  in both content directions (content moves down = scroll up, content moves up =
  scroll down).
- Parity: exact overlapping same-document-row comparison. A pixel differs if any
  RGBA channel differs. Reported cells are `differing pixels / max channel
  delta`. No tolerance.
- Modes: `default-direct` (unchanged oracle), `atlas-cold` (fresh `Resources`
  per frame, matching the current product painter lifecycle), `atlas-warm` (one
  persistent `Resources` across the frame pair, a possible follow-on change).
- Fonts/hinting: recorded monospace and a system sans face, with `hint(true)` and
  `hint(false)`.
- Non-text: three fractional circles from the 19.13 evidence, alone and mixed
  with glyphs. Atlas only affects glyph commands, so this isolates whether the
  atlas solves the whole retained-row problem.
- Cost: median/p95 of 15 release-mode renders; cold and warm `Resources`; a
  counting global allocator reports net/peak bytes. A vendored atlas page is
  `4096 x 4096 x 4 = 67,108,864 B`.

The harness has 6 permanent tests (`cargo test --release --offline`), including
default-settings parity, warm-atlas exactness, reversed run order, and the
remaining fractional-path drift.

## Results

### 1. Full-frame default vs atlas is a visible baseline change

Same content position, full replayed text frame:

| scale | pixels | channels | max delta | bbox |
|---|---:|---:|---:|---|
| 1x | 2,693 | 2,693 | 31 | `(0,2)-(208,139)` |
| 1.5x | 4,467 | 4,467 | 31 | `(0,4)-(311,209)` |
| 2x | 5,876 | 5,876 | 32 | `(0,5)-(415,279)` |

Offsets `-20` and `+20` produce 3,069/2,303, 4,930/4,379, and 6,709/5,783
pixels respectively. The differences are spread across glyph coverage, not a
sparse one-level flip: enabling atlas changes default text pixels substantially.
A switch therefore requires an explicit user decision and a new full-frame
oracle policy; it cannot be treated as a drop-in equivalence.

### 2. Atlas is translation-exact for glyphs; the default path is not

Same-document-row parity (differing pixels / max):

| scale | kind | default | atlas-cold | atlas-warm |
|---|---|---:|---:|---:|
| 1x | glyph-text | 3 / 5 px, max 1 | 0 | 0 |
| 1.5x | glyph-text | 0 | 0 | 0 |
| 2x | glyph-text | 0 | 0 | 0 |

The default drift is sparse and exactly one level (5 px total in this fixture at
1x, versus 8 for fractional paths). Atlas removes it; warm and cold agree for
unchanged run order. This confirms the 19.13 mechanism, but does not by itself
establish retained-row parity for a real scroll.

### 3. Cold atlas is order-sensitive; warm atlas is not

Reversed run order, same glyphs and coordinates (models a scroll where runs
enter/leave the recorded set):

| scale | atlas-cold | atlas-warm |
|---|---:|---:|
| 1x | 0 px | 0 px |
| 1.5x | 1 px, max 1 | 0 px |
| 2x | 2 px, max 1 | 0 px |

A cold atlas allocates slots in visit order; a changed visible run set can move
shared glyphs to different slots. Warm reuse keeps slots stable. Since
`Viewport::paint` constructs a new `VelloCpuScenePainter` (and thus new
`Resources`) every frame, **the product is currently cold**, not warm.

### 4. Atlas does not solve fractional-path parity

| scale | path class | default | atlas-cold | atlas-warm | direction/deltas |
|---|---|---|---|---|---|
| 1x | fractional-paths | 8 px max 1 | 8 px max 1 | 8 px max 1 | content-, 12/16/20/24/40/80 |
| 1.5x | fractional-paths | 6 px max 1 | 6 px max 1 | 6 px max 1 | content+, 12/16/20/24/40/80 |
| 2x | fractional-paths | 3 px max 1 | 3 px max 1 | 3 px max 1 | content-, 24/40/80 |

Mixed glyph+path scenes keep the path drift with atlas enabled:

| scale | mixed atlas-warm | worst direction |
|---|---:|---|
| 1x | 8 px, max 1 | content- |
| 1.5x | 6 px, max 1 | content+ |
| 2x | 3 px, max 1 | content- |

Glyph atlas is therefore a partial fix for text only. Retained-row reuse still
requires stable path coverage (document-space/canonical sampling) or an
eligibility fallback for fractional paths.

### 5. Hinting and fonts

At delta 20 both directions, default vs warm-atlas retained pixels:

| scale | font | hint | default down/up | atlas-warm down/up | full-frame default-vs-atlas px/ch/max |
|---|---|---|---:|---:|---:|
| 1x | recorded | true | 1 / 1 | 0 / 0 | 2,693 / 2,693 / 31 |
| 1x | recorded | false | 0 / 0 | 0 / 0 | 3,289 / 3,289 / 31 |
| 1x | sans | true | 0 / 0 | 0 / 0 | 2,898 / 2,898 / 31 |
| 1x | sans | false | 0 / 0 | 0 / 0 | 3,149 / 3,149 / 31 |
| 2x | recorded | true | 0 / 0 | 0 / 0 | 5,876 / 5,876 / 32 |
| 2x | sans | true | 1 / 0 | 0 / 0 | 5,881 / 5,881 / 39 |

Atlas removes the sparse default drift for both hint modes and both faces.
Full-frame atlas-vs-default deltas are larger than the retained-row drift in
every case; visual acceptance is a separate decision from parity.

### 6. Cost

Release mode, glyph fixture, 15 renders:

| scale | mode | median ms | p95 ms | extra memory |
|---|---|---:|---:|---:|
| 1x | default | 0.164 | 0.184 | baseline |
| 1x | atlas-cold | 5.719 | 5.867 | +64.2 MiB / 1 page |
| 1x | atlas-warm | 0.058 | 0.067 | 0 per warm frame |
| 1.5x | default | 0.195 | 0.207 | baseline |
| 1.5x | atlas-cold | 5.707 | 6.082 | +64.2 MiB / 1 page |
| 1.5x | atlas-warm | 0.092 | 0.094 | 0 per warm frame |
| 2x | default | 0.226 | 0.240 | baseline |
| 2x | atlas-cold | 6.052 | 6.409 | +64.2 MiB / 1 page |
| 2x | atlas-warm | 0.125 | 0.128 | 0 per warm frame |

The first atlas frame zeroes a 64 MiB page: about 25-35x the default frame cost
in this small fixture. Warm reuse is 1.8-2.8x faster than default and allocates
nothing per frame. This cost profile only pays off if `Resources` (or the
painter) is persistent across frames. Flipping the per-run flag in the current
per-frame-painter design would pay the 64 MiB and cold penalty on every frame
and still leave fractional-path drift.

## Conclusion

**Do not change the default oracle or enable atlas by default as part of this
bead.** Data-backed recommendation:

1. **Atlas is not a complete retained-row fix.** It makes glyph rows exact under
   integer translation (warm or cold, unchanged run order) and removes the
   sparse one-level default drift, but fractional paths still drift at every
   scale. A mixed scene remains non-exact.
2. **Atlas alone is not enough even for text in the current architecture.**
   The product builds a new painter/`Resources` per paint, so it would use the
   cold-then-discard atlas path: +64.2 MiB and 5.7-6.1 ms per frame here, with
   slot-order sensitivity under changed run sets. Exact retained text needs a
   persistent painter/resource cache.
3. **Atlas changes the visual baseline.** Full-frame default-vs-atlas deltas are
   2,693-6,709 pixels with max channel delta 31-39. Making atlas the default
   requires explicit user approval and a new oracle/visual baseline, not a test
   tolerance.

Recommended follow-ons, in order:

- **A (decision bead):** user decides whether the atlas visual baseline is
  acceptable. If not, keep the default oracle and stop here.
- **B (only if A approves):** prototype persistent `VelloCpuScenePainter`/
  `Resources` lifetime for the viewport so warm atlas slots and timings are
  available; then re-measure exact parity and memory in the product path.
- **C (only if A approves):** extend/validate canonical document-coordinate
  sampling for fractional paths, or keep those documents on the full-frame
  fallback. Atlas alone cannot replace this.

The bead should stay open and the baseline change must remain an explicit user
decision. No commit or push was made.

## Reproduction

```sh
cd spike/glyph-atlas-baseline
cargo run --release --offline
cargo test --release --offline
```

`RESULTS.raw.txt` is the complete output of the run, including per-delta parity
cells and sample locations; `RESULTS.stderr.txt` holds build/run diagnostics.
