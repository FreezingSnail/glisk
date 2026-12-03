//! Disposable-Ghostty transfer diagnostic.
//!
//! Runs as the foreground process of a new Ghostty window (`live.sh`). It
//! sends the headless artifacts in-band and, where the terminal accepts it,
//! through POSIX shared memory (`t=s`). Every reply and every shared-memory
//! ownership check is written to `target/wirefmt/terminal.log`.

use std::{
    collections::BTreeMap,
    ffi::CString,
    fs::{self, OpenOptions},
    io::{self, Write},
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

const ID_BASE: u32 = 6100;
const BASE_IMAGE: u32 = 7000;
const STRIP_DEST_Y: u32 = 1488;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Full,
    Strip,
    Probe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Medium {
    Direct,
    Shm,
}

struct Log {
    file: std::fs::File,
    started: Instant,
}

impl Log {
    fn new(path: &std::path::Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create log dir: {e}"))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("open log: {e}"))?;
        Ok(Self {
            file,
            started: Instant::now(),
        })
    }

    fn line(&mut self, text: &str) {
        let ms = self.started.elapsed().as_millis();
        let _ = writeln!(self.file, "[{ms:>7}ms] {text}");
        let _ = self.file.flush();
    }
}

fn stty(args: &[&str]) -> String {
    let output = std::process::Command::new("stty")
        .args(args)
        .stdin(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::null())
        .output();
    match output {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Err(_) => String::new(),
    }
}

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

fn read_meta() -> Result<BTreeMap<String, u32>, String> {
    let path = wirefmt::out_dir().join("meta.txt");
    let text = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut map = BTreeMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            map.insert(key.to_string(), value.parse().map_err(|e| format!("meta {key}: {e}"))?);
        }
    }
    for key in ["full_w", "full_h", "strip_w", "strip_h", "cols", "rows"] {
        if !map.contains_key(key) {
            return Err(format!("meta.txt missing {key}"));
        }
    }
    Ok(map)
}

fn dimensions(format: &str, meta: &BTreeMap<String, u32>, action: Action) -> (u32, u32) {
    if format == "png" {
        return (0, 0);
    }
    if matches!(action, Action::Probe) {
        return (2, 2);
    }
    match action {
        Action::Full => (meta["full_w"], meta["full_h"]),
        Action::Strip => (meta["strip_w"], meta["strip_h"]),
        Action::Probe => (2, 2),
    }
}

fn control(
    action: Action,
    medium: Medium,
    format: &str,
    id: u32,
    width: u32,
    height: u32,
    meta: &BTreeMap<String, u32>,
    more: usize,
    shm_size: usize,
) -> String {
    let f = match format {
        "png" => "f=100".to_string(),
        "rgb" | "rgb-zlib" => "f=24".to_string(),
        "rgba" | "rgba-zlib" => "f=32".to_string(),
        other => format!("f={other}"),
    };
    let dims = if format == "png" {
        String::new()
    } else {
        format!("s={width},v={height},")
    };
    let z = if format.ends_with("-zlib") { "o=z," } else { "" };
    let t = match medium {
        Medium::Direct => "",
        Medium::Shm => "t=s,",
    };
    let s = match medium {
        Medium::Shm => format!("S={shm_size},"),
        Medium::Direct => String::new(),
    };
    match action {
        Action::Full => format!(
            "\x1b_Ga=T,{f},{dims}{z}{t}{s}i={id},q=0,C=1,c={},r={},m={more};",
            meta["cols"], meta["rows"]
        ),
        Action::Strip => format!(
            "\x1b_Ga=f,{f},{dims}{z}{t}{s}i={id},r=1,X=1,q=0,x=0,y={STRIP_DEST_Y},m={more};"
        ),
        Action::Probe => format!(
            "\x1b_Ga=T,{f},{dims}{z}{t}{s}i={id},m={more};"
        ),
    }
}

fn split_reply(bytes: &[u8]) -> Option<&[u8]> {
    let start = bytes.windows(3).position(|w| w == b"\x1b_G")?;
    let rest = &bytes[start + 3..];
    let end = rest.windows(2).position(|w| w == b"\x1b\\")?;
    Some(&bytes[start..start + 3 + end + 2])
}

fn wait_reply(timeout: Duration) -> (Vec<u8>, usize, Option<String>) {
    let mut buf = [0u8; 4096];
    let mut acc = Vec::new();
    let mut reads = 0usize;
    let start = Instant::now();
    while start.elapsed() < timeout {
        // SAFETY: fd 0 is the terminal tty and buf is writable.
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            reads += 1;
            acc.extend_from_slice(&buf[..n as usize]);
            if split_reply(&acc).is_some() {
                return (acc, reads, None);
            }
        } else if n == 0 {
            std::thread::sleep(Duration::from_millis(2));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return (acc, reads, Some(err.to_string()));
        }
    }
    (acc, reads, None)
}

struct Timing {
    raw_bytes: usize,
    base64_bytes: usize,
    chunks: usize,
    framed_bytes: usize,
    write_ms: f64,
    reply_ms: Option<f64>,
    reply: Vec<u8>,
}

fn send_direct(
    out: &mut impl Write,
    log: &mut Log,
    label: &str,
    action: Action,
    format: &str,
    id: u32,
    payload: &[u8],
    meta: &BTreeMap<String, u32>,
) -> Result<Timing, String> {
    let (width, height) = dimensions(format, meta, action);
    let encoded = BASE64.encode(payload);
    let chunks = encoded.len().div_ceil(wirefmt::CHUNK_BYTES);
    let started = Instant::now();
    let mut framed = 0usize;
    for (index, chunk) in encoded.as_bytes().chunks(wirefmt::CHUNK_BYTES).enumerate() {
        let more = usize::from(index + 1 < chunks);
        let header = if index == 0 {
            control(
                action,
                Medium::Direct,
                format,
                id,
                width,
                height,
                meta,
                more,
                0,
            )
        } else {
            match action {
                Action::Full | Action::Probe => format!("\x1b_Gm={more};"),
                Action::Strip => format!("\x1b_Ga=f,m={more};"),
            }
        };
        out.write_all(header.as_bytes())
            .map_err(|e| format!("{label}: write header: {e}"))?;
        out.write_all(chunk)
            .map_err(|e| format!("{label}: write payload: {e}"))?;
        out.write_all(b"\x1b\\")
            .map_err(|e| format!("{label}: write ST: {e}"))?;
        framed += header.len() + chunk.len() + 2;
    }
    out.flush().map_err(|e| format!("{label}: flush: {e}"))?;
    let write_ms = started.elapsed().as_secs_f64() * 1000.0;
    let timeout = match (action, format) {
        (Action::Probe, _) => Duration::from_secs(5),
        (Action::Full, "rgb" | "rgba") => Duration::from_secs(30),
        (Action::Full, _) => Duration::from_secs(15),
        (Action::Strip, _) => Duration::from_secs(15),
    };
    let wait_start = Instant::now();
    let (reply_bytes, reads, read_error) = wait_reply(timeout);
    let reply_ms = split_reply(&reply_bytes).map(|_| {
        (write_ms / 1000.0 + wait_start.elapsed().as_secs_f64()) * 1000.0
    });
    let reply = split_reply(&reply_bytes).unwrap_or(&[]).to_vec();
    log.line(&format!(
        "{label}: action={action:?} format={format} id={id} raw={}B base64={}B chunks={chunks} framed={framed}B write_ms={write_ms:.3} reply_ms={} reads={reads} read_error={:?} raw_input=\"{}\" reply=\"{}\"",
        payload.len(),
        encoded.len(),
        reply_ms.map(|v| format!("{v:.3}")).unwrap_or_else(|| "<none>".to_string()),
        read_error,
        visible(&reply_bytes),
        visible(&reply)
    ));
    Ok(Timing {
        raw_bytes: payload.len(),
        base64_bytes: encoded.len(),
        chunks,
        framed_bytes: framed,
        write_ms,
        reply_ms,
        reply,
    })
}

fn shm_create(name: &str, data: &[u8]) -> Result<(), String> {
    let cname = CString::new(name).map_err(|e| format!("shm name: {e}"))?;
    // SAFETY: cname is NUL-terminated and valid for the call.
    let fd = unsafe {
        libc::shm_open(
            cname.as_ptr(),
            libc::O_CREAT | libc::O_RDWR | libc::O_EXCL,
            0o600,
        )
    };
    if fd < 0 {
        return Err(format!(
            "shm_open({name}) failed: {}",
            io::Error::last_os_error()
        ));
    }
    let result = (|| {
        // SAFETY: fd is valid and len fits off_t on this host.
        if unsafe { libc::ftruncate(fd, data.len() as libc::off_t) } != 0 {
            return Err(format!(
                "ftruncate({name}, {}) failed: {}",
                data.len(),
                io::Error::last_os_error()
            ));
        }
        if data.is_empty() {
            return Ok(());
        }
        // SAFETY: fd is a shared-memory object of at least data.len() bytes.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                data.len(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(format!("mmap({name}) failed: {}", io::Error::last_os_error()));
        }
        // SAFETY: ptr is a writable mapping of data.len() bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast::<u8>(), data.len());
        }
        // SAFETY: ptr and len match the mmap above.
        if unsafe { libc::munmap(ptr, data.len()) } != 0 {
            return Err(format!("munmap({name}) failed: {}", io::Error::last_os_error()));
        }
        Ok(())
    })();
    // SAFETY: fd came from shm_open and is closed once.
    unsafe { libc::close(fd) };
    result
}

fn shm_state_and_cleanup(name: &str) -> (String, String) {
    let cname = CString::new(name).unwrap_or_default();
    // SAFETY: cname is NUL-terminated.
    let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDWR, 0) };
    let state = if fd >= 0 {
        // SAFETY: fd is valid and closed once.
        unsafe { libc::close(fd) };
        "still-exists".to_string()
    } else {
        format!("absent({})", io::Error::last_os_error())
    };
    // SAFETY: cname is NUL-terminated; unlinking is idempotent for our name.
    let unlink = unsafe { libc::shm_unlink(cname.as_ptr()) };
    let cleanup = if unlink == 0 {
        "unlinked".to_string()
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            "already-absent".to_string()
        } else {
            format!("unlink-error({err})")
        }
    };
    (state, cleanup)
}

fn send_shm(
    out: &mut impl Write,
    log: &mut Log,
    label: &str,
    action: Action,
    format: &str,
    id: u32,
    payload: &[u8],
    meta: &BTreeMap<String, u32>,
    counter: u32,
) -> Result<Timing, String> {
    let name = format!("/glisk-wirefmt-{}-{counter}", std::process::id());
    shm_create(&name, payload)?;
    let (width, height) = dimensions(format, meta, action);
    let encoded_name = BASE64.encode(name.as_bytes());
    let header = control(
        action,
        Medium::Shm,
        format,
        id,
        width,
        height,
        meta,
        0,
        payload.len(),
    );
    let started = Instant::now();
    out.write_all(header.as_bytes())
        .map_err(|e| format!("{label}: write shm header: {e}"))?;
    out.write_all(encoded_name.as_bytes())
        .map_err(|e| format!("{label}: write shm name: {e}"))?;
    out.write_all(b"\x1b\\")
        .map_err(|e| format!("{label}: write shm ST: {e}"))?;
    out.flush().map_err(|e| format!("{label}: flush: {e}"))?;
    let write_ms = started.elapsed().as_secs_f64() * 1000.0;
    let timeout = match action {
        Action::Probe => Duration::from_secs(5),
        Action::Full => Duration::from_secs(30),
        Action::Strip => Duration::from_secs(15),
    };
    let wait_start = Instant::now();
    let (reply_bytes, reads, read_error) = wait_reply(timeout);
    let reply = split_reply(&reply_bytes).unwrap_or(&[]).to_vec();
    let reply_ms = split_reply(&reply_bytes).map(|_| {
        (write_ms / 1000.0 + wait_start.elapsed().as_secs_f64()) * 1000.0
    });
    let (state, cleanup) = shm_state_and_cleanup(&name);
    log.line(&format!(
        "{label}: action={action:?} format={format} id={id} medium=t=s name={name} raw={}B framed={}B write_ms={write_ms:.3} reply_ms={} reads={reads} read_error={:?} raw_input=\"{}\" reply=\"{}\" shm_after_reply={state} cleanup={cleanup}",
        payload.len(),
        header.len() + encoded_name.len() + 2,
        reply_ms.map(|v| format!("{v:.3}")).unwrap_or_else(|| "<none>".to_string()),
        read_error,
        visible(&reply_bytes),
        visible(&reply)
    ));
    Ok(Timing {
        raw_bytes: payload.len(),
        base64_bytes: encoded_name.len(),
        chunks: 1,
        framed_bytes: header.len() + encoded_name.len() + 2,
        write_ms,
        reply_ms,
        reply,
    })
}

fn push_timing(
    metrics: &mut Vec<String>,
    name: &str,
    timing: &Timing,
    medium: &str,
    format: &str,
) {
    metrics.push(format!("terminal.{name}.medium={medium}"));
    metrics.push(format!("terminal.{name}.format={format}"));
    metrics.push(format!("terminal.{name}.raw_bytes={}", timing.raw_bytes));
    metrics.push(format!(
        "terminal.{name}.base64_bytes={}",
        timing.base64_bytes
    ));
    metrics.push(format!("terminal.{name}.chunks={}", timing.chunks));
    metrics.push(format!("terminal.{name}.framed_bytes={}", timing.framed_bytes));
    metrics.push(format!("terminal.{name}.write_ms={:.3}", timing.write_ms));
    metrics.push(format!(
        "terminal.{name}.reply_ms={}",
        timing
            .reply_ms
            .map(|v| format!("{v:.3}"))
            .unwrap_or_else(|| "none".to_string())
    ));
    metrics.push(format!(
        "terminal.{name}.reply=\"{}\"",
        visible(&timing.reply)
    ));
    let ok = timing
        .reply
        .windows(2)
        .any(|w| w == b"OK");
    metrics.push(format!("terminal.{name}.ok={ok}"));
}

fn read_artifact(file: &str) -> Result<Vec<u8>, String> {
    let path = wirefmt::out_dir().join(file);
    fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))
}

fn run_cases(log: &mut Log) -> Result<Vec<String>, String> {
    let meta = read_meta()?;
    let mut metrics = Vec::new();
    let mut out = io::stdout();
    let query_rgb = [255u8, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];

    log.line(&format!(
        "wirefmt terminal start pid={} grid={}x{}",
        std::process::id(),
        meta["cols"],
        meta["rows"]
    ));

    let t = send_direct(
        &mut out,
        log,
        "query-raw-rgb",
        Action::Probe,
        "rgb",
        900,
        &query_rgb,
        &meta,
    )?;
    push_timing(&mut metrics, "query-raw-rgb", &t, "direct", "rgb");
    let _raw_query_ok = t.reply.windows(2).any(|w| w == b"OK");

    let t = send_shm(
        &mut out,
        log,
        "query-shm-rgb",
        Action::Probe,
        "rgb",
        901,
        &query_rgb,
        &meta,
        1,
    )?;
    push_timing(&mut metrics, "query-shm-rgb", &t, "t=s", "rgb");
    let shm_query_ok = t.reply.windows(2).any(|w| w == b"OK");
    metrics.push(format!("terminal.shm_available={shm_query_ok}"));

    if shm_query_ok {
        for (label, file, format, id, action) in [
            ("full-shm-rgb", "full.rgb.bin", "rgb", 6200u32, Action::Full),
            ("full-shm-rgba", "full.rgba.bin", "rgba", 6201, Action::Full),
        ] {
            let payload = read_artifact(file)?;
            let t = send_shm(&mut out, log, label, action, format, id, &payload, &meta, id % 100)?;
            push_timing(&mut metrics, label, &t, "t=s", format);
            let delete = format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
            out.write_all(delete.as_bytes())
                .map_err(|e| format!("delete {id}: {e}"))?;
            out.flush().map_err(|e| format!("delete {id} flush: {e}"))?;
        }
    } else {
        log.line("shared memory query was not OK; skipping full/strip t=s trials");
        metrics.push("terminal.shm_trials=skipped".to_string());
    }

    let full_cases = [
        ("full-png", "full.png", "png"),
        ("full-fast", "full.fast.png", "png"),
        ("full-rgb", "full.rgb.bin", "rgb"),
        ("full-rgba", "full.rgba.bin", "rgba"),
        ("full-rgb-zlib", "full.rgb.zlib", "rgb-zlib"),
        ("full-rgba-zlib", "full.rgba.zlib", "rgba-zlib"),
    ];
    for (case_index, (name, file, format)) in full_cases.iter().enumerate() {
        let payload = read_artifact(file)?;
        for rep in 0..2 {
            let id = ID_BASE + case_index as u32 * 10 + rep;
            let t = send_direct(
                &mut out,
                log,
                &format!("{name}-r{rep}"),
                Action::Full,
                format,
                id,
                &payload,
                &meta,
            )?;
            push_timing(&mut metrics, &format!("{name}-r{rep}"), &t, "direct", format);
            // Delete with q=2; no reply is expected.
            let delete = format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
            out.write_all(delete.as_bytes())
                .map_err(|e| format!("delete {id}: {e}"))?;
            out.flush().map_err(|e| format!("delete {id} flush: {e}"))?;
        }
    }

    // Establish the base image for strip patches.
    let base = read_artifact("full.png")?;
    let _ = send_direct(
        &mut out,
        log,
        "strip-base-full",
        Action::Full,
        "png",
        BASE_IMAGE,
        &base,
        &meta,
    )?;

    let strip_cases = [
        ("strip-png", "strip.png", "png"),
        ("strip-fast", "strip.fast.png", "png"),
        ("strip-rgb", "strip.rgb.bin", "rgb"),
        ("strip-rgba", "strip.rgba.bin", "rgba"),
        ("strip-rgb-zlib", "strip.rgb.zlib", "rgb-zlib"),
        ("strip-rgba-zlib", "strip.rgba.zlib", "rgba-zlib"),
    ];
    for (name, file, format) in strip_cases.iter() {
        let payload = read_artifact(file)?;
        for rep in 0..3 {
            let t = send_direct(
                &mut out,
                log,
                &format!("{name}-r{rep}"),
                Action::Strip,
                format,
                BASE_IMAGE,
                &payload,
                &meta,
            )?;
            push_timing(&mut metrics, &format!("{name}-r{rep}"), &t, "direct", format);
        }
    }

    if shm_query_ok {
        let payload = read_artifact("strip.rgb.bin")?;
        let t = send_shm(
            &mut out,
            log,
            "strip-shm-rgb",
            Action::Strip,
            "rgb",
            BASE_IMAGE,
            &payload,
            &meta,
            3,
        )?;
        push_timing(&mut metrics, "strip-shm-rgb", &t, "t=s", "rgb");
    }

    out.write_all(b"\x1b_Ga=d,d=A,q=2\x1b\\")
        .map_err(|e| format!("cleanup: {e}"))?;
    out.flush().map_err(|e| format!("cleanup flush: {e}"))?;
    metrics.push("terminal.cleanup=a=d,d=A,q=2".to_string());
    Ok(metrics)
}

pub fn run() -> Result<(), String> {
    // SAFETY: isatty only inspects the descriptor.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return Err("terminal helper must run inside the disposable Ghostty tty".to_string());
    }
    let log_path = wirefmt::repo_root().join("target/wirefmt/terminal.log");
    let mut log = Log::new(&log_path)?;
    let saved = stty(&["-g"]);
    stty(&["raw", "-echo", "min", "0", "time", "1"]);
    let result = run_cases(&mut log);
    if !saved.is_empty() {
        let _ = stty(&[saved.as_str()]);
    }
    let metrics = result?;
    let text = metrics.join("\n") + "\n";
    let metrics_path = wirefmt::repo_root().join("target/wirefmt/terminal.metrics");
    fs::write(&metrics_path, &text).map_err(|e| format!("write terminal metrics: {e}"))?;
    log.line(&format!("terminal metrics -> {}", metrics_path.display()));
    Ok(())
}
