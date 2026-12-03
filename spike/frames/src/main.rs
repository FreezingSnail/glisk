//! Standalone Kitty graphics animation diagnostic for Ghostty 1.4+.
//!
//! Bead: glisk-2hp.19.2.
//!
//! Drives one image with a stable physical placement and two frames. It
//! exercises `a=c` frame composition, `a=f,r=` patching, and `a=a,c=` frame
//! selection, alternating scroll directions. Every command is written to a
//! log together with the terminal's exact reply bytes (or the absence of a
//! reply). Replies are read from the same tty, so the program puts the tty in
//! non-canonical mode with a short read timeout and restores it on exit.
//!
//! Usage: ghostty-frames <log-path>

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Image id used for the whole run.
const IMAGE_ID: u32 = 4242;
/// Source image width and height in pixels.
const W: usize = 640;
const H: usize = 160;
/// Tall synthetic canvas covered by the frame content.
const TALL: usize = 1280;
/// Pixels moved per scroll step.
const SHIFT: usize = 16;
/// Starting canvas row shown by both frames.
const START_OFFSET: usize = 320;
/// Placement height in terminal rows.
const FRAME_ROWS: usize = 12;

const PALETTE: [[u8; 3]; 10] = [
    [255, 0, 0],
    [255, 128, 0],
    [255, 255, 0],
    [0, 255, 0],
    [0, 255, 128],
    [0, 255, 255],
    [0, 128, 255],
    [0, 0, 255],
    [128, 0, 255],
    [255, 0, 255],
];

struct Log {
    file: std::fs::File,
    started: Instant,
}

impl Log {
    fn new(path: &str) -> Self {
        if let Some(parent) = std::path::Path::new(path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)
            .expect("open log");
        Self {
            file,
            started: Instant::now(),
        }
    }

    fn line(&mut self, text: &str) {
        let ms = self.started.elapsed().as_millis();
        let _ = writeln!(self.file, "[{ms:>6}ms] {text}");
        let _ = self.file.flush();
    }
}

fn stty(args: &[&str]) -> String {
    let output = Command::new("stty")
        .args(args)
        .stdin(Stdio::inherit())
        .stderr(Stdio::null())
        .output();
    match output {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Err(_) => String::new(),
    }
}

fn terminal_size() -> (usize, usize) {
    let raw = stty(&["size"]);
    let mut it = raw.split_whitespace();
    let rows = it.next().and_then(|v| v.parse().ok()).unwrap_or(24);
    let cols = it.next().and_then(|v| v.parse().ok()).unwrap_or(80);
    (rows, cols)
}

/// Visible-escape rendering so the log stays diffable and copyable.
fn visible(bytes: &[u8]) -> String {
    let mut out = String::new();
    for &b in bytes {
        match b {
            b'\x1b' => out.push_str("\\e"),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7e => out.push(b as char),
            b'\r' => out.push_str("\\r"),
            b'\n' => out.push_str("\\n"),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out
}

fn b64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let a = chunk[0] as u32;
        let b = chunk.get(1).copied().unwrap_or(0) as u32;
        let c = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (a << 16) | (b << 8) | c;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(n >> 6) as usize & 63] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[n as usize & 63] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn pixel(x: usize, y: usize) -> [u8; 3] {
    // Left/right rails stay at a fixed screen column after composition.
    if x < 20 {
        if y % 16 < 4 {
            return [0, 0, 0];
        }
        return [255, 255, 255];
    }
    if x >= W - 20 {
        return [64, 64, 64];
    }
    if x >= W / 2 && x < W / 2 + 3 {
        return [255, 255, 255];
    }
    // 2 px black separator every 64 px so vertical motion is obvious.
    if y % 64 < 2 {
        return [0, 0, 0];
    }
    PALETTE[(y / 8) % PALETTE.len()]
}

fn build_canvas() -> Vec<u8> {
    let mut data = Vec::with_capacity(W * TALL * 3);
    for y in 0..TALL {
        for x in 0..W {
            data.extend_from_slice(&pixel(x, y));
        }
    }
    data
}

/// Copy `H` rows of the canvas starting at `offset`, as RGB.
fn view(canvas: &[u8], offset: usize) -> &[u8] {
    &canvas[offset * W * 3..(offset + H) * W * 3]
}

/// Copy `rows` canvas rows starting at `offset`, as RGB.
fn strip(canvas: &[u8], offset: usize, rows: usize) -> &[u8] {
    &canvas[offset * W * 3..(offset + rows) * W * 3]
}

/// Sends one chunked graphics command.
///
/// `first` is the first chunk's control data (without `m=`). Continuation
/// chunks use `cont` (for example `a=f,`) plus `m=`.
fn send(
    out: &mut impl Write,
    log: &mut Log,
    label: &str,
    first: &str,
    cont: &str,
    data: &[u8],
) -> io::Result<()> {
    let encoded = b64(data);
    let total = encoded.len().div_ceil(4096);
    for (index, chunk) in encoded.as_bytes().chunks(4096).enumerate() {
        let more = usize::from(index + 1 < total);
        if index == 0 {
            write!(out, "\x1b_G{first},m={more};")?;
            log.line(&format!(
                "{label}: first chunk ctrl=\"{first},m={more}\" payload={}B encoded={}B chunks={total}",
                data.len(),
                encoded.len()
            ));
        } else {
            write!(out, "\x1b_G{cont}m={more};")?;
        }
        out.write_all(chunk)?;
        out.write_all(b"\x1b\\")?;
    }
    out.flush()
}

/// Sends a payload-free command (compose, select, delete).
fn send_cmd(
    out: &mut impl Write,
    log: &mut Log,
    label: &str,
    ctrl: &str,
) -> io::Result<()> {
    write!(out, "\x1b_G{ctrl}\x1b\\")?;
    out.flush()?;
    log.line(&format!("{label}: ctrl=\"{ctrl}\""));
    Ok(())
}

/// Reads terminal replies until `timeout` elapses in non-canonical mode.
fn drain(log: &mut Log, timeout: Duration) -> Vec<u8> {
    let mut stdin = io::stdin();
    let mut buf = [0u8; 4096];
    let mut acc = Vec::new();
    let start = Instant::now();
    loop {
        match stdin.read(&mut buf) {
            Ok(0) => {}
            Ok(n) => acc.extend_from_slice(&buf[..n]),
            Err(e) => {
                log.line(&format!("read error: {e}"));
                break;
            }
        }
        if start.elapsed() >= timeout {
            break;
        }
    }
    acc
}

/// Splits raw tty input into Kitty graphics replies (APC ... ST) and any
/// other bytes (ordinary keys typed into the diagnostic window).
fn split_replies(bytes: &[u8]) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut replies = Vec::new();
    let mut other = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'_') {
            if let Some(pos) = bytes[i + 2..]
                .windows(2)
                .position(|w| w == b"\x1b\\")
            {
                let end = i + 2 + pos + 2;
                replies.push(bytes[i..end].to_vec());
                i = end;
                continue;
            }
        }
        other.push(bytes[i]);
        i += 1;
    }
    (replies, other)
}

fn log_reply(log: &mut Log, label: &str, reply: &[u8], expected: &str) {
    let (replies, other) = split_replies(reply);
    if replies.is_empty() {
        log.line(&format!("{label}: reply=<none> expected=\"{expected}\""));
    } else {
        for (index, apc) in replies.iter().enumerate() {
            log.line(&format!(
                "{label}: reply[{}]=\"{}\" expected=\"{expected}\"",
                index,
                visible(apc)
            ));
        }
    }
    if !other.is_empty() {
        log.line(&format!(
            "{label}: other tty input (not a graphics reply)=\"{}\"",
            visible(&other)
        ));
    }
}

fn hex(rgb: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2])
}

fn other_frame(frame: u32) -> u32 {
    if frame == 1 { 2 } else { 1 }
}

/// Software copy of the terminal's `a=c` overwrite composition. Used only as
/// an offline oracle for the frame math; it is not terminal evidence.
fn compose_rect(
    dst: &mut [u8],
    src: &[u8],
    src_x: usize,
    src_y: usize,
    width: usize,
    height: usize,
    dst_x: usize,
    dst_y: usize,
) {
    for row in 0..height {
        let src_start = ((src_y + row) * W + src_x) * 3;
        let dst_start = ((dst_y + row) * W + dst_x) * 3;
        dst[dst_start..dst_start + width * 3]
            .copy_from_slice(&src[src_start..src_start + width * 3]);
    }
}

struct ShiftPlan {
    compose: String,
    dest_y: usize,
    strip_start: usize,
}

fn shift_plan(up: bool, offset: usize, current: u32, dest: u32) -> ShiftPlan {
    if up {
        ShiftPlan {
            compose: format!(
                "a=c,i={IMAGE_ID},r={current},c={dest},w={W},h={},X=0,Y={SHIFT},x=0,y=0,C=1",
                H - SHIFT
            ),
            dest_y: H - SHIFT,
            strip_start: offset + H - SHIFT,
        }
    } else {
        ShiftPlan {
            compose: format!(
                "a=c,i={IMAGE_ID},r={current},c={dest},w={W},h={},X=0,Y=0,x=0,y={SHIFT},C=1",
                H - SHIFT
            ),
            dest_y: 0,
            strip_start: offset,
        }
    }
}

fn main() {
    let log_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "target/diag/frames.log".to_string());
    let mut log = Log::new(&log_path);
    log.line(&format!("ghostty-frames start pid={}", std::process::id()));

    let saved = stty(&["-g"]);
    if saved.is_empty() {
        log.line("warning: could not read stty state");
    }
    stty(&["raw", "-echo", "min", "0", "time", "1"]);

    let result = run(&mut log);

    if !saved.is_empty() {
        let _ = stty(&[saved.as_str()]);
    }
    match result {
        Ok(()) => log.line("ghostty-frames exit=0"),
        Err(err) => log.line(&format!("ghostty-frames exit=1 error={err}")),
    }
}

fn run(log: &mut Log) -> io::Result<()> {
    let (rows, cols) = terminal_size();
    let img_rows = FRAME_ROWS.min(rows.saturating_sub(6)).max(4);
    let place_cols = cols.saturating_sub(4).clamp(20, 400);
    let status_row = rows.saturating_sub(3);
    log.line(&format!(
        "terminal rows={rows} cols={cols} placement_cols={place_cols} placement_rows={img_rows}"
    ));

    let canvas = build_canvas();
    let mut out = io::stdout().lock();

    write!(
        out,
        "\x1b[?1049h\x1b[2J\x1b[H\x1b[?25l\x1b]0;glisk two-frame diagnostic\x07"
    )?;
    write!(
        out,
        "\x1b[{};1H\x1b[2Kglisk-2hp.19.2 two-frame scroll diagnostic: stable placement p=1, image i={IMAGE_ID}, frames 1<->2",
        status_row.saturating_sub(2)
    )?;
    write!(
        out,
        "\x1b[{};1H\x1b[2Kcanvas {W}x{TALL} px, viewport {W}x{H} px, shift {SHIFT} px/step. Watch the striped pattern move up/down.",
        status_row.saturating_sub(1)
    )?;
    out.flush()?;

    // 1. Root frame plus the single, stable physical placement.
    let first = format!(
        "a=T,f=24,i={IMAGE_ID},p=1,C=1,c={place_cols},r={img_rows},s={W},v={H}"
    );
    send(&mut out, log, "1 root+placement", &first, "", view(&canvas, START_OFFSET))?;
    let reply = drain(log, Duration::from_millis(900));
    log_reply(log, "1 root+placement", &reply, "OK");

    // 2. Second frame, independent copy of the same image.
    let first = format!("a=f,f=24,i={IMAGE_ID},c=1,X=1,s={W},v={H}");
    send(&mut out, log, "2 frame2 copy", &first, "a=f,", view(&canvas, START_OFFSET))?;
    let reply = drain(log, Duration::from_millis(900));
    log_reply(log, "2 frame2 copy", &reply, "r=2;OK");

    // 3. Missing-frame selection is silently ignored by Ghostty (no error).
    send_cmd(
        &mut out,
        log,
        "3 select missing frame 99",
        &format!("a=a,i={IMAGE_ID},c=99"),
    )?;
    let reply = drain(log, Duration::from_millis(350));
    log_reply(
        log,
        "3 select missing frame 99",
        &reply,
        "none (control-animation success and invalid c are silent)",
    );

    // 4. Select the prepared frame 2. Success is silent.
    send_cmd(
        &mut out,
        log,
        "4 select frame 2",
        &format!("a=a,i={IMAGE_ID},c=2"),
    )?;
    let reply = drain(log, Duration::from_millis(350));
    log_reply(log, "4 select frame 2", &reply, "none (success is silent)");

    // 5. Negative cases. These must not disturb the existing image.
    let overlap = format!(
        "a=c,i={IMAGE_ID},r=2,c=2,w=100,h=100,x=8,y=8,X=0,Y=0,C=1"
    );
    send_cmd(&mut out, log, "5a same-frame overlap copy", &overlap)?;
    let reply = drain(log, Duration::from_millis(350));
    log_reply(
        log,
        "5a same-frame overlap copy",
        &reply,
        "EINVAL overlap",
    );

    let missing_src = format!("a=c,i={IMAGE_ID},r=99,c=2,w=16,h=16,C=1");
    send_cmd(&mut out, log, "5b missing source frame", &missing_src)?;
    let reply = drain(log, Duration::from_millis(350));
    log_reply(log, "5b missing source frame", &reply, "ENOENT source frame");

    let missing_dst = format!("a=c,i={IMAGE_ID},r=2,c=99,w=16,h=16,C=1");
    send_cmd(&mut out, log, "5c missing dest frame", &missing_dst)?;
    let reply = drain(log, Duration::from_millis(350));
    log_reply(log, "5c missing dest frame", &reply, "ENOENT destination frame");

    let missing_img = "a=c,i=999999,r=1,c=2,w=16,h=16,C=1".to_string();
    send_cmd(&mut out, log, "5d missing image", &missing_img)?;
    let reply = drain(log, Duration::from_millis(350));
    log_reply(log, "5d missing image", &reply, "ENOENT image not found");

    // 6. Repeated bidirectional shifts, alternating frames and directions.
    let directions = [
        (true, "up"),
        (true, "up"),
        (false, "down"),
        (false, "down"),
        (true, "up"),
        (false, "down"),
        (true, "up"),
        (false, "down"),
    ];
    let mut offset = START_OFFSET;
    let mut current = 2u32;
    // Offline oracle: the same operations applied to the source canvas in
    // memory. A match proves the frame math, not the terminal's pixels.
    let mut sim = [view(&canvas, START_OFFSET).to_vec(), view(&canvas, START_OFFSET).to_vec()];

    for (step, (up, name)) in directions.iter().enumerate() {
        let new_offset = if *up { offset + SHIFT } else { offset - SHIFT };
        let dest = other_frame(current);
        let plan = shift_plan(*up, new_offset, current, dest);

        let src_idx = (current - 1) as usize;
        let dst_idx = (dest - 1) as usize;
        let src_snapshot = sim[src_idx].clone();
        if *up {
            compose_rect(&mut sim[dst_idx], &src_snapshot, 0, SHIFT, W, H - SHIFT, 0, 0);
        } else {
            compose_rect(&mut sim[dst_idx], &src_snapshot, 0, 0, W, H - SHIFT, 0, SHIFT);
        }
        sim[dst_idx][plan.dest_y * W * 3..(plan.dest_y + SHIFT) * W * 3]
            .copy_from_slice(strip(&canvas, plan.strip_start, SHIFT));
        let simulated_ok = sim[dst_idx] == view(&canvas, new_offset);
        log.line(&format!(
            "6.{step} simulator: frame {dest} equals expected viewport at canvas_y={new_offset}: {simulated_ok}"
        ));

        send_cmd(
            &mut out,
            log,
            &format!("6.{step} compose {current}->{dest} {name}"),
            &plan.compose,
        )?;
        let reply = drain(log, Duration::from_millis(350));
        log_reply(
            log,
            &format!("6.{step} compose {current}->{dest} {name}"),
            &reply,
            "OK",
        );

        let first = format!(
            "a=f,f=24,i={IMAGE_ID},r={dest},x=0,y={},s={W},v={SHIFT},X=1",
            plan.dest_y
        );
        send(
            &mut out,
            log,
            &format!("6.{step} patch frame {dest} {name}"),
            &first,
            "a=f,",
            strip(&canvas, plan.strip_start, SHIFT),
        )?;
        let reply = drain(log, Duration::from_millis(500));
        log_reply(
            log,
            &format!("6.{step} patch frame {dest} {name}"),
            &reply,
            &format!("r={dest};OK"),
        );

        send_cmd(
            &mut out,
            log,
            &format!("6.{step} select frame {dest} {name}"),
            &format!("a=a,i={IMAGE_ID},c={dest}"),
        )?;
        let reply = drain(log, Duration::from_millis(250));
        log_reply(
            log,
            &format!("6.{step} select frame {dest} {name}"),
            &reply,
            "none (success is silent)",
        );

        offset = new_offset;
        current = dest;

        let status = format!(
            "step {}/{steps} {name:>4} canvas_y={offset:>4} selected=frame {current} | expected top={} bottom={} | placement p=1",
            step + 1,
            hex(pixel(W / 4, offset)),
            hex(pixel(W / 4, offset + H - 1)),
            steps = directions.len()
        );
        log.line(&format!("6.{step} visible-state: {status}"));
        write!(out, "\x1b[{};1H\x1b[2K{status}", status_row)?;
        out.flush()?;
        std::thread::sleep(Duration::from_millis(450));
    }

    // 7. Hold the final state briefly so the window can be inspected.
    let final_text = format!(
        "COMPLETE: 8 shifts, one placement (sent once), frame 1<->2 alternating. Final canvas_y={offset}. Press any key; auto-close in 25s."
    );
    log.line(&format!("7 complete: {final_text}"));
    write!(out, "\x1b[{};1H\x1b[2K{final_text}", status_row)?;
    out.flush()?;

    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        let chunk = drain(log, Duration::from_millis(250));
        if !chunk.is_empty() {
            log.line(&format!("key/input before close: \"{}\"", visible(&chunk)));
            break;
        }
    }

    // 8. Cleanup: delete the image and restore the screen.
    send_cmd(
        &mut out,
        log,
        "8 cleanup",
        &format!("a=d,d=I,i={IMAGE_ID},q=2"),
    )?;
    let _ = drain(log, Duration::from_millis(150));
    write!(out, "\x1b[?25h\x1b[?1049l")?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(b64(b""), "");
        assert_eq!(b64(b"f"), "Zg==");
        assert_eq!(b64(b"fo"), "Zm8=");
        assert_eq!(b64(b"foo"), "Zm9v");
        assert_eq!(b64(b"foob"), "Zm9vYg==");
        assert_eq!(b64(b"fooba"), "Zm9vYmE=");
        assert_eq!(b64(b"foobar"), "Zm9vYmFy");
        assert_eq!(b64(&[0, 0, 0]), "AAAA");
        assert_eq!(b64(&[255, 255, 255]), "////");
        // Kitty requires every non-final chunk length to be a multiple of 4.
        for len in 0..40 {
            assert_eq!(b64(&vec![0xab; len]).len() % 4, 0);
        }
    }

    #[test]
    fn splits_replies_from_typed_input() {
        let (replies, other) =
            split_replies(b"\x1b_Gi=4242;OK\x1b\\\x1b[A\x1b[B");
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0], b"\x1b_Gi=4242;OK\x1b\\");
        assert_eq!(other, b"\x1b[A\x1b[B");

        let (replies, other) = split_replies(b"\x1b_Gi=1;OK\x1b\\\x1b_Gi=2;OK\x1b\\");
        assert_eq!(replies.len(), 2);
        assert!(other.is_empty());

        // Incomplete APC stays as ordinary input.
        let (replies, other) = split_replies(b"\x1b_Gi=1;OK");
        assert!(replies.is_empty());
        assert_eq!(other, b"\x1b_Gi=1;OK");
    }

    #[test]
    fn shift_plan_rectangles_are_in_bounds() {
        for up in [true, false] {
            let plan = shift_plan(up, START_OFFSET, 2, 1);
            assert!(plan.strip_start + SHIFT <= TALL);
            assert!(plan.dest_y + SHIFT <= H);
            assert!(W <= W);
            assert!(H - SHIFT <= H);
        }
    }

    #[test]
    fn simulated_bidirectional_shifts_match_canvas_viewports() {
        let canvas = build_canvas();
        let mut frames = [view(&canvas, START_OFFSET).to_vec(), view(&canvas, START_OFFSET).to_vec()];
        let mut current = 2u32;
        let mut offset = START_OFFSET;
        let directions = [
            true, true, false, false, true, false, true, false,
        ];
        for up in directions {
            let new_offset = if up { offset + SHIFT } else { offset - SHIFT };
            let dest = other_frame(current);
            let plan = shift_plan(up, new_offset, current, dest);
            let src_idx = (current - 1) as usize;
            let dst_idx = (dest - 1) as usize;
            let src = frames[src_idx].clone();
            if up {
                compose_rect(&mut frames[dst_idx], &src, 0, SHIFT, W, H - SHIFT, 0, 0);
            } else {
                compose_rect(&mut frames[dst_idx], &src, 0, 0, W, H - SHIFT, 0, SHIFT);
            }
            frames[dst_idx][plan.dest_y * W * 3..(plan.dest_y + SHIFT) * W * 3]
                .copy_from_slice(strip(&canvas, plan.strip_start, SHIFT));
            assert_eq!(frames[dst_idx], view(&canvas, new_offset));
            offset = new_offset;
            current = dest;
        }
        assert_eq!(offset, START_OFFSET);
        // Only the selected frame is current; the other frame still holds the
        // previous viewport.
        assert_eq!(frames[(current - 1) as usize], view(&canvas, offset));
    }
}
