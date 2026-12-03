# Release scroll baseline

Bead: `glisk-2hp.19.1` · diagnostic: `tests/scroll_baseline.rs` · evidence:
`docs/evidence/release/scroll-baseline.metrics`

This page records the repeatable measurement that later scroll-latency beads
compare against. It measures the **current full-PNG live path**: every wheel
report repaints and retransmits the whole viewport image in direct Ghostty frame
-editing mode. It is a diagnostic, not a product change and not a CI gate.

## Command

```sh
# Generate the same long fixture the harness uses (320 sections).
./scripts/make-long-report.sh dist/long-report.html 320

# Build and run the release binary behind an emulated Ghostty PTY.
GLISK_BASELINE_OUT=docs/evidence/release/scroll-baseline.metrics \
  cargo test --release --test scroll_baseline -- --ignored --nocapture
```

`GLISK_BASELINE_BIN=/path/to/glisk` measures another release binary.
The test is `#[ignore]` so ordinary `cargo test` never pays for it or enforces a
wall-clock threshold. It prints the same report it writes.

## What is driven

| Item | Value |
|---|---|
| Binary | `target/release/glisk`, real CLI entry point |
| Profile | `release` (`strip`, thin LTO, one codegen unit) |
| Terminal mode | direct Kitty placement, direct Ghostty frame editing |
| Terminal hints | `TERM=xterm-ghostty`, `TERM_PROGRAM=ghostty`, `TERM_PROGRAM_VERSION=1.4.0` |
| Probe replies | Kitty `a=q` graphics OK plus `CSI 16t` cell size |
| Watch | off (`--no-watch`) |
| Animation | paused (`--pause-animation`) |
| Fixtures | `examples/decision-report.html` (378 nodes); `dist/long-report.html`, 320 sections, 5,156 nodes, 165,017 bytes |
| Wheel report | SGR `\x1b[<65;2;2M`, one 40 CSS-px step |
| Isolated workload | 24 reports per round, 3 measured rounds, one discarded warm-up session |
| Burst workload | 120 reports at 8.333 ms intervals (about one second), 3 measured rounds |
| Geometry | 1280 × 784 CSS at 1× and 2×; 424 × 784 CSS narrow at 2× |

Grid and cell values are recorded per scenario. CSS width follows the terminal
grid (`cols × 8`), so the narrow case uses 53 columns (424 CSS px), the closest
whole-cell grid to the 420 px fixture viewport.

## Reading the report

The report is flat `key=value` evidence. Each scenario carries:

- `rounds`, `frame_editing`, `document_nodes`, `grid`, `css_width/height`
- `latency_ms` with sample count, p50/p95/min/max; `latency_run_p50_ms` and
  `latency_run_p95_ms` expose round-to-round spread
- `bytes_per_frame` (graphics + chunk headers + status row), `graphics_bytes`,
  `chunks_per_frame`, and `graphics_to_status_ms`
- `status_percent_final`, `final_scroll_y`, `max_scroll_y`,
  `expected_scroll_y`, and `displacement_ok`
- the app's own metrics path, including `surface_transport`,
  `surface_transport_first_frame`, `surface_bytes_first_frame`,
  `encoded_bytes_first_frame`, `frame_editing`, and the final reader position

The burst scenario adds `events`, `frames_per_run`, `event_to_final_frame_ms`,
`frame_interval_ms`, and `bytes_per_completed_frame`.

Source revision, dirty-file list, binary path/profile/size/SHA-256, version,
fixture sizes/SHA-256, and the exact workload are at the top of the report.

## Baseline on `glisk-2hp.19.1`

Measured 2026-12-01 on macOS 26.6.2, Apple M3 Pro, from a clean worktree at
`57ac5d6` plus this measurement instrumentation. The active incremental-viewport
work was deliberately absent so the baseline describes the committed full-PNG
path. Re-run after that work lands so comparisons share one tree. Three measured
rounds; latency is received wheel report → final status-row bytes observed by
the PTY.

| Scenario | Latency p50/p95 ms | Bytes/frame p50 | Round p50s ms |
|---|---:|---:|---|
| decision 1280×784, 1× | 15.8 / 22.0 | 146,100 | 15.7, 15.8, 15.9 |
| decision 1280×784, 2× | 42.4 / 54.1 | 362,486 | 41.5, 42.1, 42.4 |
| decision 424×784, 2× | 28.9 / 31.0 | 285,800 | 28.7, 28.8, 29.4 |
| long 1280×784, 1× | 19.0 / 21.1 | 174,590 | 19.3, 18.4, 19.4 |
| long 1280×784, 2× | 47.2 / 57.6 | 444,185 | 49.2, 46.9, 45.8 |
| long burst 1280×784, 2× | 120 events, 23 frames/run | 443,848 mean | final frame 75.2–86.9 ms after last event |

Scroll displacement matched `events × 40` CSS px in every round: 960 px for the
isolated runs and 4,800 px for the burst, well below the long-report maximum
(~70,900 px). The rounded status percentage agreed (84% decision wide, 50%
decision narrow, 1% long).

Round p50s stay within about 1–3 ms of each other. Burst `event_to_final` is
noisier because it depends on where the final report lands inside a frame, so
compare it as a range across runs.

## Timer limits

The timer starts immediately before writing the SGR wheel report and ends when
the capture thread reads the status-row terminator for the resulting frame. It
therefore includes input delivery through the PTY, pager scheduling, parsing,
layout, rasterization, PNG encoding, and the complete Kitty write (every chunk
header and payload). `graphics_to_status_ms` splits the last part: first
graphics byte observed → status-row terminator.

It does **not** observe what a real terminal does with those bytes: Ghostty's
Kitty decode, placement, Metal composition, compositor presentation, display
scanout, or vsync. Nor does it include screen-capture latency. Read the PTY
number as "bytes are handed to the terminal", not "the user saw new pixels".

The capture thread polls the PTY every 1 ms and timestamps on read, so samples
carry about 1 ms of quantization plus scheduler noise. That is small against
15–50 ms frames but explains occasional p95 outliers; use the round p50 list to
separate a real regression from a one-off stall.

Real Ghostty presentation was measured separately for the release record in
`docs/release.md` (live Ghostty frame writes, metrics in
`docs/evidence/release/ghostty-live-*.metrics`). End-to-end compositor latency
requires external screen capture and is not claimed here. `frame_editing=true`
in the report is the evidence that the harness exercised direct frame edits,
not repeated full uploads.

## Capture overhead

The capture path is incremental: it scans each read once, counts chunk markers,
keeps only a bounded status-text tail, and drops consumed bytes. It does not
decode PNGs, write frame dumps, or retain the whole stream. Frame boundaries are
the status-row write that the pager already emits after every paint, so no
instrumentation is added to the hot paint path.

## Transport

The harness publishes `TERM_PROGRAM=ghostty` and a 1.4.0 version, so
`glisk-2hp.19.8` selects zlib RGB full frames for this scenario. To compare
against the PNG path, pass `--surface-transport png` to the measured binary
(through `GLISK_BASELINE_BIN`, or extend the harness arguments) and compare
`scenario.*` `surface_transport_first_frame` values. Paired encode/write/reply
measurements live in `docs/evidence/full-frame-transport.md`; this page stays
the input-to-PTY end-to-end number.

## Comparing a later bead

Run the same command on the same machine, ideally with a warm fixture cache and
no other load. Compare per-scenario `latency_run_p50_ms` and `bytes_per_frame`;
the command itself asserts scroll displacement on every round. A change is
credible when the run p50s move together in the expected direction and the
payload change matches the intended wire-format change. Keep wall-clock gates
out of ordinary tests.
