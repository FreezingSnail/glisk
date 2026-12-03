# Exact zlib RGB/RGBA full-frame transport

Bead: `glisk-2hp.19.8` · transport: `TerminalOwner::present_surface` ·
diagnostic: `tests/full_frame_bench.rs` · metrics:
`docs/evidence/full-frame-transport.metrics`

This record covers the production change that sends full viewport frames as
straight pixels instead of re-encoded PNG. Opaque frames use zlib RGB
(`f=24,o=z`); frames with any transparency use straight RGBA (`f=32,o=z`).
PNG remains the universal fallback for tmux, unverified terminals, handshake
rejection/timeout, encode failure, and cap overflow. Full-frame painting stays
the sole pixel oracle; no scroll strip is wired into the pager.

## What changed

| File | Change |
|---|---|
| `src/viewport.rs` | `paint_surface()` returns straight RGB or RGBA via the painter's own `try_take_rgb8(Alpha)` path; `SurfaceFrame::png()` encodes diagnostics/fallback. |
| `src/terminal.rs` | `SurfaceTransport` selection, `present_surface`, bounded validation, zlib level 1, PNG fallback, one-frame handshake, `FrameTransport` stats. |
| `src/main.rs` | Live draw path uses `paint_surface`; hidden `--surface-transport auto\|png\|zlib`; first-frame transport/byte metrics. |
| `tests/terminal_session.rs` | Byte-exact RGB/RGBA decode, rejection/timeout fallback, forced-PNG, invalid-surface and cap tests. |
| `tests/viewport.rs` | Surface pixels equal the decoded PNG oracle for opaque and transparent fixtures. |
| `tests/full_frame_bench.rs` | Paired encode/write/reply benchmark and disposable-Ghostty helper. |

No renderer pixels, layout, scroll-strip wiring, or tmux path changed.

## Selection and bounds

- zlib RGB/RGBA only for a direct terminal whose graphics probe succeeded and
  whose identity is verified Kitty, or Ghostty with the verified 1.4+
  frame-editing gate. tmux and all other terminals keep PNG.
- With `TERM_PROGRAM=ghostty` and a parsed `>=1.4` version the path is already
  verified, so no extra round trip is paid. Otherwise the first zlib full frame
  is sent with `q=0`; a negative, missing, or malformed owner reply disables
  zlib for the session, aborts the image, and repaints the same surface as PNG.
- Surfaces are validated before allocation: non-zero, `u16` dimensions, raster
  pixels inside 8,388,608, and exact `width × height × (3|4)` length.
- A compressed payload is only used when its base64 length fits the existing
  4 MiB `max_encoded_bytes`. Otherwise the PNG fallback is encoded and must fit
  `max_png_bytes`; both caps are tested.

## Pixel parity

- `surface_paint_is_pixel_identical_to_the_png_oracle`: decoded PNG and the
  straight RGB surface expand to identical RGBA for the opaque viewport.
- `transparent_surface_paint_matches_the_png_oracle`: a transparent fixture
  uses 4 channels and equals the PNG decode exactly.
- `zlib_rgb_surface_round_trips_exact_pixels` and
  `zlib_rgba_surface_round_trips_exact_pixels`: the emitted Kitty base64
  payload, inflated, equals the input plane byte for byte.
- `zlib_handshake_rejection_falls_back_to_png_with_same_pixels` and
  `forced_png_surface_round_trips_exact_pixels`: the PNG fallback decodes to the
  same RGB/RGBA plane.

## Paired benchmark

Command:

```sh
GLISK_BENCH_OUT=docs/evidence/full-frame-transport.metrics \
  cargo test --release --test full_frame_bench -- --ignored --nocapture \
  paired_full_frame_bench
```

The test paints `examples/decision-report.html` and `dist/long-report.html`
(320 sections) at 1280 × 784 CSS and 1×/2×. `encode` is zlib level 1 + base64 or
PNG + base64 on the same surface (12 runs, excludes rasterization). Headless
`write` is a 12-run PTY handoff. The `terminal` block is a disposable Ghostty
1.4.0 window receiving every frame with `q=0`; `write` and `reply` are 20 runs
after one discarded warmup.

| Case | Transport | Framed B | Encode ms | Write p50/p95 ms | Reply p50/p95 ms |
|---|---|---:|---:|---:|---:|
| decision 1× | zlib-rgb | 211,955 | 1.95 | 4.84 / 12.62 | 0.95 / 1.06 |
| decision 1× | png | 218,441 | 16.82 | 3.25 / 7.59 | 2.40 / 3.29 |
| decision 2× | zlib-rgb | 576,395 | 5.62 | 5.45 / 14.40 | 2.59 / 2.74 |
| decision 2× | png | 539,445 | 43.27 | 5.37 / 10.44 | 8.94 / 9.23 |
| long 1× | zlib-rgb | 173,702 | 2.53 | 2.55 / 3.92 | 0.73 / 0.87 |
| long 1× | png | 176,835 | 33.22 | 3.59 / 7.28 | 1.97 / 2.47 |
| long 2× | zlib-rgb | 484,992 | 4.80 | 5.26 / 11.25 | 2.23 / 2.41 |
| long 2× | png | 443,509 | 39.39 | 4.46 / 10.15 | 7.55 / 8.09 |

### ≤33 ms p95 assessment

Treating `write p95 + reply p95` as a conservative upper bound for the
terminal-facing part of one full frame:

| Case | zlib p95 total | PNG p95 total | ≤33 ms |
|---|---:|---:|---|
| decision 1× | 13.7 ms | 10.9 ms | yes |
| decision 2× | 17.1 ms | 19.7 ms | yes |
| long 1× | 4.8 ms | 9.8 ms | yes |
| long 2× | 13.7 ms | 18.2 ms | yes |

Encode is the dominant win: zlib is 3–8× faster than the PNG encode at the
same surface (5.0–5.6 ms vs 39–43 ms at 2×). Wire bytes are 7–12% larger than
PNG at 2× and about the same at 1×; the smaller CPU and faster terminal reply
dominate the hop.

## Limits of this evidence

- `write` and `reply` are real Ghostty 1.4.0 timings on one idle Apple Silicon
  host with 20 samples; they are not compositor presentation latency. No
  screenshot or pixel readback was available.
- Headless `write` is a drained PTY, not terminal decode. Use the terminal
  block for end-to-end comparisons.
- The disposable window uses the baseline 160 × 49 cell placement geometry for
  both scales; the question is transport, not placement.
- Kitty on Linux, tmux passthrough, SSH, older Ghostty, and non-Ghostty
  terminals were not re-measured. They keep the PNG path.
- The visual/color check requires a human observer. This environment has no
  screen capture or Kitty pixel readback (the host denies `screencapture`), so
  the check could not be completed. A disposable Ghostty 1.4.0 window was
  launched with the release pager forced to zlib
  (`target/visual-check/show.sh`: `glisk examples/decision-report.html
  --no-watch --once --surface-transport zlib`, with `TMUX`/`TMUX_PANE`
  unset). Its session log shows one `a=T,f=24,...,o=z` frame and the owned
  image deletion, proving the real terminal received the exact-pixel frame, but
  it is not a human observation of the rendered colors. Exact color values are
  covered by the pixel-parity tests above; the missing evidence is the human
  visual/color confirmation, and the bead stays open for it.
