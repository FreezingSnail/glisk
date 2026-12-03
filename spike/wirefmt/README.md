# wirefmt — scratch wire-format diagnostic

Bead: `glisk-2hp.19.3`. This crate is a diagnostic only. It is not wired into
the pager and does not change the production transport.

It paints the decision and long fixtures through the production
`src/document.rs` ingestion and `src/viewport.rs` paint path (`#[path]`
includes), then compares Kitty wire formats on the same pixels:

| Name | Kitty control |
|---|---|
| `png-current` | `f=100`, png crate Balanced (production) |
| `png-fast` | `f=100`, png crate Fast |
| `raw-rgb` | `f=24`, opaque only |
| `raw-rgba` | `f=32`, straight alpha |
| `zlib-rgb-l1/l6` | `f=24,o=z` |
| `zlib-rgba-l1/l6` | `f=32,o=z` |

It records raw bytes, base64 bytes, chunk counts, framed bytes, the existing
4 MiB encoded/PNG caps, client CPU, and exact decoded pixel parity. A
high-entropy fixture and a transparent RGBA fixture exercise the limits and the
premultiplied-to-straight alpha conversion.

## Headless

```sh
cargo test --release --offline --manifest-path spike/wirefmt/Cargo.toml \
  -- --ignored --nocapture
cargo run --release --offline --manifest-path spike/wirefmt/Cargo.toml -- bench
```

Artifacts and metrics are written under `target/wirefmt/`.

## Disposable Ghostty

```sh
spike/wirefmt/live.sh
```

This opens a new Ghostty window (the user's existing windows are untouched).
When the helper exits, read `target/wirefmt/terminal.log` and
`target/wirefmt/terminal.metrics`. The log records exact replies, `t=s`
shared-memory creation, whether Ghostty unlinked the object, and cleanup.
