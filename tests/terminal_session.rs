//! Deterministic pseudo-terminal tests for the terminal owner
//! (`src/terminal.rs`, bead `glisk-2hp.3`).
//!
//! The module is included by path because wiring into `main.rs` belongs to
//! bead `glisk-2hp.8`. Every test that opens a PTY keeps the master side as a
//! tiny terminal emulator: it answers the bounded probes, captures the
//! escape-sequence stream, and checks mode restoration.

#[path = "../src/tmux.rs"]
mod tmux;

#[path = "../src/terminal.rs"]
mod terminal;

use std::{
    io::Read as _,
    os::fd::RawFd,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use terminal::{
    CellPixels, EnvironmentHint, FrameStats, FrameTransport, Geometry, GraphicsHint, InputBatch,
    ProbeFailureKind, ScrollOutcome, ScrollPatch, Surface, SurfaceChannels, SurfaceTransport,
    TerminalConfig, TerminalError, TerminalOwner,
};

static PTY_LOCK: Mutex<()> = Mutex::new(());

struct Pty {
    master: RawFd,
    slave: RawFd,
    _serial: MutexGuard<'static, ()>,
}

impl Pty {
    fn open(cols: u16, rows: u16) -> Self {
        // Keep PTY allocation serial inside this test binary. Parallel test
        // threads can exhaust macOS PTY slots; retry briefly for another
        // process on the host doing the same.
        let serial = PTY_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut master = -1;
        let mut slave = -1;
        let mut last_error = 0;
        for _ in 0..20 {
            // SAFETY: openpty writes the two descriptors on success.
            let rc = unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if rc == 0 {
                last_error = 0;
                break;
            }
            last_error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            last_error,
            0,
            "openpty: {} (os error {last_error})",
            std::io::Error::from_raw_os_error(last_error)
        );
        let size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        set_winsize_fd(slave, &size);
        Self {
            master,
            slave,
            _serial: serial,
        }
    }
}

impl Pty {
    /// Close the master side so subsequent owner writes fail like a vanished
    /// terminal. The slave stays owned by the test.
    fn close_master(&mut self) {
        if self.master >= 0 {
            // SAFETY: the descriptor was opened by openpty and is closed once.
            unsafe {
                libc::close(self.master);
            }
            self.master = -1;
        }
    }
}

fn set_winsize_fd(fd: RawFd, size: &libc::winsize) {
    // SAFETY: size is an initialized winsize for this descriptor.
    let rc = unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, size) };
    assert_eq!(rc, 0, "TIOCSWINSZ: {}", std::io::Error::last_os_error());
}

fn set_winsize(fd: RawFd, cols: u16, rows: u16) {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    set_winsize_fd(fd, &size);
}

impl Drop for Pty {
    fn drop(&mut self) {
        // SAFETY: both descriptors were opened by openpty and are closed once.
        unsafe {
            if self.master >= 0 {
                libc::close(self.master);
            }
            libc::close(self.slave);
        }
    }
}

fn read_some(fd: RawFd, timeout: Duration) -> Vec<u8> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = if timeout.is_zero() {
        0
    } else {
        timeout.as_millis().clamp(1, i32::MAX as u128) as i32
    };
    // SAFETY: one initialized pollfd.
    let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
    if rc <= 0 {
        return Vec::new();
    }
    let mut buffer = [0u8; 8192];
    // SAFETY: buffer is writable for its full length.
    let read = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
    if read <= 0 {
        return Vec::new();
    }
    buffer[..read as usize].to_vec()
}

fn drain(fd: RawFd) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let chunk = read_some(fd, Duration::from_millis(30));
        if chunk.is_empty() {
            break;
        }
        out.extend_from_slice(&chunk);
    }
    out
}

fn write_master(fd: RawFd, bytes: &[u8]) {
    let mut offset = 0;
    while offset < bytes.len() {
        // SAFETY: bytes pointer and length are valid for this call.
        let written =
            unsafe { libc::write(fd, bytes[offset..].as_ptr().cast(), bytes.len() - offset) };
        assert!(written > 0, "write to pty master");
        offset += written as usize;
    }
}

/// Present while another thread drains the master side. PTY output buffers are
/// smaller than a multi-chunk Kitty frame, so a synchronous write would block.
fn present_captured(owner: &mut TerminalOwner, master: RawFd, png: &[u8]) -> (FrameStats, Vec<u8>) {
    let stop = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop);
    let reader = thread::spawn(move || {
        let mut captured = Vec::new();
        while !reader_stop.load(Ordering::SeqCst) {
            captured.extend(read_some(master, Duration::from_millis(2)));
        }
        loop {
            let chunk = read_some(master, Duration::from_millis(10));
            if chunk.is_empty() {
                break;
            }
            captured.extend(chunk);
        }
        captured
    });
    let stats = owner.present(png).expect("present");
    stop.store(true, Ordering::SeqCst);
    let wire = reader.join().expect("drainer");
    (stats, wire)
}

/// Scriptable fake outer terminal for two-frame commands. It drains the PTY,
/// records every byte the owner writes, and answers `a=c`/`a=f` replies.
struct TwoFrameTerminal {
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<TwoFrameReplyState>>,
    handle: Option<thread::JoinHandle<()>>,
}

#[derive(Default)]
struct TwoFrameReplyState {
    wire: Vec<u8>,
    fail_compose: bool,
    fail_patch: bool,
    silent_compose: bool,
    key_on_compose: Option<u8>,
}

impl TwoFrameTerminal {
    fn spawn(master: RawFd, image_id: u32) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(TwoFrameReplyState::default()));
        let reader_stop = Arc::clone(&stop);
        let reader_state = Arc::clone(&state);
        let handle = thread::spawn(move || {
            let compose_marker = b"\x1b_Ga=c,".to_vec();
            let create_marker = format!("\x1b_Ga=f,f=100,i={image_id},c=1,X=1").into_bytes();
            let patch_markers = [
                format!("\x1b_Ga=f,f=24,i={image_id},r=").into_bytes(),
                format!("\x1b_Ga=f,f=32,i={image_id},r=").into_bytes(),
            ];
            let mut compose_seen = 0;
            let mut create_seen = 0;
            let mut patch_seen = 0;
            let mut wire = Vec::new();
            while !reader_stop.load(Ordering::SeqCst) {
                let chunk = read_some(master, Duration::from_millis(2));
                if chunk.is_empty() {
                    continue;
                }
                wire.extend_from_slice(&chunk);
                reader_state
                    .lock()
                    .expect("reply state")
                    .wire
                    .extend_from_slice(&chunk);

                let compose_now = count(&wire, &compose_marker);
                while compose_seen < compose_now {
                    compose_seen += 1;
                    let mut state = reader_state.lock().expect("reply state");
                    if state.silent_compose {
                        continue;
                    }
                    if let Some(key) = state.key_on_compose.take() {
                        write_master(master, &[key]);
                    }
                    let reply = if state.fail_compose {
                        format!("\x1b_Gi={image_id};ENOENT: source frame not found\x1b\\")
                    } else {
                        format!("\x1b_Gi={image_id};OK\x1b\\")
                    };
                    write_master(master, reply.as_bytes());
                }

                let create_now = count(&wire, &create_marker);
                while create_seen < create_now {
                    create_seen += 1;
                    write_master(
                        master,
                        format!("\x1b_Gi={image_id},r=2;OK\x1b\\").as_bytes(),
                    );
                }

                let patch_now: usize = patch_markers
                    .iter()
                    .map(|marker| count(&wire, marker))
                    .sum();
                while patch_seen < patch_now {
                    patch_seen += 1;
                    let state = reader_state.lock().expect("reply state");
                    let reply = if state.fail_patch {
                        format!("\x1b_Gi={image_id};EINVAL: patch rejected\x1b\\")
                    } else {
                        let frame = if patch_seen % 2 == 1 { 2 } else { 1 };
                        format!("\x1b_Gi={image_id},r={frame};OK\x1b\\")
                    };
                    drop(state);
                    write_master(master, reply.as_bytes());
                }
            }
        });
        Self {
            stop,
            state,
            handle: Some(handle),
        }
    }

    fn set(&self, update: impl FnOnce(&mut TwoFrameReplyState)) {
        update(&mut self.state.lock().expect("reply state"));
    }

    fn wire(&self) -> Vec<u8> {
        self.state.lock().expect("reply state").wire.clone()
    }

    fn stop(mut self) -> Vec<u8> {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            handle.join().expect("fake terminal");
        }
        self.wire()
    }
}

fn wait_for_wire(terminal: &TwoFrameTerminal, needle: &[u8]) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let wire = terminal.wire();
        if contains(&wire, needle) {
            return wire;
        }
        assert!(Instant::now() < deadline, "wire never contained {needle:?}");
        thread::sleep(Duration::from_millis(1));
    }
}

fn parameter(control: &[u8], key: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(control).ok()?;
    text.split(',')
        .find_map(|part| part.strip_prefix(std::str::from_utf8(key).ok()?))
        .and_then(|value| value.parse().ok())
}

fn encode_strip_png(width: u32, height: u32, rgba: bool, pixels: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(if rgba {
            png::ColorType::Rgba
        } else {
            png::ColorType::Rgb
        });
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(pixels).expect("png pixels");
    }
    out
}

fn opaque_strip<T>(width: u32, height: u32, mut pixel: T) -> Vec<u8>
where
    T: FnMut(u32, u32) -> [u8; 3],
{
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            rgb.extend_from_slice(&pixel(x, y));
        }
    }
    encode_strip_png(width, height, false, &rgb)
}

fn inflate(bytes: &[u8]) -> Vec<u8> {
    let mut decoder = flate2::read::ZlibDecoder::new(bytes);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).expect("zlib patch");
    out
}

fn patch_payload(wire: &[u8], frame: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut active = false;
    for payload in kitty_payloads(wire) {
        let Some(separator) = payload.iter().position(|byte| *byte == b';') else {
            active = false;
            continue;
        };
        let control = &payload[..separator];
        if !control.starts_with(b"a=f") {
            active = false;
            continue;
        }
        if let Some(echo) = parameter(control, b"r=") {
            active = echo == frame;
            if active {
                out.extend_from_slice(payload_data(&payload));
            }
        } else if active && control.starts_with(b"a=f,m=") {
            out.extend_from_slice(payload_data(&payload));
        } else {
            active = false;
        }
    }
    out
}

#[derive(Clone, Copy, Debug)]
enum ProbePlan {
    Success,
    Timeout,
    GraphicsOnly,
    GraphicsError,
    MalformedCell,
    IncompleteCell,
    /// Answers `CSI > 0 q` with a Ghostty 1.4.0 XTVERSION.
    SuccessXtversion,
    /// Explicit pre-1.4 Ghostty.
    OldXtversion,
    /// Another terminal answering the same query.
    ForeignXtversion,
    /// XTVERSION reply split across two writes with a key after it.
    SplitXtversion,
    /// Cell and Kitty replies plus an unterminated XTVERSION prefix; the
    /// suffix is written after the owner is established.
    PrefixXtversion,
}

fn spawn_reply(master: RawFd, reply: Vec<u8>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_millis(800);
        let mut seen = Vec::new();
        while Instant::now() < deadline {
            seen.extend(read_some(master, Duration::from_millis(10)));
            if seen.windows(5).any(|window| window == b"\x1b[16t") {
                break;
            }
        }
        write_master(master, &reply);
    })
}

fn spawn_probe_service(master: RawFd, plan: ProbePlan) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_millis(800);
        let mut seen = Vec::new();
        while Instant::now() < deadline {
            seen.extend(read_some(master, Duration::from_millis(10)));
            let saw_cell = seen.windows(5).any(|window| window == b"\x1b[16t");
            let saw_graphics = seen.windows(3).any(|window| window == b"\x1b_G");
            if saw_cell && saw_graphics {
                break;
            }
        }

        let mut reply = Vec::new();
        match plan {
            ProbePlan::Success => {
                // Ordinary key typed while the probe is in flight.
                reply.extend_from_slice(b"j");
                reply.extend_from_slice(b"\x1b_Gi=31;OK\x1b\\");
                reply.extend_from_slice(b"\x1b[6;32;16t");
            }
            ProbePlan::Timeout => {}
            ProbePlan::GraphicsOnly => {
                reply.extend_from_slice(b"\x1b_Gi=31;OK\x1b\\");
            }
            ProbePlan::GraphicsError => {
                reply.extend_from_slice(b"\x1b_Gi=31;EINVAL\x1b\\");
            }
            ProbePlan::MalformedCell => {
                reply.extend_from_slice(b"\x1b_Gi=31;OK\x1b\\");
                reply.extend_from_slice(b"\x1b[6;32t");
            }
            ProbePlan::IncompleteCell => {
                reply.extend_from_slice(b"\x1b_Gi=31;OK\x1b\\");
                reply.extend_from_slice(b"\x1b[6;32;");
            }
            ProbePlan::SuccessXtversion => {
                reply.extend_from_slice(b"\x1b_Gi=31;OK\x1b\\");
                reply.extend_from_slice(b"\x1b[6;32;16t");
                reply.extend_from_slice(b"\x1bP>|ghostty 1.4.0\x1b\\");
            }
            ProbePlan::OldXtversion => {
                reply.extend_from_slice(b"\x1b_Gi=31;OK\x1b\\");
                reply.extend_from_slice(b"\x1b[6;32;16t");
                reply.extend_from_slice(b"\x1bP>|ghostty 1.3.9\x1b\\");
            }
            ProbePlan::ForeignXtversion => {
                reply.extend_from_slice(b"\x1b_Gi=31;OK\x1b\\");
                reply.extend_from_slice(b"\x1b[6;32;16t");
                reply.extend_from_slice(b"\x1bP>|kitty(0.40.0)\x1b\\");
            }
            ProbePlan::SplitXtversion => {
                reply.extend_from_slice(b"\x1b_Gi=31;OK\x1b\\");
                reply.extend_from_slice(b"\x1b[6;32;16t");
                reply.extend_from_slice(b"\x1bP>|ghostty 1.");
                write_master(master, &reply);
                thread::sleep(Duration::from_millis(20));
                write_master(master, b"4.0\x1b\\j");
                return;
            }
            ProbePlan::PrefixXtversion => {
                reply.extend_from_slice(b"\x1b_Gi=31;OK\x1b\\");
                reply.extend_from_slice(b"\x1b[6;32;16t");
                // The reply starts but never completes inside the startup
                // budget. Its suffix is written after establishment.
                reply.extend_from_slice(b"\x1bP>|gh");
            }
        }
        if !reply.is_empty() {
            write_master(master, &reply);
        }
    })
}

fn ghostty_terminfo_env() -> EnvironmentHint {
    EnvironmentHint {
        term_program: None,
        term_program_version: None,
        term: Some("xterm-ghostty".to_string()),
        kitty_window: false,
        graphics: GraphicsHint::Ghostty,
    }
}

fn get_termios(fd: RawFd) -> libc::termios {
    // SAFETY: termios is zeroed and filled by tcgetattr.
    unsafe {
        let mut term: libc::termios = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(fd, &mut term), 0, "tcgetattr");
        term
    }
}

fn assert_modes_restored(before: &libc::termios, after: &libc::termios) {
    // macOS reports PENDIN transiently after pending input; it is not a saved
    // mode and cannot be restored by tcsetattr.
    const PENDIN: libc::tcflag_t = 0x2000_0000;
    assert_eq!(before.c_iflag, after.c_iflag, "input modes restored");
    assert_eq!(before.c_oflag, after.c_oflag, "output modes restored");
    assert_eq!(
        before.c_lflag & !PENDIN,
        after.c_lflag & !PENDIN,
        "local modes restored"
    );
}

fn probe_config(budget_ms: u64) -> TerminalConfig {
    TerminalConfig::default().with_probe_budget(Duration::from_millis(budget_ms))
}

fn open_with_plan(
    pty: &Pty,
    config: TerminalConfig,
    plan: ProbePlan,
) -> Result<TerminalOwner, TerminalError> {
    let service = spawn_probe_service(pty.master, plan);
    let result = TerminalOwner::from_fds(pty.slave, pty.slave, config);
    service.join().expect("probe service");
    result
}

/// Fake direct terminal for full-frame surface tests. It drains the PTY,
/// records every byte, and answers the first `a=T` handshake according to the
/// selected mode.
struct SurfaceTerminal {
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<SurfaceReplyState>>,
    handle: Option<thread::JoinHandle<()>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SurfaceReply {
    Ok,
    Negative,
    Silent,
}

struct SurfaceReplyState {
    wire: Vec<u8>,
    reply: SurfaceReply,
    answered: usize,
}

impl SurfaceTerminal {
    fn spawn(master: RawFd, image_id: u32, reply: SurfaceReply) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(SurfaceReplyState {
            wire: Vec::new(),
            reply,
            answered: 0,
        }));
        let reader_stop = Arc::clone(&stop);
        let reader_state = Arc::clone(&state);
        let handle = thread::spawn(move || {
            let marker = b"\x1b_Ga=T,".to_vec();
            let mut seen = 0;
            let mut wire = Vec::new();
            while !reader_stop.load(Ordering::SeqCst) {
                let chunk = read_some(master, Duration::from_millis(2));
                if chunk.is_empty() {
                    continue;
                }
                wire.extend_from_slice(&chunk);
                reader_state
                    .lock()
                    .expect("reply state")
                    .wire
                    .extend_from_slice(&chunk);
                let now = count(&wire, &marker);
                while seen < now {
                    seen += 1;
                    let mut state = reader_state.lock().expect("reply state");
                    match state.reply {
                        SurfaceReply::Silent => {}
                        SurfaceReply::Ok => {
                            write_master(master, format!("\x1b_Gi={image_id};OK\x1b\\").as_bytes());
                        }
                        SurfaceReply::Negative => write_master(
                            master,
                            format!("\x1b_Gi={image_id};EINVAL: surface rejected\x1b\\").as_bytes(),
                        ),
                    }
                    state.answered += 1;
                }
            }
        });
        Self {
            stop,
            state,
            handle: Some(handle),
        }
    }

    fn wire(&self) -> Vec<u8> {
        self.state.lock().expect("reply state").wire.clone()
    }

    fn wait_for_frame(&self, timeout: Duration) -> Vec<u8> {
        let deadline = Instant::now() + timeout;
        loop {
            let wire = self.wire();
            if contains(&wire, b"\x1b_Ga=T") {
                // Give the drainer a moment to record the trailing chunks.
                thread::sleep(Duration::from_millis(20));
                return self.wire();
            }
            assert!(Instant::now() < deadline, "surface frame was never written");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn stop(mut self) -> Vec<u8> {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            handle.join().expect("fake surface terminal");
        }
        self.wire()
    }
}

/// Concatenate the base64 payload of the full frame that starts with `prefix`.
fn full_frame_payload(wire: &[u8], prefix: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut active = false;
    for payload in kitty_payloads(wire) {
        let Some(separator) = payload.iter().position(|byte| *byte == b';') else {
            continue;
        };
        let control = &payload[..separator];
        if !active {
            if control.starts_with(prefix) {
                active = true;
                out.extend_from_slice(payload_data(&payload));
            }
        } else if control.starts_with(b"m=") {
            out.extend_from_slice(payload_data(&payload));
        } else {
            break;
        }
    }
    out
}

fn rgb_surface(width: u32, height: u32) -> Vec<u8> {
    let mut data = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            data.extend_from_slice(&[
                (x * 17 + y) as u8,
                (y * 31 + x * 3) as u8,
                (x * y + 11) as u8,
            ]);
        }
    }
    data
}

fn rgba_surface(width: u32, height: u32) -> Vec<u8> {
    let mut data = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            data.extend_from_slice(&[
                (x * 9) as u8,
                (y * 13) as u8,
                (x + y) as u8,
                if (x + y) % 5 == 0 { 64 } else { 200 },
            ]);
        }
    }
    data
}

fn probe_failure(err: TerminalError) -> ProbeFailureKind {
    match err {
        TerminalError::Probe(err) => err.kind,
        other => panic!("expected probe failure, got {other:?}"),
    }
}

/// A syntactically valid PNG header plus filler. The terminal owner only
/// validates the signature and bounds; rasterization belongs to the renderer.
fn fake_png(len: usize, marker: u8) -> Vec<u8> {
    assert!(len >= 24);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.resize(len, marker);
    png[12..16].copy_from_slice(b"IHDR");
    png
}

fn fake_png_with_raster(width: u32, height: u32, len: usize, marker: u8) -> Vec<u8> {
    let mut png = fake_png(len, marker);
    png[16..20].copy_from_slice(&width.to_be_bytes());
    png[20..24].copy_from_slice(&height.to_be_bytes());
    png
}

/// Payload of every APC sequence in the captured stream, in order.
fn kitty_payloads(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut payloads = Vec::new();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'_' && bytes[i + 2] == b'G' {
            let start = i + 3;
            match bytes[start..]
                .windows(2)
                .position(|window| window == b"\x1b\\")
            {
                Some(offset) => {
                    payloads.push(bytes[start..start + offset].to_vec());
                    i = start + offset + 2;
                }
                None => break,
            }
        } else {
            i += 1;
        }
    }
    payloads
}

fn payload_data(payload: &[u8]) -> &[u8] {
    let separator = payload
        .iter()
        .position(|byte| *byte == b';')
        .expect("payload separator");
    &payload[separator + 1..]
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn count(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .filter(|window| *window == needle)
        .count()
}

#[test]
fn probe_success_reports_geometry_and_retains_keys() {
    let pty = Pty::open(80, 24);
    let before = get_termios(pty.slave);
    let config = probe_config(400);
    let mut owner = open_with_plan(&pty, config, ProbePlan::Success).expect("probe succeeds");

    let entered = drain(pty.master);
    assert!(contains(&entered, b"\x1b[?1049h"));
    assert!(contains(&entered, b"\x1b[?1006h\x1b[?1000h"));
    assert!(contains(&entered, b"\x1b[?25l"));

    let geometry = owner.geometry();
    assert_eq!(geometry.cols(), 80);
    assert_eq!(geometry.rows(), 24);
    assert_eq!(geometry.content_rows(), 23);
    assert_eq!(geometry.cell(), CellPixels::new(16, 32).unwrap());
    assert_eq!(geometry.cell().width(), 16);
    assert_eq!(geometry.cell().height(), 32);
    assert_eq!(geometry.status_rows(), 1);
    assert_eq!(geometry.physical_size(), (1280, 736));
    assert_eq!(geometry.css_size(), (640.0, 368.0));
    assert_eq!(geometry.scale(), 2.0);

    let batch = owner
        .poll_input(Duration::from_millis(0))
        .expect("poll")
        .expect("probe-time key retained");
    assert!(!batch.is_empty());
    assert_eq!(
        batch,
        InputBatch {
            bytes: b"j".to_vec(),
            interrupt: false,
        }
    );
    assert_eq!(owner.probe_report().cell, CellPixels::new(16, 32).unwrap());
    let _environment = owner.environment();

    owner.finish().expect("finish");
    let cleanup = drain(pty.master);
    assert!(contains(&cleanup, b"\x1b[?1000l\x1b[?1006l"));
    assert!(contains(&cleanup, b"\x1b[?25h\x1b[?1049l"));
    assert_modes_restored(&before, &get_termios(pty.slave));
}

#[test]
fn geometry_maps_content_cells_to_css_centers() {
    let geometry = Geometry::compute(80, 24, CellPixels::new(16, 32).unwrap(), 1).unwrap();
    assert_eq!(geometry.content_cell_center(0, 0), Some((4.0, 8.0)));
    assert_eq!(geometry.content_cell_center(79, 22), Some((636.0, 360.0)));
    assert_eq!(geometry.content_cell_center(80, 0), None);
    assert_eq!(geometry.content_cell_center(0, 23), None);
}

#[test]
fn reprobe_cell_measures_again_and_retains_keys() {
    let pty = Pty::open(80, 24);
    let mut owner = open_with_plan(&pty, probe_config(400), ProbePlan::Success).expect("probe");
    let _ = owner
        .poll_input(Duration::from_millis(0))
        .expect("probe key");
    let _ = drain(pty.master);

    let service = spawn_reply(pty.master, b"k\x1b[6;53;26t".to_vec());
    let cell = owner.reprobe_cell().expect("cell reprobe");
    service.join().expect("reprobe service");
    assert_eq!(cell, CellPixels::new(26, 53).unwrap());

    let batch = owner
        .poll_input(Duration::from_millis(0))
        .expect("poll")
        .expect("key retained during reprobe");
    assert_eq!(batch.bytes, b"k".to_vec());

    let cols = owner.geometry().cols();
    let rows = owner.geometry().rows();
    let geometry = owner.resize_with_cell(cols, rows, cell).expect("new cell");
    assert_eq!(geometry.cell(), CellPixels::new(26, 53).unwrap());
    owner.finish().expect("finish");
}

#[test]
fn probe_timeout_is_deterministic_and_restores_modes() {
    let pty = Pty::open(80, 24);
    let before = get_termios(pty.slave);
    let started = Instant::now();
    let err = open_with_plan(&pty, probe_config(70), ProbePlan::Timeout).expect_err("timeout");
    assert_eq!(probe_failure(err), ProbeFailureKind::Timeout);
    assert!(started.elapsed() >= Duration::from_millis(60));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_modes_restored(&before, &get_termios(pty.slave));
}

#[test]
fn probe_unexpected_reply_is_rejected() {
    let pty = Pty::open(80, 24);
    let before = get_termios(pty.slave);
    let err =
        open_with_plan(&pty, probe_config(300), ProbePlan::MalformedCell).expect_err("unexpected");
    assert_eq!(probe_failure(err), ProbeFailureKind::UnexpectedReply);
    assert_modes_restored(&before, &get_termios(pty.slave));
}

#[test]
fn probe_incomplete_reply_is_rejected() {
    let pty = Pty::open(80, 24);
    let before = get_termios(pty.slave);
    let err =
        open_with_plan(&pty, probe_config(70), ProbePlan::IncompleteCell).expect_err("incomplete");
    assert_eq!(probe_failure(err), ProbeFailureKind::IncompleteReply);
    assert_modes_restored(&before, &get_termios(pty.slave));
}

#[test]
fn probe_missing_geometry_is_rejected() {
    let pty = Pty::open(80, 24);
    let before = get_termios(pty.slave);
    let err =
        open_with_plan(&pty, probe_config(70), ProbePlan::GraphicsOnly).expect_err("no geometry");
    assert_eq!(probe_failure(err), ProbeFailureKind::MissingGeometry);
    assert_modes_restored(&before, &get_termios(pty.slave));
}

#[test]
fn probe_explicit_graphics_negative_is_rejected() {
    let pty = Pty::open(80, 24);
    let before = get_termios(pty.slave);
    let err =
        open_with_plan(&pty, probe_config(300), ProbePlan::GraphicsError).expect_err("unsupported");
    assert_eq!(probe_failure(err), ProbeFailureKind::UnsupportedGraphics);
    assert_modes_restored(&before, &get_termios(pty.slave));
}

#[test]
fn frame_uses_one_image_chunks_and_preserves_cursor() {
    let pty = Pty::open(80, 24);
    let config = probe_config(400).with_chunk_bytes(4000);
    let mut owner = open_with_plan(&pty, config, ProbePlan::Success).expect("probe");
    let image_id = owner.image_id();
    let _ = drain(pty.master);

    assert!(matches!(
        owner.present(b"not a png"),
        Err(TerminalError::InvalidPng)
    ));

    let png = fake_png(9000, 7);
    let (stats, wire) = present_captured(&mut owner, pty.master, &png);
    let encoded = base64_encode(&png);
    assert_eq!(stats.png_bytes, 9000);
    assert_eq!(stats.encoded_bytes, encoded.len());
    assert_eq!(stats.chunks, encoded.len().div_ceil(4000));
    assert!(contains(&wire, b"\x1b7\x1b[H\x1b_Ga=T,f=100,i="));
    assert!(contains(&wire, b",q=2,C=1,c=80,r=23,m=1;"));
    assert_eq!(count(&wire, b"\x1b_Gm=1;"), stats.chunks - 2);
    assert_eq!(count(&wire, b"\x1b_Gm=0;"), 1);
    let last_chunk = wire
        .windows(2)
        .rposition(|window| window == b"\x1b\\")
        .expect("last chunk terminator");
    let tail = &wire[last_chunk + 2..];
    assert!(
        contains(tail, b"\x1b8"),
        "frame restores cursor after last chunk"
    );

    let payloads = kitty_payloads(&wire);
    assert_eq!(payloads.len(), stats.chunks);
    let mut joined = Vec::new();
    for (index, payload) in payloads.iter().enumerate() {
        let data = payload_data(payload);
        assert!(data.len() <= 4000);
        if index > 0 {
            assert!(payload.starts_with(b"m="));
        }
        joined.extend_from_slice(data);
    }
    assert_eq!(joined, encoded);

    assert!(contains(&wire, format!("i={image_id},").as_bytes()));
    owner.finish().expect("finish");
}

#[test]
fn direct_probe_accepts_only_positive_ghostty_14_xtversion() {
    for (plan, expected) in [
        (ProbePlan::SuccessXtversion, true),
        (ProbePlan::OldXtversion, false),
        (ProbePlan::ForeignXtversion, false),
        (ProbePlan::Success, false),
    ] {
        let pty = Pty::open(80, 24);
        let mut owner = open_with_plan(
            &pty,
            probe_config(400).with_environment(ghostty_terminfo_env()),
            plan,
        )
        .expect("probe");
        assert_eq!(
            owner.frame_editing_supported(),
            expected,
            "capability for {plan:?}"
        );

        let first = fake_png_with_raster(1280, 736, 9000, 1);
        let second = fake_png_with_raster(1280, 736, 9000, 2);
        let (_, first_wire) = present_captured(&mut owner, pty.master, &first);
        let (_, second_wire) = present_captured(&mut owner, pty.master, &second);
        assert!(contains(&first_wire, b"a=T,f=100"));
        assert_eq!(
            contains(&second_wire, b"a=f"),
            expected,
            "steady wire for {plan:?}"
        );
        assert_eq!(contains(&second_wire, b"a=T"), !expected, "{plan:?}");
        owner.finish().expect("finish");
    }
}

#[test]
fn split_xtversion_during_probe_is_consumed_and_key_is_retained() {
    let pty = Pty::open(80, 24);
    let mut owner = open_with_plan(
        &pty,
        probe_config(400).with_environment(ghostty_terminfo_env()),
        ProbePlan::SplitXtversion,
    )
    .expect("probe");
    assert!(owner.frame_editing_supported());
    assert_eq!(
        owner
            .terminal_identity()
            .map(|identity| identity.describe()),
        Some("ghostty 1.4.0".to_string())
    );
    let batch = owner
        .poll_input(Duration::from_millis(0))
        .expect("poll")
        .expect("probe-time key retained");
    assert_eq!(batch.bytes, b"j");
    owner.finish().expect("finish");
}

#[test]
fn xtversion_prefix_during_probe_is_carried_into_live_input() {
    let pty = Pty::open(80, 24);
    let mut owner = open_with_plan(
        &pty,
        probe_config(400).with_environment(ghostty_terminfo_env()),
        ProbePlan::PrefixXtversion,
    )
    .expect("valid cell and Kitty replies succeed the probe");
    // The startup budget ended with a complete cell/Kitty answer and no
    // identity, so the session keeps full frames.
    assert!(!owner.frame_editing_supported());
    // The incomplete DCS prefix was consumed by the probe, not delivered.
    assert!(
        owner
            .poll_input(Duration::from_millis(0))
            .expect("poll")
            .is_none(),
        "an incomplete protocol prefix is not a key"
    );

    // Complete the reply now that the owner exists, then append an ordinary
    // key. Only the key may be delivered, and the late identity must not
    // upgrade the already-negotiated frame path.
    write_master(pty.master, b"ostty 1.4.0\x1b\\j");
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut batch = InputBatch::default();
    while Instant::now() < deadline && batch.bytes.is_empty() {
        if let Some(next) = owner.poll_input(Duration::from_millis(50)).expect("poll") {
            batch = next;
        }
    }
    assert_eq!(batch.bytes, b"j");
    assert!(!batch.interrupt);
    assert!(
        !owner.frame_editing_supported(),
        "a reply finishing after startup must not upgrade the frame path"
    );
    owner.finish().expect("finish");
}

#[test]
fn late_xtversion_reply_is_consumed_without_upgrading_or_losing_keys() {
    let pty = Pty::open(80, 24);
    let mut owner = open_with_plan(
        &pty,
        probe_config(200).with_environment(ghostty_terminfo_env()),
        ProbePlan::Success,
    )
    .expect("probe");
    assert!(!owner.frame_editing_supported());
    let _ = drain(pty.master);

    write_master(pty.master, b"\x1bP>|ghostty 1.4.0\x1b\\j");
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut batch = InputBatch::default();
    while Instant::now() < deadline && batch.bytes.is_empty() {
        if let Some(next) = owner.poll_input(Duration::from_millis(50)).expect("poll") {
            batch = next;
        }
    }
    assert_eq!(batch.bytes, b"j");
    assert!(!batch.interrupt);
    assert!(
        !owner.frame_editing_supported(),
        "a late reply must not silently change the negotiated frame path"
    );
    owner.finish().expect("finish");
}

#[test]
fn multiple_frames_replace_one_image_id() {
    let pty = Pty::open(50, 20);
    let mut owner = open_with_plan(
        &pty,
        probe_config(400).with_frame_editing(false),
        ProbePlan::Success,
    )
    .expect("probe");
    let image_id = owner.image_id();
    let _ = drain(pty.master);

    let first = fake_png(300, 1);
    let second = fake_png(700, 2);
    let (_first_stats, first_wire) = present_captured(&mut owner, pty.master, &first);
    let (_second_stats, second_wire) = present_captured(&mut owner, pty.master, &second);

    let header = format!("a=T,f=100,i={image_id},");
    assert!(contains(&first_wire, header.as_bytes()));
    assert!(contains(&second_wire, header.as_bytes()));
    assert_eq!(count(&first_wire, header.as_bytes()), 1);
    assert_eq!(count(&second_wire, header.as_bytes()), 1);
    assert_eq!(
        count(&second_wire, b"a=d,d=I,"),
        0,
        "no delete between frames"
    );

    let first_payload: Vec<u8> = kitty_payloads(&first_wire)
        .iter()
        .flat_map(|payload| payload_data(payload).to_vec())
        .collect();
    let second_payload: Vec<u8> = kitty_payloads(&second_wire)
        .iter()
        .flat_map(|payload| payload_data(payload).to_vec())
        .collect();
    assert_eq!(first_payload, base64_encode(&first));
    assert_eq!(second_payload, base64_encode(&second));
    assert_ne!(first_payload, second_payload);

    owner.finish().expect("finish");
    let cleanup = drain(pty.master);
    assert_eq!(
        count(
            &cleanup,
            format!("\x1b_Ga=d,d=I,i={image_id},q=2\x1b\\").as_bytes()
        ),
        1
    );
}

#[test]
fn steady_frame_edits_overwrite_base_frame_without_replacing_placement() {
    let pty = Pty::open(80, 24);
    let mut owner = open_with_plan(
        &pty,
        probe_config(400).with_frame_editing(true),
        ProbePlan::Success,
    )
    .expect("probe");
    assert!(owner.frame_editing_supported());
    let image_id = owner.image_id();
    let _ = drain(pty.master);

    let first = fake_png_with_raster(1280, 736, 9000, 1);
    let (_, first_wire) = present_captured(&mut owner, pty.master, &first);
    assert!(contains(&first_wire, b"a=T,f=100"));
    assert!(contains(&first_wire, b",C=1,c=80,r=23,"));

    let second = fake_png_with_raster(1280, 736, 9000, 2);
    let (second_stats, second_wire) = present_captured(&mut owner, pty.master, &second);
    assert!(!contains(&second_wire, b"a=T"));
    assert!(!contains(&second_wire, b"a=d"));
    assert!(!contains(&second_wire, b"p=1"));
    assert!(!contains(&second_wire, b"U=1"));
    assert!(!contains(&second_wire, b"C=1"));
    assert!(!contains(&second_wire, b",c=80,r=23"));
    assert!(contains(
        &second_wire,
        format!("\x1b_Ga=f,f=100,i={image_id},r=1,X=1,q=2,m=1;").as_bytes()
    ));
    assert_eq!(
        count(&second_wire, b"\x1b_Ga=f,m=1;"),
        second_stats.chunks - 2
    );
    assert_eq!(count(&second_wire, b"\x1b_Ga=f,m=0;"), 1);

    let payload: Vec<u8> = kitty_payloads(&second_wire)
        .iter()
        .flat_map(|payload| payload_data(payload).to_vec())
        .collect();
    let decoded = base64_decode(&payload);
    assert!(decoded.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(decoded, second);

    // A changed raster at the same cell geometry must re-place the image.
    let resized_raster = fake_png_with_raster(1200, 700, 9000, 3);
    let (_, raster_wire) = present_captured(&mut owner, pty.master, &resized_raster);
    assert!(contains(&raster_wire, b"a=T,f=100"));
    assert!(contains(&raster_wire, b",C=1,c=80,r=23,"));

    let same_raster = fake_png_with_raster(1200, 700, 9000, 4);
    let (_, edit_wire) = present_captured(&mut owner, pty.master, &same_raster);
    assert!(!contains(&edit_wire, b"a=T"));
    assert!(contains(&edit_wire, b"a=f,f=100"));

    // A grid resize changes the placement and must bootstrap again.
    owner.resize(40, 12).expect("resize");
    let (_, resized_wire) = present_captured(
        &mut owner,
        pty.master,
        &fake_png_with_raster(640, 352, 4000, 5),
    );
    assert!(contains(&resized_wire, b"a=T,f=100"));
    assert!(contains(&resized_wire, b",C=1,c=40,r=11,"));

    owner.finish().expect("finish");
}

#[test]
fn status_row_uses_last_row_and_strips_controls() {
    let pty = Pty::open(80, 24);
    let mut owner = open_with_plan(&pty, probe_config(400), ProbePlan::Success).expect("probe");
    let _ = drain(pty.master);

    owner.paint_status("hello\x1b[31mworld\n").expect("status");
    let wire = drain(pty.master);
    assert!(contains(&wire, b"\x1b7\x1b[24;1H\x1b[2Khelloworld\x1b8"));
    assert!(!contains(&wire, b"\x1b[31m"), "document controls stripped");

    owner.paint_status("abcdefghij").expect("status truncate");
    let wire = drain(pty.master);
    assert!(contains(&wire, "abcdefghij".as_bytes()));
    owner
        .paint_status(&"x".repeat(100))
        .expect("status truncate long");
    let wire = drain(pty.master);
    let expected = format!("{}…", "x".repeat(79));
    assert!(contains(&wire, expected.as_bytes()));
    owner.finish().expect("finish");
}

#[test]
fn resize_recomputes_and_rejects_impossible_geometry() {
    let pty = Pty::open(80, 24);
    let mut owner = open_with_plan(&pty, probe_config(400), ProbePlan::Success).expect("probe");
    let _ = drain(pty.master);

    let geometry = owner.resize(40, 12).expect("resize");
    assert_eq!(geometry.cols(), 40);
    assert_eq!(geometry.rows(), 12);
    assert_eq!(geometry.content_rows(), 11);
    assert_eq!(geometry.physical_size(), (640, 352));
    assert_eq!(geometry.css_size(), (320.0, 176.0));

    let too_small = owner.resize(40, 1);
    assert!(matches!(too_small, Err(TerminalError::Geometry(_))));
    assert_eq!(owner.geometry().rows(), 12, "failed resize rolls back");

    set_winsize(pty.slave, 60, 18);
    let refreshed = owner
        .refresh_size()
        .expect("refresh")
        .expect("grid changed");
    assert_eq!(refreshed.cols(), 60);
    assert_eq!(refreshed.rows(), 18);
    assert!(owner.refresh_size().expect("refresh").is_none());
    owner.resize(40, 12).expect("resize back");

    owner
        .present(&fake_png(64, 3))
        .expect("present after resize");
    let wire = drain(pty.master);
    assert!(contains(&wire, b",q=2,C=1,c=40,r=11,m=0;"));
    owner.finish().expect("finish");
}

#[test]
fn cleanup_runs_after_interrupt_and_handled_error() {
    let pty = Pty::open(60, 18);
    let before = get_termios(pty.slave);
    let mut owner = open_with_plan(&pty, probe_config(400), ProbePlan::Success).expect("probe");
    let image_id = owner.image_id();
    let _ = owner
        .poll_input(Duration::from_millis(0))
        .expect("probe key");
    let _ = drain(pty.master);

    owner.present(&fake_png(200, 4)).expect("present");
    let _ = drain(pty.master);

    write_master(pty.master, b"\x03");
    let batch = owner
        .poll_input(Duration::from_millis(300))
        .expect("poll")
        .expect("interrupt");
    assert!(batch.interrupt);
    assert!(batch.bytes.is_empty());

    owner.finish().expect("finish after interrupt");
    let cleanup = drain(pty.master);
    assert!(contains(
        &cleanup,
        format!("\x1b_Ga=d,d=I,i={image_id},q=2\x1b\\").as_bytes()
    ));
    assert!(contains(&cleanup, b"\x1b[?1000l\x1b[?1006l"));
    assert!(contains(&cleanup, b"\x1b[?25h"));
    assert!(contains(&cleanup, b"\x1b[?1049l"));
    assert_modes_restored(&before, &get_termios(pty.slave));
    drop(owner);
    drop(pty);

    // Handled error path: a frame above the configured bound fails before any
    // Kitty write, and the same owner still cleans up.
    let pty = Pty::open(60, 18);
    let before = get_termios(pty.slave);
    let config = probe_config(400).with_png_limit(32);
    let mut owner = open_with_plan(&pty, config, ProbePlan::Success).expect("probe");
    let _ = owner
        .poll_input(Duration::from_millis(0))
        .expect("probe key");
    let _ = drain(pty.master);
    let err = owner.present(&fake_png(64, 5)).expect_err("too large");
    assert!(matches!(err, TerminalError::FrameTooLarge { .. }));
    assert_eq!(count(&drain(pty.master), b"a=T"), 0);
    owner.finish().expect("finish after error");
    let cleanup = drain(pty.master);
    assert!(contains(&cleanup, b"\x1b[?1000l\x1b[?1006l"));
    assert!(contains(&cleanup, b"\x1b[?25h"));
    assert!(contains(&cleanup, b"\x1b[?1049l"));
    assert_modes_restored(&before, &get_termios(pty.slave));
    assert!(matches!(
        owner.paint_status("late"),
        Err(TerminalError::Finished)
    ));
}

fn open_two_frame(pty: &Pty, config: TerminalConfig) -> (TerminalOwner, TwoFrameTerminal, u32) {
    let owner = open_with_plan(pty, config, ProbePlan::Success).expect("probe");
    let _ = drain(pty.master);
    let image_id = owner.image_id();
    (
        owner,
        TwoFrameTerminal::spawn(pty.master, image_id),
        image_id,
    )
}

fn full_frame_png() -> Vec<u8> {
    fake_png_with_raster(1280, 736, 9000, 9)
}

#[test]
fn two_frame_scroll_alternates_slots_and_checks_patch_rectangle() {
    let pty = Pty::open(80, 24);
    let (mut owner, terminal, image_id) =
        open_two_frame(&pty, probe_config(2_000).with_frame_editing(true));

    let first = full_frame_png();
    owner
        .present_two_frame(&first)
        .expect("bootstrap two frames");
    let init_wire = terminal.wire();
    assert!(contains(&init_wire, b"a=T,f=100"));
    assert_eq!(count(&init_wire, b"a=f,f=100"), 1);
    assert!(contains(
        &init_wire,
        format!("a=f,f=100,i={image_id},c=1,X=1,s=1280,v=736").as_bytes()
    ));
    assert!(owner.two_frame_ready());

    let strip = opaque_strip(1280, 16, |x, y| {
        [(x % 251) as u8, (y * 13) as u8, ((x + y) % 253) as u8]
    });
    let after_init = terminal.wire().len();
    let outcome = owner
        .present_scroll(ScrollPatch {
            strip_png: &strip,
            dest_y: 720,
            delta_y: 16,
        })
        .expect("down shift");
    let ScrollOutcome::Presented(stats) = outcome else {
        panic!("expected a presented scroll, got {outcome:?}");
    };
    assert!(!stats.full_frame);
    assert_eq!(stats.png_bytes, strip.len());
    let all_first = wait_for_wire(&terminal, format!("a=a,i={image_id},c=2").as_bytes());
    let first_update = all_first[after_init..].to_vec();
    let compose_up = format!("a=c,i={image_id},r=1,c=2,w=1280,h=720,X=0,Y=16,x=0,y=0,C=1,q=0");
    let patch_up = format!("a=f,f=24,i={image_id},r=2,x=0,y=720,s=1280,v=16,o=z,X=1,q=0");
    let select_two = format!("a=a,i={image_id},c=2");
    let compose_at = first_update
        .windows(compose_up.len())
        .position(|window| window == compose_up.as_bytes())
        .expect("compose command");
    let patch_at = first_update
        .windows(patch_up.len())
        .position(|window| window == patch_up.as_bytes())
        .expect("patch command");
    let select_at = first_update
        .windows(select_two.len())
        .position(|window| window == select_two.as_bytes())
        .expect("select command");
    assert!(compose_at < patch_at, "compose before patch");
    assert!(patch_at < select_at, "patch before select");
    assert!(!contains(&first_update, b"a=T"));
    assert!(!contains(&first_update, b"p=1"));
    assert!(!contains(&first_update, b"U=1"));
    assert_eq!(count(&first_update, b"a=a,"), 1);

    let raw_pixels: Vec<u8> = (0..16)
        .flat_map(|y| {
            (0..1280).flat_map(move |x| [(x % 251) as u8, (y * 13) as u8, ((x + y) % 253) as u8])
        })
        .collect();
    let compressed = patch_payload(&first_update, 2);
    let decoded = base64_decode(&compressed);
    assert_eq!(inflate(&decoded), raw_pixels);

    let strip_back = opaque_strip(1280, 16, |x, y| {
        [
            (255 - x % 251) as u8,
            (y * 7) as u8,
            ((x * 3 + y) % 253) as u8,
        ]
    });
    let before_back = terminal.wire().len();
    let outcome = owner
        .present_scroll(ScrollPatch {
            strip_png: &strip_back,
            dest_y: 0,
            delta_y: -16,
        })
        .unwrap_or_else(|err| panic!("up shift: {err:?}"));
    assert!(matches!(outcome, ScrollOutcome::Presented(_)));
    let all_second = wait_for_wire(&terminal, format!("a=a,i={image_id},c=1").as_bytes());
    let second_update = all_second[before_back..].to_vec();
    assert!(contains(
        &second_update,
        format!("a=c,i={image_id},r=2,c=1,w=1280,h=720,X=0,Y=0,x=0,y=16,C=1,q=0").as_bytes()
    ));
    assert!(contains(
        &second_update,
        format!("a=f,f=24,i={image_id},r=1,x=0,y=0,s=1280,v=16,o=z,X=1,q=0").as_bytes()
    ));
    assert!(contains(
        &second_update,
        format!("a=a,i={image_id},c=1").as_bytes()
    ));
    assert!(!contains(&second_update, b"a=T"));

    owner.finish().expect("finish");
    terminal.stop();
}

#[test]
fn two_frame_scroll_retains_input_and_bounds_missing_reply() {
    let pty = Pty::open(80, 24);
    let (mut owner, terminal, image_id) =
        open_two_frame(&pty, probe_config(120).with_frame_editing(true));
    owner
        .present_two_frame(&full_frame_png())
        .expect("bootstrap");
    let strip = opaque_strip(1280, 16, |x, y| [x as u8, y as u8, 0x40]);

    terminal.set(|state| {
        state.silent_compose = true;
        state.key_on_compose = Some(b'j');
    });
    let started = Instant::now();
    let err = owner
        .present_scroll(ScrollPatch {
            strip_png: &strip,
            dest_y: 720,
            delta_y: 16,
        })
        .expect_err("missing compose reply");
    assert!(matches!(err, TerminalError::Protocol(_)), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!owner.two_frame_ready());
    let batch = owner
        .poll_input(Duration::from_millis(0))
        .expect("poll")
        .expect("key typed while waiting");
    assert_eq!(batch.bytes, b"j");

    // Recovery is a clean full bootstrap, never a reuse of uncertain slots.
    terminal.set(|state| state.silent_compose = false);
    let before = terminal.wire().len();
    owner.present_two_frame(&full_frame_png()).expect("recover");
    let recovery = terminal.wire()[before..].to_vec();
    assert!(contains(&recovery, b"a=T,f=100"));
    assert!(contains(
        &recovery,
        format!("a=f,f=100,i={image_id},c=1,X=1,s=1280,v=736").as_bytes()
    ));
    owner.finish().expect("finish");
    terminal.stop();
}

#[test]
fn two_frame_protocol_failures_never_select_and_force_full_recovery() {
    let pty = Pty::open(80, 24);
    let (mut owner, terminal, image_id) =
        open_two_frame(&pty, probe_config(400).with_frame_editing(true));
    owner
        .present_two_frame(&full_frame_png())
        .expect("bootstrap");
    let strip = opaque_strip(1280, 16, |x, y| [x as u8, y as u8, 0x10]);

    terminal.set(|state| state.fail_compose = true);
    let before = terminal.wire().len();
    let err = owner
        .present_scroll(ScrollPatch {
            strip_png: &strip,
            dest_y: 720,
            delta_y: 16,
        })
        .expect_err("rejected compose");
    assert!(matches!(err, TerminalError::Protocol(_)), "{err:?}");
    let rejected = terminal.wire()[before..].to_vec();
    assert!(!contains(&rejected, b"a=a,"), "never select after failure");
    assert!(!owner.two_frame_ready());

    terminal.set(|state| state.fail_compose = false);
    let before = terminal.wire().len();
    owner
        .present_two_frame(&full_frame_png())
        .expect("recover compose failure");
    let recovery = terminal.wire()[before..].to_vec();
    assert!(contains(&recovery, b"a=T,f=100"));
    assert!(contains(
        &recovery,
        format!("a=f,f=100,i={image_id},c=1,X=1,s=1280,v=736").as_bytes()
    ));

    // A rejected patch happens after a successful compose but still must not
    // select the hidden frame.
    terminal.set(|state| state.fail_patch = true);
    let before = terminal.wire().len();
    let err = owner
        .present_scroll(ScrollPatch {
            strip_png: &strip,
            dest_y: 720,
            delta_y: 16,
        })
        .expect_err("rejected patch");
    assert!(matches!(err, TerminalError::Protocol(_)), "{err:?}");
    let rejected = terminal.wire()[before..].to_vec();
    assert!(contains(&rejected, b"a=c,"));
    assert!(
        !contains(&rejected, b"a=a,"),
        "never select after patch failure"
    );
    assert!(!owner.two_frame_ready());

    terminal.set(|state| state.fail_patch = false);
    let before = terminal.wire().len();
    owner
        .present_two_frame(&full_frame_png())
        .expect("recover patch failure");
    let recovery = terminal.wire()[before..].to_vec();
    assert!(contains(&recovery, b"a=T,f=100"));
    owner.finish().expect("finish");
    terminal.stop();
}

#[test]
fn two_frame_invalid_geometry_writes_nothing_and_recovers() {
    let pty = Pty::open(80, 24);
    let (mut owner, terminal, _image_id) =
        open_two_frame(&pty, probe_config(400).with_frame_editing(true));
    owner
        .present_two_frame(&full_frame_png())
        .expect("bootstrap");
    let strip = opaque_strip(1280, 16, |x, y| [x as u8, y as u8, 0x20]);
    let wrong = opaque_strip(640, 16, |x, y| [x as u8, y as u8, 0x20]);

    for (patch, label) in [
        (
            ScrollPatch {
                strip_png: &strip,
                dest_y: 720,
                delta_y: 0,
            },
            "zero delta",
        ),
        (
            ScrollPatch {
                strip_png: &strip,
                dest_y: 720,
                delta_y: 736,
            },
            "full viewport shift",
        ),
        (
            ScrollPatch {
                strip_png: &strip,
                dest_y: 704,
                delta_y: 16,
            },
            "wrong destination",
        ),
        (
            ScrollPatch {
                strip_png: &wrong,
                dest_y: 720,
                delta_y: 16,
            },
            "wrong strip width",
        ),
    ] {
        if !owner.two_frame_ready() {
            owner
                .present_two_frame(&full_frame_png())
                .expect("re-bootstrap");
        }
        let before = terminal.wire().len();
        let err = owner
            .present_scroll(patch)
            .expect_err("invalid geometry must be rejected");
        assert!(
            matches!(err, TerminalError::InvalidScrollPatch(_)),
            "{label}: {err:?}"
        );
        assert_eq!(terminal.wire().len(), before, "{label}: writes nothing");
        assert!(!owner.two_frame_ready(), "{label}");
    }

    let before = terminal.wire().len();
    owner
        .present_two_frame(&full_frame_png())
        .expect("recover invalid geometry");
    let recovery = terminal.wire()[before..].to_vec();
    assert!(contains(&recovery, b"a=T,f=100"));
    owner.finish().expect("finish");
    terminal.stop();
}

#[test]
fn two_frame_resize_requires_full_frame_and_bootstraps_new_identity() {
    let pty = Pty::open(80, 24);
    let (mut owner, terminal, image_id) =
        open_two_frame(&pty, probe_config(400).with_frame_editing(true));
    owner
        .present_two_frame(&full_frame_png())
        .expect("bootstrap");
    let strip = opaque_strip(1280, 16, |x, y| [x as u8, y as u8, 0x30]);

    owner.resize(40, 12).expect("resize");
    assert!(!owner.two_frame_ready());
    let before = terminal.wire().len();
    assert_eq!(
        owner
            .present_scroll(ScrollPatch {
                strip_png: &strip,
                dest_y: 720,
                delta_y: 16,
            })
            .expect("fallback"),
        ScrollOutcome::NeedsFullFrame
    );
    assert_eq!(terminal.wire().len(), before, "fallback writes nothing");

    let resized = fake_png_with_raster(640, 352, 4000, 5);
    let before = terminal.wire().len();
    owner
        .present_two_frame(&resized)
        .expect("bootstrap resized two frames");
    let recovery = terminal.wire()[before..].to_vec();
    assert!(contains(
        &recovery,
        format!("a=T,f=100,i={image_id},").as_bytes()
    ));
    assert!(contains(&recovery, b",q=2,C=1,c=40,r=11,"));
    assert!(contains(
        &recovery,
        format!("a=f,f=100,i={image_id},c=1,X=1,s=640,v=352").as_bytes()
    ));
    owner.finish().expect("finish");
    terminal.stop();
}

#[test]
fn two_frame_write_failure_clears_slots() {
    let mut pty = Pty::open(80, 24);
    let (mut owner, terminal, _image_id) =
        open_two_frame(&pty, probe_config(400).with_frame_editing(true));
    owner
        .present_two_frame(&full_frame_png())
        .expect("bootstrap");
    let strip = opaque_strip(1280, 16, |x, y| [x as u8, y as u8, 0x60]);
    let _ = terminal.stop();
    pty.close_master();

    let err = owner
        .present_scroll(ScrollPatch {
            strip_png: &strip,
            dest_y: 720,
            delta_y: 16,
        })
        .expect_err("write to a vanished terminal");
    assert!(
        matches!(err, TerminalError::Io { .. } | TerminalError::InputClosed),
        "{err:?}"
    );
    assert!(!owner.two_frame_ready());
}

#[test]
fn two_frame_unsupported_terminal_keeps_full_path() {
    let pty = Pty::open(80, 24);
    let (mut owner, terminal, _image_id) =
        open_two_frame(&pty, probe_config(400).with_frame_editing(false));
    assert!(!owner.two_frame_supported());
    let first = full_frame_png();
    owner.present_two_frame(&first).expect("full path");
    let first_wire = terminal.wire();
    assert!(contains(&first_wire, b"a=T,f=100"));
    assert!(!contains(&first_wire, b"c=1,X=1"));

    let strip = opaque_strip(1280, 16, |x, y| [x as u8, y as u8, 0x40]);
    let before = terminal.wire().len();
    assert_eq!(
        owner
            .present_scroll(ScrollPatch {
                strip_png: &strip,
                dest_y: 720,
                delta_y: 16,
            })
            .expect("unsupported fallback"),
        ScrollOutcome::NeedsFullFrame
    );
    assert_eq!(terminal.wire().len(), before);
    owner.finish().expect("finish");
    terminal.stop();
}

#[test]
fn two_frame_cleanup_after_interrupt_deletes_image_once() {
    let pty = Pty::open(80, 24);
    let (mut owner, terminal, image_id) =
        open_two_frame(&pty, probe_config(400).with_frame_editing(true));
    owner
        .present_two_frame(&full_frame_png())
        .expect("bootstrap");
    let strip = opaque_strip(1280, 16, |x, y| [x as u8, y as u8, 0x50]);
    assert!(matches!(
        owner
            .present_scroll(ScrollPatch {
                strip_png: &strip,
                dest_y: 720,
                delta_y: 16,
            })
            .unwrap_or_else(|err| panic!("scroll: {err:?}")),
        ScrollOutcome::Presented(_)
    ));

    write_master(pty.master, &[0x03]);
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut interrupt = false;
    while Instant::now() < deadline && !interrupt {
        if let Some(batch) = owner.poll_input(Duration::from_millis(50)).expect("poll") {
            interrupt = batch.interrupt;
        }
    }
    assert!(interrupt, "Ctrl+C interrupt");
    terminal.stop();
    owner.finish().expect("finish");
    let cleanup = drain(pty.master);
    assert_eq!(
        count(
            &cleanup,
            format!("\x1b_Ga=d,d=I,i={image_id},q=2\x1b\\").as_bytes()
        ),
        1
    );
}

#[test]
fn tty_identity_checks_reject_crossed_or_non_tty_descriptors() {
    let pty = Pty::open(80, 24);
    assert!(terminal::is_tty(pty.slave));
    assert!(terminal::same_tty(pty.slave, pty.slave));
    assert!(!terminal::same_tty(pty.master, pty.slave));

    let crossed = TerminalOwner::from_fds(pty.master, pty.slave, TerminalConfig::default())
        .expect_err("different devices");
    assert!(matches!(crossed, TerminalError::NotSameTerminal));

    let mut fds = [0; 2];
    // SAFETY: fds has room for two descriptors.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let piped =
        TerminalOwner::from_fds(fds[0], fds[1], TerminalConfig::default()).expect_err("not a tty");
    assert!(matches!(piped, TerminalError::NotATerminal("input")));
    // SAFETY: fds were opened by pipe.
    unsafe {
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
}

#[test]
fn geometry_rejects_oversized_raster_before_allocation() {
    let cell = CellPixels::new(4096, 4096).unwrap();
    let err = Geometry::compute(4096, 4096, cell, 0).expect_err("status rows");
    assert!(err.to_string().contains("status row"));
    let err = Geometry::compute(2000, 2000, cell, 1).expect_err("raster budget");
    assert!(err.to_string().contains("exceeds"));
}

fn base64_encode(bytes: &[u8]) -> Vec<u8> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    STANDARD.encode(bytes).into_bytes()
}

fn base64_decode(bytes: &[u8]) -> Vec<u8> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    STANDARD.decode(bytes).expect("base64 payload")
}

// ---------------------------------------------------------------------------
// Exact-pixel full-frame surface transport
// ---------------------------------------------------------------------------

fn surface_config(transport: SurfaceTransport) -> TerminalConfig {
    TerminalConfig::default()
        .with_probe_budget(Duration::from_millis(400))
        .with_surface_transport(transport)
}

fn decode_surface_png(png: &[u8]) -> (Vec<u8>, png::ColorType) {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png))
        .read_info()
        .expect("surface PNG header");
    let mut buffer = vec![0; reader.output_buffer_size().expect("png size")];
    let output = reader.next_frame(&mut buffer).expect("png frame");
    buffer.truncate(output.buffer_size());
    (buffer, output.color_type)
}

#[test]
fn zlib_rgb_surface_round_trips_exact_pixels() {
    let pty = Pty::open(80, 24);
    let mut owner = open_with_plan(
        &pty,
        surface_config(SurfaceTransport::Zlib),
        ProbePlan::Success,
    )
    .expect("owner");
    let terminal = SurfaceTerminal::spawn(pty.master, owner.image_id(), SurfaceReply::Ok);

    let data = rgb_surface(13, 7);
    let stats = owner
        .present_surface(Surface {
            width: 13,
            height: 7,
            channels: SurfaceChannels::Rgb,
            data: &data,
        })
        .expect("present rgb surface");
    assert_eq!(stats.transport, FrameTransport::ZlibRgb);
    assert!(stats.full_frame);
    assert_ne!(stats.encoded_bytes, 0);

    let wire = terminal.wait_for_frame(Duration::from_secs(2));
    let control = format!("a=T,f=24,s=13,v=7,o=z,i={}", owner.image_id());
    assert!(
        contains(&wire, control.as_bytes()),
        "missing zlib RGB control in {:?}",
        String::from_utf8_lossy(&wire)
    );
    let payload = full_frame_payload(&wire, b"a=T,f=24");
    let compressed = base64_decode(&payload);
    assert_eq!(inflate(&compressed), data, "zlib RGB decode is not exact");
    assert_eq!(owner.surface_transport(), SurfaceTransport::Zlib);
    let _ = terminal.stop();
}

#[test]
fn zlib_rgba_surface_round_trips_exact_pixels() {
    let pty = Pty::open(80, 24);
    let mut owner = open_with_plan(
        &pty,
        surface_config(SurfaceTransport::Zlib),
        ProbePlan::Success,
    )
    .expect("owner");
    let terminal = SurfaceTerminal::spawn(pty.master, owner.image_id(), SurfaceReply::Ok);

    let data = rgba_surface(9, 5);
    let stats = owner
        .present_surface(Surface {
            width: 9,
            height: 5,
            channels: SurfaceChannels::Rgba,
            data: &data,
        })
        .expect("present rgba surface");
    assert_eq!(stats.transport, FrameTransport::ZlibRgba);

    let wire = terminal.wait_for_frame(Duration::from_secs(2));
    assert!(
        contains(&wire, b"a=T,f=32,s=9,v=5,o=z,"),
        "missing zlib RGBA control in {:?}",
        String::from_utf8_lossy(&wire)
    );
    let payload = full_frame_payload(&wire, b"a=T,f=32");
    let compressed = base64_decode(&payload);
    assert_eq!(inflate(&compressed), data, "zlib RGBA decode is not exact");
    let _ = terminal.stop();
}

#[test]
fn zlib_handshake_rejection_falls_back_to_png_with_same_pixels() {
    let pty = Pty::open(80, 24);
    let mut owner = open_with_plan(
        &pty,
        surface_config(SurfaceTransport::Zlib),
        ProbePlan::Success,
    )
    .expect("owner");
    let terminal = SurfaceTerminal::spawn(pty.master, owner.image_id(), SurfaceReply::Negative);

    let data = rgb_surface(11, 4);
    let stats = owner
        .present_surface(Surface {
            width: 11,
            height: 4,
            channels: SurfaceChannels::Rgb,
            data: &data,
        })
        .expect("PNG fallback after rejection");
    assert_eq!(stats.transport, FrameTransport::Png);
    assert_eq!(owner.surface_transport(), SurfaceTransport::Png);
    assert!(stats.full_frame);

    let wire = terminal.wait_for_frame(Duration::from_secs(2));
    assert!(
        contains(&wire, b"a=d,d=I,"),
        "rejected zlib frame must be aborted before the PNG retry"
    );
    assert!(contains(&wire, b"a=T,f=100,"), "missing PNG full frame");
    let payload = full_frame_payload(&wire, b"a=T,f=100");
    let png = base64_decode(&payload);
    let (decoded, color) = decode_surface_png(&png);
    assert_eq!(color, png::ColorType::Rgb);
    assert_eq!(decoded, data, "PNG fallback pixels differ from the surface");
    let _ = terminal.stop();
}

#[test]
fn zlib_handshake_timeout_falls_back_to_png() {
    let pty = Pty::open(80, 24);
    let mut config = surface_config(SurfaceTransport::Zlib);
    config.probe_budget = Duration::from_millis(40);
    let mut owner = open_with_plan(&pty, config, ProbePlan::Success).expect("owner");
    let terminal = SurfaceTerminal::spawn(pty.master, owner.image_id(), SurfaceReply::Silent);

    let data = rgb_surface(6, 3);
    let stats = owner
        .present_surface(Surface {
            width: 6,
            height: 3,
            channels: SurfaceChannels::Rgb,
            data: &data,
        })
        .expect("PNG fallback after timeout");
    assert_eq!(stats.transport, FrameTransport::Png);
    assert_eq!(owner.surface_transport(), SurfaceTransport::Png);
    let _ = terminal.stop();
}

#[test]
fn forced_png_surface_round_trips_exact_pixels() {
    let pty = Pty::open(80, 24);
    let mut owner = open_with_plan(
        &pty,
        surface_config(SurfaceTransport::Png),
        ProbePlan::Success,
    )
    .expect("owner");
    let terminal = SurfaceTerminal::spawn(pty.master, owner.image_id(), SurfaceReply::Ok);

    let data = rgba_surface(7, 5);
    let stats = owner
        .present_surface(Surface {
            width: 7,
            height: 5,
            channels: SurfaceChannels::Rgba,
            data: &data,
        })
        .expect("present png surface");
    assert_eq!(stats.transport, FrameTransport::Png);

    let wire = terminal.wait_for_frame(Duration::from_secs(2));
    assert!(contains(&wire, b"a=T,f=100,"));
    let payload = full_frame_payload(&wire, b"a=T,f=100");
    let png = base64_decode(&payload);
    let (decoded, color) = decode_surface_png(&png);
    assert_eq!(color, png::ColorType::Rgba);
    assert_eq!(decoded, data, "PNG pixels differ from the surface");
    let _ = terminal.stop();
}

#[test]
fn surface_transport_rejects_invalid_geometry_and_lengths() {
    let pty = Pty::open(80, 24);
    let mut owner = open_with_plan(
        &pty,
        surface_config(SurfaceTransport::Zlib),
        ProbePlan::Success,
    )
    .expect("owner");

    let data = rgb_surface(4, 4);
    let err = owner
        .present_surface(Surface {
            width: 4,
            height: 4,
            channels: SurfaceChannels::Rgb,
            data: &data[..data.len() - 1],
        })
        .expect_err("short surface");
    assert!(matches!(err, TerminalError::InvalidSurface(_)), "{err:?}");

    let err = owner
        .present_surface(Surface {
            width: 0,
            height: 4,
            channels: SurfaceChannels::Rgb,
            data: &data,
        })
        .expect_err("empty surface");
    assert!(matches!(err, TerminalError::InvalidSurface(_)), "{err:?}");

    let err = owner
        .present_surface(Surface {
            width: 65_536,
            height: 1,
            channels: SurfaceChannels::Rgb,
            data: &[],
        })
        .expect_err("u16 dimensions");
    assert!(matches!(err, TerminalError::InvalidSurface(_)), "{err:?}");
}

#[test]
fn surface_png_fallback_respects_the_png_and_encoded_caps() {
    let pty = Pty::open(80, 24);
    let mut owner = open_with_plan(
        &pty,
        surface_config(SurfaceTransport::Png).with_png_limit(16),
        ProbePlan::Success,
    )
    .expect("owner");
    let data = rgb_surface(32, 16);
    let err = owner
        .present_surface(Surface {
            width: 32,
            height: 16,
            channels: SurfaceChannels::Rgb,
            data: &data,
        })
        .expect_err("png cap");
    assert!(
        matches!(
            err,
            TerminalError::FrameTooLarge {
                png_bytes: _,
                encoded_bytes: 0,
                limit: 16
            }
        ),
        "{err:?}"
    );

    let mut encoded = surface_config(SurfaceTransport::Png);
    encoded.max_encoded_bytes = 8;
    let mut encoded_owner =
        open_with_plan(&pty, encoded, ProbePlan::Success).expect("encoded owner");
    let data = rgb_surface(64, 32);
    let err = encoded_owner
        .present_surface(Surface {
            width: 64,
            height: 32,
            channels: SurfaceChannels::Rgb,
            data: &data,
        })
        .expect_err("encoded cap");
    assert!(
        matches!(
            err,
            TerminalError::FrameTooLarge {
                encoded_bytes: _,
                limit: 8,
                ..
            }
        ),
        "{err:?}"
    );
}
