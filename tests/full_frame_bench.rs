//! Paired full-frame transport benchmark (`glisk-2hp.19.8`).
//!
//! Manual diagnostic, not a CI gate. It paints the decision and long fixtures
//! at 1x and 2x through the production viewport, then measures the two
//! full-frame transports the pager can choose:
//!
//! - `png`: the existing PNG path (`SurfaceFrame::png()` + base64).
//! - `zlib-rgb` / `zlib-rgba`: straight pixels, zlib level 1, base64.
//!
//! Headless numbers come from encoding the same surface repeatedly and writing
//! the framed command to a drained PTY. The helper test (`terminal_helper`)
//! runs the same payloads inside a disposable Ghostty window to record real
//! terminal replies; the orchestrator launches it with `open -na Ghostty`.
//!
//! Run:
//!
//! ```sh
//! cargo test --release --test full_frame_bench -- --ignored --nocapture
//! ```

#![cfg(unix)]

#[path = "../src/document.rs"]
mod document;
#[path = "../src/tmux.rs"]
mod tmux;
#[path = "../src/viewport.rs"]
mod viewport;

use std::{
    fs,
    io::Write as _,
    os::fd::RawFd,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use blitz_dom::DocumentConfig;
use blitz_html::HtmlDocument;
use blitz_traits::shell::{ColorScheme, Viewport as BlitzViewport};
use flate2::{Compression, write::ZlibEncoder};
use viewport::{PaintOutcome, SurfaceFrame, SurfaceOutcome, Viewport};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");
const DECISION: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/decision-report.html");
const LONG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/dist/long-report.html");
const LONG_SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/make-long-report.sh");
const IMAGE_ID: u32 = 0x474c_4953;
const CHUNK_BYTES: usize = 4000;
const COLS: u32 = 160;
const CONTENT_ROWS: u32 = 49;
const ENCODE_RUNS: usize = 12;
const WRITE_RUNS: usize = 12;
const TERMINAL_RUNS: usize = 20;

fn out_dir() -> PathBuf {
    PathBuf::from(ROOT).join("target/full-frame-bench")
}

fn fixtures() -> Vec<(&'static str, PathBuf)> {
    vec![
        ("decision", PathBuf::from(DECISION)),
        ("long", PathBuf::from(LONG)),
    ]
}

fn ensure_long_report() {
    if Path::new(LONG).exists() {
        return;
    }
    let status = Command::new("sh")
        .arg(LONG_SCRIPT)
        .arg(LONG)
        .arg("320")
        .status()
        .expect("run make-long-report.sh");
    assert!(status.success(), "make-long-report.sh failed");
}

fn paint(fixture: &Path, scale: f64) -> SurfaceFrame {
    let css_w = 1280.0;
    let css_h = 784.0;
    let width = (css_w * scale).round() as u32;
    let height = (css_h * scale).round() as u32;
    let html = fs::read_to_string(fixture).expect("read fixture");
    let config = DocumentConfig {
        viewport: Some(BlitzViewport::new(
            width,
            height,
            scale as f32,
            ColorScheme::Dark,
        )),
        ..Default::default()
    };
    let mut document = HtmlDocument::from_html(&html, config).into_inner();
    document.resolve(0.0);
    let mut viewport = Viewport::new(document, width, height, scale);
    // Force a settled raster before extracting pixels.
    viewport.resolve();
    match viewport.paint() {
        Ok(PaintOutcome::Frame(_)) => {}
        other => panic!("png oracle paint failed: {other:?}"),
    }
    match viewport.paint_surface().expect("surface paint") {
        SurfaceOutcome::Surface(frame) => frame,
        SurfaceOutcome::Skipped(reason) => panic!("surface skipped: {reason}"),
    }
}

#[derive(Clone)]
struct Case {
    name: String,
    format: &'static str,
    width: u32,
    height: u32,
    surface: SurfaceFrame,
    payload: Vec<u8>,
}

/// Raw payload the pager sends: zlib planes or the PNG fallback.
fn encode_raw(case: &Case) -> Vec<u8> {
    match case.format {
        "png" => case.surface.png().expect("png encode"),
        "zlib-rgb" | "zlib-rgba" => {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(&case.surface.data).expect("zlib write");
            encoder.finish().expect("zlib finish")
        }
        other => panic!("unknown format {other}"),
    }
}

fn cases() -> Vec<Case> {
    let mut out = Vec::new();
    for (fixture_name, path) in fixtures() {
        for scale in [1.0, 2.0] {
            let frame = paint(&path, scale);
            let scale_tag = if scale == 1.0 { "1x" } else { "2x" };
            let base = format!("{fixture_name}-{scale_tag}");
            let format = if frame.channels == 4 {
                "zlib-rgba"
            } else {
                "zlib-rgb"
            };
            let zlib_case = Case {
                name: format!("{base}-{format}"),
                format,
                width: frame.width,
                height: frame.height,
                surface: frame.clone(),
                payload: Vec::new(),
            };
            let mut zlib_case = zlib_case;
            zlib_case.payload = encode_raw(&zlib_case);
            out.push(zlib_case);
            let mut png_case = Case {
                name: format!("{base}-png"),
                format: "png",
                width: frame.width,
                height: frame.height,
                surface: frame.clone(),
                payload: Vec::new(),
            };
            png_case.payload = encode_raw(&png_case);
            out.push(png_case);
        }
    }
    out
}

fn encode_ms(case: &Case) -> f64 {
    let started = Instant::now();
    for _ in 0..ENCODE_RUNS {
        let encoded = BASE64.encode(encode_raw(case));
        std::hint::black_box(encoded);
    }
    started.elapsed().as_secs_f64() * 1000.0 / ENCODE_RUNS as f64
}

fn frame_wire(case: &Case) -> Vec<u8> {
    let encoded = BASE64.encode(&case.payload);
    let chunks: Vec<&[u8]> = encoded.as_bytes().chunks(CHUNK_BYTES).collect();
    let format = if case.format == "png" {
        "f=100".to_string()
    } else {
        let id = if case.format == "zlib-rgba" { 32 } else { 24 };
        format!("f={id},s={},v={},o=z", case.width, case.height)
    };
    let mut wire = Vec::with_capacity(encoded.len() + chunks.len() * 64 + 64);
    for (index, chunk) in chunks.iter().enumerate() {
        let more = usize::from(index + 1 < chunks.len());
        if index == 0 {
            wire.extend_from_slice(
                format!(
                    "\x1b_Ga=T,{format},i={IMAGE_ID},q=0,C=1,c={COLS},r={CONTENT_ROWS},m={more};"
                )
                .as_bytes(),
            );
        } else {
            wire.extend_from_slice(format!("\x1b_Gm={more};").as_bytes());
        }
        wire.extend_from_slice(chunk);
        wire.extend_from_slice(b"\x1b\\");
    }
    wire
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() - 1) as f64 * p / 100.0).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

fn distribution(values: &[f64]) -> String {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    format!(
        "n={} p50={:.3} p95={:.3} min={:.3} max={:.3}",
        sorted.len(),
        percentile(&sorted, 50.0),
        percentile(&sorted, 95.0),
        sorted.first().copied().unwrap_or(0.0),
        sorted.last().copied().unwrap_or(0.0)
    )
}

struct Pty {
    master: RawFd,
    slave: RawFd,
}

impl Pty {
    fn open() -> Self {
        let mut master = -1;
        let mut slave = -1;
        // SAFETY: openpty writes both descriptors on success.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
        Self { master, slave }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // SAFETY: descriptors came from openpty and are closed once.
        unsafe {
            libc::close(self.master);
            libc::close(self.slave);
        }
    }
}

fn write_ms(wire: &[u8]) -> f64 {
    let pty = Pty::open();
    let stop = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop);
    let reader = thread::spawn(move || {
        let mut buffer = [0u8; 65_536];
        while !reader_stop.load(Ordering::SeqCst) {
            let mut pfd = libc::pollfd {
                fd: pty.master,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one initialized pollfd.
            let ready = unsafe { libc::poll(&mut pfd, 1, 2) };
            if ready > 0 {
                // SAFETY: buffer is writable for its full length.
                unsafe {
                    libc::read(pty.master, buffer.as_mut_ptr().cast(), buffer.len());
                }
            }
        }
    });
    let started = Instant::now();
    let mut offset = 0;
    while offset < wire.len() {
        // SAFETY: wire is readable for the requested range.
        let written = unsafe {
            libc::write(
                pty.slave,
                wire[offset..].as_ptr().cast(),
                wire.len() - offset,
            )
        };
        assert!(
            written > 0,
            "pty write: {}",
            std::io::Error::last_os_error()
        );
        offset += written as usize;
    }
    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
    stop.store(true, Ordering::SeqCst);
    reader.join().expect("pty drainer");
    elapsed
}

fn read_actions(path: &Path) -> Vec<Case> {
    let text = fs::read_to_string(path).expect("actions");
    text.lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let mut parts = line.split('|');
            let name = parts.next().expect("name").to_string();
            let format = match parts.next().expect("format") {
                "zlib-rgb" => "zlib-rgb",
                "zlib-rgba" => "zlib-rgba",
                "png" => "png",
                other => panic!("unknown format {other}"),
            };
            let width = parts.next().expect("w").parse().expect("width");
            let height = parts.next().expect("h").parse().expect("height");
            let file = parts.next().expect("file");
            Case {
                name,
                format,
                width,
                height,
                // The helper only frames pre-encoded bytes; the surface is not
                // needed inside the disposable terminal.
                surface: SurfaceFrame {
                    data: Vec::new(),
                    width,
                    height,
                    channels: 3,
                    pixels: 0,
                    scale: 1.0,
                    scroll_y: 0.0,
                    revision: 0,
                    document_id: 0,
                    content_stamp: 0,
                },
                payload: fs::read(out_dir().join(file)).expect("payload"),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Real Ghostty helper
// ---------------------------------------------------------------------------

fn set_raw(fd: RawFd) -> libc::termios {
    // SAFETY: termios is zeroed and filled by tcgetattr.
    let mut saved: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::tcgetattr(fd, &mut saved) }, 0);
    let mut raw = saved;
    // SAFETY: raw is an initialized termios; cfmakeraw only mutates it.
    unsafe { libc::cfmakeraw(&mut raw) };
    assert_eq!(unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) }, 0);
    saved
}

fn wait_reply(timeout: Duration) -> Option<f64> {
    let started = Instant::now();
    let deadline = started + timeout;
    let mut buffer = Vec::new();
    loop {
        if buffer.windows(2).any(|window| window == b"\x1b\\")
            && buffer.windows(3).any(|window| window == b"\x1b_G")
        {
            return Some(started.elapsed().as_secs_f64() * 1000.0);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let mut pfd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized pollfd.
        let ready = unsafe { libc::poll(&mut pfd, 1, 10) };
        if ready <= 0 {
            continue;
        }
        let mut chunk = [0u8; 512];
        // SAFETY: chunk is writable for its full length.
        let read = unsafe { libc::read(0, chunk.as_mut_ptr().cast(), chunk.len()) };
        if read <= 0 {
            continue;
        }
        buffer.extend_from_slice(&chunk[..read as usize]);
    }
}

fn run_terminal_helper() {
    let saved = set_raw(0);
    let mut report = String::from("terminal=ghostty\n");
    let actions = read_actions(&out_dir().join("actions.txt"));
    for case in &actions {
        let wire = frame_wire(case);
        let mut write_times = Vec::new();
        let mut reply_times = Vec::new();
        // One discarded warmup per case.
        for round in 0..=TERMINAL_RUNS {
            let started = Instant::now();
            let mut offset = 0;
            while offset < wire.len() {
                // SAFETY: wire is readable for the requested range.
                let written =
                    unsafe { libc::write(1, wire[offset..].as_ptr().cast(), wire.len() - offset) };
                assert!(written > 0, "tty write");
                offset += written as usize;
            }
            let write = started.elapsed().as_secs_f64() * 1000.0;
            let reply = wait_reply(Duration::from_secs(10)).expect("terminal reply");
            if round > 0 {
                write_times.push(write);
                reply_times.push(reply);
            }
        }
        report.push_str(&format!(
            "case.{}.format={}\ncase.{}.width={}\ncase.{}.height={}\ncase.{}.payload_bytes={}\ncase.{}.framed_bytes={}\ncase.{}.write_ms={}\ncase.{}.reply_ms={}\n",
            case.name,
            case.format,
            case.name,
            case.width,
            case.name,
            case.height,
            case.name,
            case.payload.len(),
            case.name,
            wire.len(),
            case.name,
            distribution(&write_times),
            case.name,
            distribution(&reply_times),
        ));
    }
    report.push_str(&format!("cleanup=a=d,d=I,i={IMAGE_ID},q=2\n"));
    let cleanup = format!("\x1b_Ga=d,d=I,i={IMAGE_ID},q=2\x1b\\");
    let mut offset = 0;
    while offset < cleanup.len() {
        // SAFETY: cleanup is readable for the requested range.
        let written =
            unsafe { libc::write(1, cleanup[offset..].as_ptr().cast(), cleanup.len() - offset) };
        assert!(written > 0, "cleanup write");
        offset += written as usize;
    }
    fs::write(out_dir().join("terminal.metrics"), report).expect("write terminal metrics");
    // SAFETY: saved is the termios read at entry.
    unsafe { libc::tcsetattr(0, libc::TCSANOW, &saved) };
}

#[test]
#[ignore = "manual paired benchmark: paints, writes a PTY, and opens disposable Ghostty"]
fn terminal_helper() {
    if std::env::var("GLISK_BENCH_HELPER").is_err() {
        return;
    }
    run_terminal_helper();
}

// ---------------------------------------------------------------------------
// Orchestrator
// ---------------------------------------------------------------------------

fn launch_ghostty() {
    let dir = out_dir();
    let test_bin = std::env::current_exe().expect("test binary path");
    let script = dir.join("run.sh");
    let log = dir.join("session.typescript");
    let exit = dir.join("exit");
    let _ = fs::remove_file(&log);
    let _ = fs::remove_file(&exit);
    fs::write(
        &script,
        format!(
            "#!/bin/sh\ncd '{ROOT}'\nGLISK_BENCH_HELPER=1 script -qk '{log}' '{test_bin}' --exact terminal_helper --ignored --nocapture\necho $? > '{exit}'\n",
            log = log.display(),
            test_bin = test_bin.display(),
            exit = exit.display(),
        ),
    )
    .expect("write run.sh");
    let status = Command::new("chmod")
        .arg("+x")
        .arg(&script)
        .status()
        .expect("chmod");
    assert!(status.success());
    let opened = Command::new("open")
        .args(["-na", "Ghostty", "--args", "-e"])
        .arg(&script)
        .status()
        .expect("open Ghostty");
    assert!(opened.success(), "could not launch Ghostty");
    let deadline = Instant::now() + Duration::from_secs(180);
    while Instant::now() < deadline {
        if exit.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("Ghostty helper did not exit; see {}", log.display());
}

#[test]
#[ignore = "manual paired benchmark: writes target/full-frame-bench metrics"]
fn paired_full_frame_bench() {
    if std::env::var("GLISK_BENCH_HELPER").is_ok() {
        return;
    }
    ensure_long_report();
    let dir = out_dir();
    fs::create_dir_all(&dir).expect("bench dir");
    let cases = cases();

    let mut headless = String::from("mode=headless\n");
    let mut actions = String::new();
    for case in &cases {
        let file = format!("{}.bin", case.name);
        fs::write(dir.join(&file), &case.payload).expect("payload file");
        actions.push_str(&format!(
            "{}|{}|{}|{}|{}\n",
            case.name, case.format, case.width, case.height, file
        ));
        let wire = frame_wire(case);
        let encode = encode_ms(case);
        let mut writes = Vec::new();
        for _ in 0..WRITE_RUNS {
            writes.push(write_ms(&wire));
        }
        headless.push_str(&format!(
            "case.{}.format={}\ncase.{}.width={}\ncase.{}.height={}\ncase.{}.payload_bytes={}\ncase.{}.framed_bytes={}\ncase.{}.encode_ms={:.3}\ncase.{}.write_ms={}\n",
            case.name,
            case.format,
            case.name,
            case.width,
            case.name,
            case.height,
            case.name,
            case.payload.len(),
            case.name,
            wire.len(),
            case.name,
            encode,
            case.name,
            distribution(&writes),
        ));
    }
    fs::write(dir.join("actions.txt"), actions).expect("actions file");
    fs::write(dir.join("headless.metrics"), &headless).expect("headless metrics");

    launch_ghostty();
    let terminal = fs::read_to_string(dir.join("terminal.metrics")).expect("terminal metrics");
    let mut report = String::new();
    report.push_str("full-frame transport paired benchmark\n");
    report.push_str(&format!("source_revision={}\n", git_revision()));
    report.push_str(&format!("fixtures={} {}\n", DECISION, LONG));
    report.push_str(&format!(
        "workload=encode_runs={ENCODE_RUNS},write_runs={WRITE_RUNS},terminal_runs={TERMINAL_RUNS},warmup=1\n"
    ));
    report.push_str(&headless);
    report.push_str(&terminal);
    report.push_str(
        "timer_limits=encode+base64 excludes-rasterization;write=pty-handoff;reply=real-ghostty-read\n",
    );
    print!("{report}");
    if let Ok(path) = std::env::var("GLISK_BENCH_OUT") {
        let path = PathBuf::from(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("bench out dir");
        }
        fs::write(path, &report).expect("write report");
    }
}

fn git_revision() -> String {
    Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(ROOT)
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|text| text.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}
