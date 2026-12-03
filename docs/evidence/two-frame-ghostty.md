# Two-frame scrolling in direct Ghostty 1.4.0

Bead: `glisk-2hp.19.2` · diagnostic: `spike/frames/` · launcher:
`spike/frames/live.sh`

Recorded 2026-11-30 on macOS 26.6.2 (25G83), Apple Silicon. A disposable new
Ghostty instance (`open -na Ghostty --args -e ...`) was used; the user's tmux
server, panes, and settings were not touched. Terminal grid 177 x 55 cells.

```
$ ghostty +version
Ghostty 1.4.0
```

Ghostty 1.4.0 is the first non-Kitty terminal with the full animation
protocol, including frame composition (`a=c`) and relative placements:
<https://ghostty.org/docs/install/release-notes/1-4-0>.

## Command

```sh
cargo test --release --manifest-path spike/frames/Cargo.toml
spike/frames/live.sh
```

`live.sh` builds `spike/frames`, writes `target/diag/run.sh`, and opens a new
Ghostty window running:

```sh
script -qk target/diag/session.typescript \
  spike/frames/target/release/ghostty-frames target/diag/frames.log
```

Artifacts (regenerated, not committed):

| File | Meaning |
|---|---|
| `target/diag/frames.log` | every command, its control data, and exact reply bytes (escaped) |
| `target/diag/session.typescript` | raw two-way terminal I/O (`script -k` logs the replies as input) |
| `target/diag/exit-status` | child exit code (`0`) |

## What the diagnostic does

One image, id `4242`, 640 x 160 RGB, cut from a deterministic 640 x 1280
canvas of 8 px colour bands, 2 px black separators every 64 px, white left
rail, dark right rail, and a white centre column. One physical placement
(`p=1`, `c=173`, `r=12`, `C=1`) is created once by the bootstrap `a=T` and
never re-sent. The image has two frames: frame 1 (root) and frame 2, an
independent full copy created with `a=f,c=1,X=1`.

Each step composes the shifted viewport from the selected frame into the
other frame with `a=c` (`C=1` overwrite), patches only the newly exposed
16 px strip with `a=f,r=<dest>,x=0,y=...,s=640,v=16,X=1`, then makes that
frame current with `a=a,c=<dest>`. Directions alternate; the canvas offset
starts at 320 and ends at 320.

## Evidence

### Wire counts from `session.typescript`

| Command family | Count | Notes |
|---|---|---|
| `a=T` | 1 | bootstrap frame + the only placement |
| `a=T` continuation chunks | 99 | 307,200 B payload, 409,600 B base64, 100 chunks |
| `a=f` | 180 | 100 chunks for frame 2 + 8 patches x 10 chunks |
| `a=c` | 12 | 8 accepted shifts + 4 negative cases |
| `a=a,` | 10 | 2 selections before the loop + 8 in the loop |
| `a=d,d=I` | 1 | cleanup |

Placement commands after bootstrap: zero. The placement never moves or is
re-created, so every visible change is frame content/selection.

### Exact replies (from `frames.log`, also present in the typescript)

```
1 root+placement: reply="\e_Gi=4242,p=1;OK\e\\"
2 frame2 copy:    reply="\e_Gi=4242,r=2;OK\e\\"
5a same-frame overlap: "\e_Gi=4242;EINVAL: source and destination rectangles overlap\e\\"
5b missing source:     "\e_Gi=4242;ENOENT: source frame not found\e\\"
5c missing dest:       "\e_Gi=4242;ENOENT: destination frame not found\e\\"
5d missing image:      "\e_Gi=999999;ENOENT: image not found\e\\"
compose 2->1 up:       "\e_Gi=4242;OK\e\\"
patch frame 1 up:      "\e_Gi=4242,r=1;OK\e\\"
compose 1->2 up:       "\e_Gi=4242;OK\e\\"
patch frame 2 up:      "\e_Gi=4242,r=2;OK\e\\"
```

All eight compose/patch pairs returned `OK`; patch replies echoed the edited
frame number (`r=1` or `r=2`), confirming the resolved frame numbering.

### Frame selection is silent by design

`a=a,c=99` (missing frame) and `a=a,c=2` (valid) both produced **no reply**.
Ghostty 1.4.0 source confirms this: `controlAnimation` silently ignores
out-of-range frame numbers and returns an empty response on success
(`src/terminal/kitty/graphics_exec.zig`). Consequence for Glisk: do not wait
for an acknowledgement after selecting a frame, and do not use `a=a` to
validate a frame number. Use the `r=` echoed by `a=f` when learning an
assigned frame, and treat compose replies as the only frame-existence check.

### Recovery after rejected operations

The rejected same-frame overlapping copy and the three `ENOENT` cases left
the image intact: the next command was the first real `a=c` shift, which
returned `OK`, produced `r=1;OK` for its patch, and the run continued through
all eight steps and cleanup. No retransmission, deletion, or re-placement was
needed.

### Image verification

- **Observed on screen (user):** the striped image moved up and down
  alternately for all eight steps, one stable placement, no blanking or flicker
  noted between steps. This is the pixel evidence for this bead.
- **No screenshot:** the host denies display capture (`screencapture` returns
  "could not create image from display"; Screen Recording is not granted).
  There is no Kitty-protocol pixel readback, so the visual check is human
  observation, not a captured frame.
- **Offline oracle (simulator, not terminal evidence):** the diagnostic replays
  every compose+patch on an in-memory copy of the canvas and logs
  `simulator: frame N equals expected viewport ...: true` for all eight steps.
  `cargo test` pins the same transform and the rectangle bounds. This proves
  the frame math; it does not prove terminal pixels.
- **Source-only:** frame numbering (root = 1, next = count+1), silent
  `a=a`, and the error strings above were checked against Ghostty v1.4.0
  (`graphics_exec.zig`, `graphics_command.zig`, `graphics_animation.zig`).
  The real-session replies match those sources.

### Flicker

Writes target a non-displayed frame (`a=c` destination is the frame that is
not current), then the exposed strip (`a=f,r=<dest>`), then `a=a,c=<dest>`.
No `a=T`, placement replacement, or delete occurs between steps. The user
observed no flicker. A full-frame `a=T` retransmit is not a viable fallback:
Ghostty deletes the image and its placements at the start of a same-id `a=T`
load, which is the previously recorded direct-Ghostty gap
(`docs/evidence/direct-ghostty-flicker.md`).

## Supported setup and narrowest fallback

| Requirement | Result |
|---|---|
| Ghostty >= 1.4.0, direct (no tmux) | required for `a=c`; verified here on 1.4.0 |
| One placement, many frames | works; frame selection changes only pixels |
| `a=c` across frames, `C=1` overwrite | works, replies `OK` |
| `a=f,r=<frame>,X=1` partial strip | works, reply echoes `r=<frame>` |
| `a=a,c=<frame>` selection | works; no reply, invalid frame ignored |
| Same-frame overlapping `a=c` | rejected `EINVAL`, recoverable |
| Missing source/dest frame or image | `ENOENT`, recoverable |

No required operation failed, so no narrower alternative was needed. If a
future Ghostty regresses `a=c`, the narrowest viable fallback is to upload the
whole viewport as an `a=f` edit of the non-displayed frame (still one
placement, no `a=T`), or, on pre-1.4 terminals, keep the existing full-frame
`a=T` path. The per-step exposed-strip `a=f,r=` upload already works and is
the smallest upload this design needs.

## Files

| File | Change |
|---|---|
| `spike/frames/Cargo.toml` | new standalone diagnostic crate (std only) |
| `spike/frames/Cargo.lock` | lockfile for the dependency-free crate |
| `spike/frames/src/main.rs` | diagnostic, simulator oracle, unit tests |
| `spike/frames/live.sh` | build + disposable Ghostty launcher |
| `spike/frames/.gitignore` | ignores the crate's `target/` |
| `docs/evidence/two-frame-ghostty.md` | this evidence record |

## Verification commands

```sh
cargo test --release --manifest-path spike/frames/Cargo.toml   # 4 passed
spike/frames/live.sh                                          # exit 0
```
