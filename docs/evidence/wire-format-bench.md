# Wire-format benchmark: PNG, compressed raw pixels, and local shared memory

Bead: `glisk-2hp.19.3` · diagnostic: `spike/wirefmt/` · metrics:
`docs/evidence/wire-format-bench.metrics`

Recorded 2026-12-01 on macOS 26.6.2 (25G83), Apple M3 Pro (arm64), from the
dirty worktree at `57ac5d6` that already contained the active incremental
viewport work. This is diagnostic evidence only: no production transport,
paint, or default changed.

Ghostty:

```
$ ghostty +version
Ghostty 1.4.0
```

## Commands

```sh
cargo test --release --offline --manifest-path spike/wirefmt/Cargo.toml \
  -- --ignored --nocapture          # 1 passed
cargo run --release --offline --manifest-path spike/wirefmt/Cargo.toml -- bench
spike/wirefmt/live.sh               # disposable Ghostty; exit 0
```

`live.sh` opens a new Ghostty instance with `wirefmt terminal` as its
foreground process, then exits immediately. The helper writes
`target/wirefmt/terminal.exit` (`0`). The exact log is preserved at
`docs/evidence/wire-format-bench-terminal.log`. The user's existing Ghostty windows,
tmux server, and settings were not touched.

## Fixtures and geometry

The diagnostic includes the production `src/document.rs` ingestion and
`src/viewport.rs` paint code by `#[path]`, so it measures the same document,
layout, and raster path as the pager. It does not modify either file.

| Item | Value |
|---|---|
| Full raster | 2560 × 1568 physical (1280 × 784 CSS at 2×) |
| Grid | 160 cols × 49 content rows (one status row reserved) |
| Full scroll | 960 CSS px |
| Strip | 40 CSS px = 80 physical rows, 2560 × 80, `dest_y=1488` |
| Fixtures | `examples/decision-report.html`; `dist/long-report.html` (320 sections) |
| High entropy | seeded xorshift64; 1280 × 784 opaque and 1280 × 40 |
| Transparent | 640 × 160 premultiplied partial-alpha Pixmap; plus `fixtures/transparent-alpha.html` (640 × 160 at 1×, 100,752 transparent pixels) |

The release baseline (`docs/scroll-baseline.md`) reports decision-wide-2x p50
42.4 ms / 362,486 B per frame and long-wide-2x p50 47.2 ms / 444,185 B. Those
p50s span 24 scroll positions; this experiment paints the settled 960 CSS px
position (251,600 B decision, 321,221 B long). The baseline remains the
input-to-PTY reference; the numbers below are encode CPU and terminal replies.

## Formats and framing

| Label | Kitty control |
|---|---|
| `png-current` | `f=100`, png crate Balanced (production) |
| `png-fast` | `f=100`, png crate Fast (fdeflate) |
| `raw-rgb` | `f=24` |
| `raw-rgba` | `f=32`, straight (un-premultiplied) alpha |
| `zlib-rgb-l1/l6` | `f=24,o=z`, zlib level 1/6 |
| `zlib-rgba-l1/l6` | `f=32,o=z`, zlib level 1/6 |

Framing mirrors `src/terminal.rs::present`: 4000-byte base64 chunks, one
`m=`/control header per chunk, `ST` per chunk, and the full-frame
`ESC 7`/`CSI H`/`ESC 8` wrapper. Strip patches use the proposed
`a=f,r=1,X=1,x=0,y=1488` form (not wired in production).

## Bytes and caps

`base64` is the encoded payload length; `framed` includes chunk headers, ST
bytes, and the cursor wrapper. The existing caps are 4 MiB encoded and 4 MiB
PNG; `fits` is evaluated against the 4 MiB encoded base64 length.

### Decision 2× full frame

| Format | raw B | base64 B | chunks | framed B | fits |
|---|---:|---:|---:|---:|---|
| png-current | 251,600 | 335,468 | 84 | 336,260 | yes |
| png-fast | 367,561 | 490,084 | 123 | 491,227 | yes |
| raw-rgb | 12,042,240 | 16,056,320 | 4,015 | 16,092,504 | **no** |
| raw-rgba | 16,056,320 | 21,408,428 | 5,353 | 21,456,654 | **no** |
| zlib-rgb-l1 | 295,189 | 393,588 | 99 | 394,532 | yes |
| zlib-rgb-l6 | 193,489 | 257,988 | 65 | 258,633 | yes |
| zlib-rgba-l1 | 339,685 | 452,916 | 114 | 453,995 | yes |
| zlib-rgba-l6 | 204,694 | 272,928 | 69 | 273,609 | yes |

### Decision 2× 40 CSS px strip

| Format | raw B | base64 B | chunks | framed B | fits |
|---|---:|---:|---:|---:|---|
| png-current | 50,516 | 67,356 | 17 | 67,613 | yes |
| png-fast | 74,815 | 99,756 | 25 | 100,117 | yes |
| raw-rgb | 614,400 | 819,200 | 205 | 821,912 | yes |
| raw-rgba | 819,200 | 1,092,268 | 274 | 1,095,877 | yes |
| zlib-rgb-l1 | 51,260 | 68,348 | 18 | 68,633 | yes |
| zlib-rgb-l6 | 36,305 | 48,408 | 13 | 48,635 | yes |
| zlib-rgba-l1 | 54,884 | 73,180 | 19 | 73,478 | yes |
| zlib-rgba-l6 | 37,560 | 50,080 | 13 | 50,307 | yes |

Long 2× full/strip and the high-entropy cases are in the metrics file. Key
limits facts:

- Raw RGB/RGBA full frames at 2× are **impossible under the current 4 MiB
  encoded cap** (16.1/21.4 MB base64). Raw strips fit, but a raw RGBA strip is
  1.10 MB framed versus 68 KB for PNG current or 73 KB for zlib RGBA l1.
- Base64 alone expands raw full RGB to 16.1 MB and RGBA to 21.4 MB; the
  terminal's own decoded-image limit is not the binding constraint here, the
  pager's encoded budget is.
- High entropy 1280×784: png-current 3,011,882 B, raw-rgb 3,010,560 B,
  zlib-rgb-l1 3,013,279 B (all fit by ~175 KB); raw-rgba 5,352,108 B and
  zlib-rgba-l1 4,589,284 B do not fit. High entropy 1280×40: raw-rgb
  204,800 B and zlib-rgb-l1 205,008 B are effectively the same as PNG.
- The largest observed accepted in-band full frame was the 21.5 MB framed raw
  RGBA; it was accepted by Ghostty but exceeds the product's 4 MiB budget, so
  this is a terminal fact, not a transport recommendation.

## Client CPU time

Median of 5 full / 9 strip runs per variant on the same pixels. `encode` is the
compression/PNG encode only; `pipeline` adds the straight-alpha extraction
(where applicable) and base64. For strips the source is already straight RGBA,
so the alpha extraction column is zero. These are client CPU times, not
input-to-PTY and not terminal presentation.

### Decision 2× full frame

| Format | encode ms | pipeline ms |
|---|---:|---:|
| png-current | 35.26 (direct 34.45) | 40.06 |
| png-fast | 5.14 | 12.27 |
| raw-rgb | 0 (alpha 2.32) | 6.11 |
| raw-rgba | 0 (alpha 2.00) | 6.80 |
| zlib-rgb-l1 | 4.16 | 10.12 |
| zlib-rgb-l6 | 24.28 | — |
| zlib-rgba-l1 | 4.31 | 10.85 |
| zlib-rgba-l6 | 27.42 | — |

### Decision 2× 40 CSS px strip

| Format | encode ms | pipeline ms |
|---|---:|---:|
| png-current | 3.55 | 3.80 |
| png-fast | 0.34 | 0.60 |
| raw-rgb | 0 | 0.20 |
| raw-rgba | 0 | 0.25 |
| zlib-rgb-l1 | 0.46 | 1.09 |
| zlib-rgb-l6 | 2.56 | — |
| zlib-rgba-l1 | 0.51 | 1.03 |
| zlib-rgba-l6 | 3.25 | — |

Long 2× full: png-current 39.61 encode / 44.35 pipeline; png-fast 5.53 / 12.29;
zlib-rgb-l1 4.73 / 10.99; zlib-rgba-l1 5.01 / 12.13. Long strip:
png-current 0.94 / 1.18; png-fast 0.24 / 0.48; zlib-rgb-l1 0.11 / 0.19;
zlib-rgba-l1 0.13 / 0.26.

High-entropy 1280×784 full: png-current 53.90 encode / 55.18 pipeline;
png-fast 5.81 / 7.08; raw-rgb 0 / 0.96; zlib-rgb-l1 9.61 / 19.72;
zlib-rgba-l1 13.16 / 27.35. High-entropy strip: png-current 2.44 / 2.50;
png-fast 0.24 / 0.30; raw-rgb 0 / 0.05; zlib-rgb-l1 0.47 / 1.00.

## Disposable Ghostty transfer evidence

The helper sends each payload with `q=0` and waits for the terminal's exact
reply. `reply` is first write → first APC reply; `write` is the write syscall
portion. This includes PTY transfer and Ghostty's decode/load, but not Metal
composition, display scanout, or screen-capture latency.

### Full decision 2× frame (`a=T`, unique id per repeat)

| Format | framed B | write ms (med) | reply ms (min/med) | reply |
|---|---:|---:|---:|---|
| png-current | 336,260 | 6.56 | 13.65 / 15.01 | `\e_Gi=6100;OK\e\\` |
| png-fast | 491,227 | 16.34 | 21.49 / 26.17 | `\e_Gi=6110;OK\e\\` |
| raw-rgb | 16,092,504 | 199.34 | 186.58 / 199.40 | `\e_Gi=6120;OK\e\\` |
| raw-rgba | 21,456,654 | 246.81 | 234.56 / 246.86 | `\e_Gi=6130;OK\e\\` |
| zlib-rgb-l1 | 394,532 | 3.40 | 4.96 / 5.37 | `\e_Gi=6140;OK\e\\` |
| zlib-rgba-l1 | 453,995 | 4.26 | 5.97 / 6.36 | `\e_Gi=6150;OK\e\\` |
| **t=s rgb** | 105 | 0.01 | 2.82 / 2.82 | `\e_Gi=6200;OK\e\\` |
| **t=s rgba** | 105 | 0.01 | 4.93 / 4.93 | `\e_Gi=6201;OK\e\\` |

### Decision 2× 40 CSS px strip (`a=f,r=1,X=1,x=0,y=1488`)

| Format | framed B | write ms (med) | reply ms (min/med) | reply |
|---|---:|---:|---:|---|
| png-current | 67,613 | 0.72 | 1.40 / 1.72 | `\e_Gi=7000,r=1;OK\e\\` |
| png-fast | 100,117 | 1.12 | 1.88 / 2.21 | `\e_Gi=7000,r=1;OK\e\\` |
| raw-rgb | 821,912 | 6.66 | 6.56 / 6.75 | `\e_Gi=7000,r=1;OK\e\\` |
| raw-rgba | 1,095,877 | 9.19 | 6.00 / 9.24 | `\e_Gi=7000,r=1;OK\e\\` |
| zlib-rgb-l1 | 68,633 | 0.33 | 0.66 / 0.66 | `\e_Gi=7000,r=1;OK\e\\` |
| zlib-rgba-l1 | 73,478 | 0.46 | 0.67 / 0.78 | `\e_Gi=7000,r=1;OK\e\\` |
| **t=s rgb** | 105 | 0.00 | 0.14 / 0.14 | `\e_Gi=7000,r=1;OK\e\\` |

Every in-band case returned `OK`; every strip patch echoed `r=1`. The 2×2
raw and shared-memory probes returned `\e_Gi=900;OK\e\\` and
`\e_Gi=901;OK\e\\`.

### Shared memory ownership and cleanup

`t=s` is supported by this direct Ghostty 1.4.0 on macOS. The helper created
`/glisk-wirefmt-<pid>-<n>` with `O_CREAT|O_RDWR|O_EXCL`, sized it, wrote the
bytes through `mmap`, closed its fd, and sent the base64 name as the payload
(per Kitty's `t=s` rule). After each reply the helper reopened the name:

```
full-shm-rgb:   reply="\e_Gi=6200;OK\e\\"
                shm_after_reply=absent(No such file or directory (os error 2))
                cleanup=already-absent
full-shm-rgba:  reply="\e_Gi=6201;OK\e\\"
                shm_after_reply=absent(...)
                cleanup=already-absent
strip-shm-rgb:  reply="\e_Gi=7000,r=1;OK\e\\"
                shm_after_reply=absent(...)
                cleanup=already-absent
```

Ghostty unlinked the object after reading it, as the protocol requires. No
shared-memory object leaked. A `shm_unlink` after the fact returned ENOENT
(`already-absent`), which is the successful-cleanup path.

## Pixel parity

- `parity.decision_full=exact`, `parity.long_full=exact`: production PNG
  decode equals the straight RGBA from `Pixmap::take_rgba8(ImageAlphaType::Alpha)`.
- `parity.transparent_synthetic=exact`: a 640 × 160 premultiplied pixmap with
  varied alpha; PNG decode equals the exact straight-RGBA conversion.
- `transparent_html.alpha=present` (100,752 transparent pixels);
  `transparent_html.png_vs_rgba=exact` and
  `transparent_html.png_fast_vs_rgba=exact`.
- `parity.decision-strip_format=exact`, `parity.long-strip_format=exact`:
  fast-PNG re-encode/decode equals the strip's source pixels.
- Raw `f=32` is exactly `take_rgba8(Alpha)`; raw `f=24` is only emitted when
  `try_take_rgb8(Alpha)` returns `Pixels::Rgb8` (fully opaque). Transparent
  content correctly reports raw RGB ineligible.
- `parity.decision_strip_rows_vs_full=exact`. The long strip differs from a
  full paint at the same scroll by **1 pixel, 1 channel level**; this matches
  the known Vello translation drift and is not a format-parity failure. The
  strip's own decode/re-encode is exact.

## Recommendation

**Incremental path (40 CSS px strips): zlib-compressed raw RGB at level 1
(`f=24,o=z`) for opaque strips; zlib RGBA level 1 (`f=32,o=z`) when any
strip pixel is transparent; PNG current/fast as the portable fallback.**

Why:

- On the decision strip, zlib RGB l1 is 68,633 B framed vs 67,613 B for PNG
  current, encodes in 0.46 ms vs 3.55 ms, and the terminal replies in 0.66 ms
  vs 1.72 ms. On the long strip it is 11,097 B vs 6,365 B but encodes in
  0.11 ms vs 0.94 ms; the decision-strip terminal evidence shows 0.66 ms vs
  1.72 ms. The extra bytes are small and do not dominate the hop.
- PNG Fast alone is a partial win: 0.34 ms encode on the decision strip vs
  3.55 ms, but its framed payload is 100,117 B and its terminal reply is
  2.21 ms, worse than zlib l1 on both. It is a useful fallback where `o=z`
  is unavailable.
- Raw uncompressed stripes are not recommended: 821,912 B (RGB) / 1,095,877 B
  (RGBA) framed for a 40 CSS px strip, 6.6–9.2 ms terminal, and a wide or
  high-entropy strip can approach the 4 MiB encoded cap. Raw is only
  interesting on incompressible content, where it ties PNG and is not worth a
  separate path.

Bound the choice, do not trust it blindly:

1. Compress first, then reject the frame if the base64 payload exceeds the
   existing 4 MiB `MAX_ENCODED_BYTES` (and use a smaller strip-specific cap if
   desired). High-entropy 1280 × 784 RGB l1 already uses 4,017,708 B of the
   4,194,304 B budget; a 2× 2560 × 1568 high-entropy frame cannot fit.
2. Use `f=24` only when the strip is fully opaque; otherwise use `f=32`.
3. Probe `o=z` support with a tiny `a=q`/`a=T` and fall back to PNG current or
   Fast on failure. Keep the existing PNG path as the universal transport.

**Full-frame alternatives justify a separate change, but not this bead.**
Uncompressed raw full frames are excluded by the 4 MiB encoded budget at 2×.
Zlib RGB level 1 full frames are accepted and are both smaller in CPU and
faster at the terminal than the current PNG: decision 394,532 B framed,
4.16 ms encode, 5.37 ms terminal reply vs PNG current 336,260 B, 35.26 ms
encode, 15.01 ms reply; long 473,339 B, 4.73 ms, vs PNG 429,311 B, 39.61 ms.
That is a credible full-refresh win, but it needs the same capability probe,
alpha/format selection, encoded-size bound, and a decision about the
production default. It should be its own bead.

**Local shared memory (`t=s`) is a valid opt-in optimization, not the default.**
On this host it removes base64 and PTY framing entirely: 105 B of control for
a 12/16 MB full image, 2.82/4.93 ms terminal reply; 105 B for a strip,
0.14 ms. Ghostty owned and unlinked the objects correctly. It is local-only
(direct Ghostty, POSIX; not tmux/SSH/older terminals), and macOS App Sandbox
clients may need `<app-group>/<name>` names. Keep the in-band fallback; do not
make `t=s` the default transport.

## Limitations

- Real-terminal “reply” timing is not presentation latency. No screenshot or
  compositor timing was available; this is the same limitation as the prior
  Ghostty evidence. The host denies screen capture.
- The disposable window's grid varies between launches; the diagnostic sends
  the baseline's 160 × 49 placement geometry because the image is a viewport
  and the question is wire format, not placement. Ghostty accepted it.
- Only direct Ghostty 1.4.0 on macOS was exercised. Kitty on Linux, tmux, SSH,
  non-Ghostty terminals, and a sandboxed Ghostty were not.
- The headless paint uses the current dirty viewport/document code, so its
  absolute bytes are the settled 960 px position, not the baseline median over
  24 scroll positions. Compare format ratios within this record, and use
  `docs/scroll-baseline.md` for input-to-PTY.
- Timings are single-process medians on an idle machine; no wall-clock
  thresholds are asserted. High-entropy measurements are 1280 × 784, not the
  2× full size, to keep the diagnostic bounded; the cap conclusions are
  conservative because 2× is larger.

## Files

| File | Change |
|---|---|
| `spike/wirefmt/Cargo.toml`, `Cargo.lock` | standalone diagnostic crate |
| `spike/wirefmt/src/lib.rs` | render, encode, frame, measure, parity |
| `spike/wirefmt/src/terminal.rs` | disposable-Ghostty sender, replies, `t=s` ownership |
| `spike/wirefmt/src/main.rs` | `bench` / `terminal` CLI |
| `spike/wirefmt/live.sh` | build + disposable Ghostty launcher |
| `spike/wirefmt/fixtures/transparent-alpha.html` | rendered transparent fixture |
| `spike/wirefmt/README.md` | commands |
| `docs/evidence/wire-format-bench.metrics` | full flat evidence |
| `docs/evidence/wire-format-bench-terminal.log` | exact terminal log, replies, shm ownership |
| `docs/evidence/wire-format-bench.md` | this record |

No production file was changed by this bead. `src/`, root `Cargo.toml`,
root `Cargo.lock`, and `tests/` retain the pre-existing dirty work of other
beads; `git diff` for this bead is limited to the new `spike/wirefmt/` tree and
this evidence.
