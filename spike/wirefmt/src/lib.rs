//! Wire-format diagnostic for strip and full-frame updates.
//!
//! Bead: `glisk-2hp.19.3`. Scratch measurement only; nothing here is wired
//! into the production transport.
//!
//! The crate paints the same documents through the production viewport module
//! (`#[path]` include) and then compares the wire formats Kitty/Ghostty accept:
//! PNG (current and fast), raw RGB/RGBA, and zlib-compressed raw RGB/RGBA.
//! Pixel parity is checked against the straight RGBA produced by the same
//! Vello alpha conversion the production PNG uses.

#[path = "../../../src/document.rs"]
pub mod document;
#[path = "../../../src/viewport.rs"]
pub mod viewport;

use std::{
    fs,
    hint::black_box,
    io::Cursor,
    path::{Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyrender_vello_cpu::VelloCpuScenePainter;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use blitz_traits::shell::{ColorScheme, Viewport as BlitzViewport};
use flate2::{Compression as ZlibCompression, write::ZlibEncoder};
use png::{BitDepth, ColorType, Compression as PngCompression, Transformations};
use std::io::Write;
use vello_cpu::{PixelMetadata, Pixels, Pixmap, peniko::ImageAlphaType};
use viewport::{PaintOutcome, StripOutcome, Viewport};

/// Same cap as `src/terminal.rs::MAX_ENCODED_BYTES` at the time of the bead.
pub const MAX_ENCODED_BYTES: usize = 4 * 1024 * 1024;
/// Same cap as `src/terminal.rs::MAX_PNG_BYTES` at the time of the bead.
pub const MAX_PNG_BYTES: usize = 4 * 1024 * 1024;
/// Same chunk payload as `src/terminal.rs::DEFAULT_CHUNK_BYTES`.
pub const CHUNK_BYTES: usize = 4000;

const FULL_W: u32 = 2560;
const FULL_H: u32 = 1568;
const COLS: u32 = 160;
const CONTENT_ROWS: u32 = 49;
const SCALE: f64 = 2.0;
const SCROLL_CSS: f64 = 960.0;
const STRIP_CSS: f64 = 40.0;

pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn out_dir() -> PathBuf {
    repo_root().join("target/wirefmt/out")
}

fn decision_path() -> PathBuf {
    repo_root().join("examples/decision-report.html")
}

fn long_path() -> PathBuf {
    repo_root().join("dist/long-report.html")
}

fn transparent_html_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/transparent-alpha.html")
}

#[derive(Clone, Debug)]
pub struct Raw {
    pub width: u32,
    pub height: u32,
    /// Straight (un-premultiplied) RGBA8.
    pub rgba: Vec<u8>,
    /// RGB8 when every pixel is opaque, otherwise `None`.
    pub rgb: Option<Vec<u8>>,
}

impl Raw {
    fn from_rgba(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        assert_eq!(rgba.len(), width as usize * height as usize * 4);
        let opaque = rgba.chunks_exact(4).all(|p| p[3] == 255);
        let rgb = opaque.then(|| {
            let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
            for p in rgba.chunks_exact(4) {
                rgb.extend_from_slice(&p[..3]);
            }
            rgb
        });
        Self {
            width,
            height,
            rgba,
            rgb,
        }
    }

    fn from_pixmap(pixmap: &Pixmap) -> Self {
        let width = u32::from(pixmap.width());
        let height = u32::from(pixmap.height());
        let rgba = (*pixmap).clone().take_rgba8(ImageAlphaType::Alpha);
        let rgb = match (*pixmap).clone().try_take_rgb8(ImageAlphaType::Alpha) {
            Pixels::Rgb8(rgb) => Some(rgb),
            Pixels::Rgba8(_) => None,
        };
        Self {
            width,
            height,
            rgba,
            rgb,
        }
    }

    fn pixels(&self) -> usize {
        self.width as usize * self.height as usize
    }
}

fn decode_png(png: &[u8]) -> Result<Raw, String> {
    let mut decoder = png::Decoder::new(Cursor::new(png));
    decoder.set_transformations(Transformations::normalize_to_color8() | Transformations::ALPHA);
    let mut reader = decoder.read_info().map_err(|e| format!("png info: {e}"))?;
    let mut buf = vec![0; reader.output_buffer_size().unwrap_or(0)];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("png frame: {e}"))?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        ColorType::Rgba => buf,
        ColorType::Rgb => {
            let mut rgba = Vec::with_capacity(info.width as usize * info.height as usize * 4);
            for p in buf.chunks_exact(3) {
                rgba.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
            rgba
        }
        other => return Err(format!("unexpected decoded color type {other:?}")),
    };
    Ok(Raw::from_rgba(info.width, info.height, rgba))
}

fn encode_png(raw: &Raw, compression: PngCompression) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, raw.width, raw.height);
        encoder.set_depth(BitDepth::Eight);
        encoder.set_compression(compression);
        let data: &[u8] = match &raw.rgb {
            Some(rgb) => {
                encoder.set_color(ColorType::Rgb);
                rgb
            }
            None => {
                encoder.set_color(ColorType::Rgba);
                &raw.rgba
            }
        };
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("png header: {e}"))?;
        writer
            .write_image_data(data)
            .map_err(|e| format!("png data: {e}"))?;
        writer.finish().map_err(|e| format!("png finish: {e}"))?;
    }
    Ok(out)
}

fn zlib(raw: &[u8], level: u32) -> Result<Vec<u8>, String> {
    let mut encoder = ZlibEncoder::new(Vec::new(), ZlibCompression::new(level));
    encoder.write_all(raw).map_err(|e| format!("zlib write: {e}"))?;
    encoder.finish().map_err(|e| format!("zlib finish: {e}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Png,
    PngFast,
    Rgb,
    Rgba,
    RgbZlib1,
    RgbZlib6,
    RgbaZlib1,
    RgbaZlib6,
}

impl Format {
    fn label(self) -> &'static str {
        match self {
            Self::Png => "png-current",
            Self::PngFast => "png-fast",
            Self::Rgb => "raw-rgb",
            Self::Rgba => "raw-rgba",
            Self::RgbZlib1 => "zlib-rgb-l1",
            Self::RgbZlib6 => "zlib-rgb-l6",
            Self::RgbaZlib1 => "zlib-rgba-l1",
            Self::RgbaZlib6 => "zlib-rgba-l6",
        }
    }

    fn payload(self, raw: &Raw) -> Result<Vec<u8>, String> {
        match self {
            Self::Png => encode_png(raw, PngCompression::Balanced),
            Self::PngFast => encode_png(raw, PngCompression::Fast),
            Self::Rgb => raw
                .rgb
                .clone()
                .ok_or_else(|| "raw RGB needs an opaque frame".to_string()),
            Self::Rgba => Ok(raw.rgba.clone()),
            Self::RgbZlib1 => zlib(
                raw.rgb
                    .as_deref()
                    .ok_or_else(|| "raw RGB needs an opaque frame".to_string())?,
                1,
            ),
            Self::RgbZlib6 => zlib(
                raw.rgb
                    .as_deref()
                    .ok_or_else(|| "raw RGB needs an opaque frame".to_string())?,
                6,
            ),
            Self::RgbaZlib1 => zlib(&raw.rgba, 1),
            Self::RgbaZlib6 => zlib(&raw.rgba, 6),
        }
    }

    fn control_suffix(self) -> String {
        match self {
            Self::Png | Self::PngFast => "f=100".to_string(),
            Self::Rgb | Self::RgbZlib1 | Self::RgbZlib6 => "f=24".to_string(),
            Self::Rgba | Self::RgbaZlib1 | Self::RgbaZlib6 => "f=32".to_string(),
        }
    }

    fn compressed(self) -> bool {
        matches!(
            self,
            Self::RgbZlib1 | Self::RgbZlib6 | Self::RgbaZlib1 | Self::RgbaZlib6
        )
    }

    fn is_png(self) -> bool {
        matches!(self, Self::Png | Self::PngFast)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Full,
    Strip,
}

#[derive(Clone, Debug)]
pub struct Wire {
    pub raw_bytes: usize,
    pub base64_bytes: usize,
    pub chunks: usize,
    /// Kitty graphics bytes only (headers + payload + ST).
    pub graphics_bytes: usize,
    /// Graphics bytes plus the production save/home/restore wrapper for full
    /// frames, or the proposed strip patch wrapper.
    pub wire_bytes: usize,
    pub fits_encoded_cap: bool,
    pub fits_png_cap: bool,
}

fn first_header(
    action: Action,
    format: Format,
    id: u32,
    raw: &Raw,
    dest_y: u32,
    more: usize,
) -> String {
    let f = format.control_suffix();
    let dims = if format.is_png() {
        String::new()
    } else {
        format!("s={},v={},", raw.width, raw.height)
    };
    let z = if format.compressed() { "o=z," } else { "" };
    match action {
        Action::Full => format!(
            "\x1b_Ga=T,{f},{dims}{z}i={id},q=2,C=1,c={COLS},r={CONTENT_ROWS},m={more};"
        ),
        Action::Strip => format!(
            "\x1b_Ga=f,{f},{dims}{z}i={id},r=1,X=1,q=2,x=0,y={dest_y},m={more};"
        ),
    }
}

fn continuation(action: Action, more: usize) -> String {
    match action {
        Action::Full => format!("\x1b_Gm={more};"),
        Action::Strip => format!("\x1b_Ga=f,m={more};"),
    }
}

fn wire(
    action: Action,
    format: Format,
    id: u32,
    raw: &Raw,
    dest_y: u32,
    payload: &[u8],
) -> Wire {
    let base64_bytes = payload.len().div_ceil(3) * 4;
    let chunks = base64_bytes.div_ceil(CHUNK_BYTES);
    let mut graphics_bytes = 0usize;
    for index in 0..chunks {
        let more = usize::from(index + 1 < chunks);
        let header = if index == 0 {
            first_header(action, format, id, raw, dest_y, more)
        } else {
            continuation(action, more)
        };
        let chunk_len = CHUNK_BYTES.min(base64_bytes - index * CHUNK_BYTES);
        graphics_bytes += header.len() + chunk_len + 2;
    }
    let wrapper = 2 + 3 + 2; // ESC 7, CSI H, ESC 8 for the production full path.
    let png_cap = if format.is_png() {
        payload.len() <= MAX_PNG_BYTES
    } else {
        true
    };
    Wire {
        raw_bytes: payload.len(),
        base64_bytes,
        chunks,
        graphics_bytes,
        wire_bytes: graphics_bytes + wrapper,
        fits_encoded_cap: base64_bytes <= MAX_ENCODED_BYTES,
        fits_png_cap: png_cap,
    }
}

fn median_ms(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    if n == 0 {
        return f64::NAN;
    }
    samples[n / 2]
}

fn measure_ms<F: FnMut()>(runs: usize, mut f: F) -> f64 {
    let _ = black_box(f());
    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let start = Instant::now();
        f();
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    median_ms(samples)
}

fn load_view(path: &Path, width: u32, height: u32, scale: f64) -> Result<Viewport, String> {
    let viewport = BlitzViewport::new(width, height, scale as f32, ColorScheme::Dark);
    let ingested = document::ingest_file(path, viewport, document::Limits::default())
        .map_err(|e| format!("ingest {}: {e}", path.display()))?;
    Ok(Viewport::new(ingested.document, width, height, scale))
}

fn paint_raw(viewport: &mut Viewport) -> Result<Pixmap, String> {
    let geometry = viewport
        .geometry()
        .ok_or_else(|| "viewport has no geometry".to_string())?;
    let (width, height) = geometry.physical_size();
    let scale = geometry.scale();
    viewport.resolve();
    let mut painter = VelloCpuScenePainter::new(width as u16, height as u16);
    blitz_paint::paint_scene(
        &mut painter,
        viewport.document_mut(),
        scale,
        width,
        height,
        0,
        0,
    );
    Ok(painter.finish())
}

fn frame_png(outcome: PaintOutcome) -> Result<(Vec<u8>, u32, u32), String> {
    match outcome {
        PaintOutcome::Frame(frame) => Ok((frame.png, frame.width, frame.height)),
        PaintOutcome::Skipped(reason) => Err(format!("paint skipped: {reason}")),
    }
}

struct FullCase {
    raw: Raw,
    production_png: Vec<u8>,
    pixmap: Pixmap,
}

fn full_case(name: &'static str, path: &Path) -> Result<FullCase, String> {
    let mut view = load_view(path, FULL_W, FULL_H, SCALE)?;
    view.scroll_to(SCROLL_CSS);
    let (production_png, width, height) = frame_png(view.paint().map_err(|e| e.to_string())?)?;
    if (width, height) != (FULL_W, FULL_H) {
        return Err(format!("unexpected full raster {width}x{height}"));
    }
    let pixmap = paint_raw(&mut view)?;
    let raw = Raw::from_pixmap(&pixmap);
    let decoded = decode_png(&production_png)?;
    if decoded.rgba != raw.rgba {
        return Err(format!(
            "{name}: production PNG decode differs from straight RGBA ({} pixels)",
            raw.pixels()
        ));
    }
    let reencoded = encode_png(&raw, PngCompression::Balanced)?;
    if reencoded != production_png {
        return Err(format!("{name}: balanced re-encode differs from production PNG"));
    }
    Ok(FullCase {
        raw,
        production_png,
        pixmap,
    })
}

struct StripCase {
    raw: Raw,
    production_png: Vec<u8>,
    dest_y: u32,
    /// Diagnostic only: newly exposed rows vs a full paint at the new scroll.
    /// Vello is not translation invariant, so these can differ by one level.
    strip_rows_exact: bool,
    strip_rows_differing: usize,
    strip_rows_max_delta: u8,
}

fn strip_case(name: &'static str, path: &Path) -> Result<StripCase, String> {
    let mut view = load_view(path, FULL_W, FULL_H, SCALE)?;
    view.scroll_to(SCROLL_CSS);
    let full = match view.paint().map_err(|e| e.to_string())? {
        PaintOutcome::Frame(frame) => frame,
        PaintOutcome::Skipped(reason) => return Err(format!("{name}: full paint skipped: {reason}")),
    };
    if (full.width, full.height) != (FULL_W, FULL_H) {
        return Err(format!("unexpected full raster {}x{}", full.width, full.height));
    }
    view.scroll_to(SCROLL_CSS + STRIP_CSS);
    let (production_png, strip_w, strip_h, dest_y) = match view
        .paint_scroll_strip(&full)
        .map_err(|e| e.to_string())?
    {
        StripOutcome::Strip(strip) => (strip.png, strip.width, strip.height, strip.dest_y),
        StripOutcome::Fallback(reason) => {
            return Err(format!("{name}: strip fallback: {reason}"));
        }
    };
    if (strip_w, strip_h) != (FULL_W, 80) {
        return Err(format!("unexpected strip raster {strip_w}x{strip_h}"));
    }
    let raw = decode_png(&production_png)?;
    if encode_png(&raw, PngCompression::Balanced)? != production_png {
        return Err(format!("{name}: balanced re-encode differs from production strip PNG"));
    }
    // The newly exposed rows must equal the same rows of a full paint at the
    // new scroll. Retained rows are not part of the strip.
    let (new_png, new_w, new_h) = frame_png(view.paint().map_err(|e| e.to_string())?)?;
    let new_full = decode_png(&new_png)?;
    if (new_w, new_h) != (FULL_W, FULL_H) {
        return Err(format!("unexpected new full raster {new_w}x{new_h}"));
    }
    let row_bytes = FULL_W as usize * 4;
    let start = dest_y as usize * row_bytes;
    let end = start + strip_h as usize * row_bytes;
    let new_rows = &new_full.rgba[start..end];
    let mut strip_rows_differing = 0usize;
    let mut strip_rows_max_delta = 0u8;
    for (strip, full) in raw.rgba.chunks_exact(4).zip(new_rows.chunks_exact(4)) {
        let delta = strip
            .iter()
            .zip(full)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        if delta > 0 {
            strip_rows_differing += 1;
            strip_rows_max_delta = strip_rows_max_delta.max(delta);
        }
    }
    let strip_rows_exact = strip_rows_differing == 0;
    Ok(StripCase {
        raw,
        production_png,
        dest_y,
        strip_rows_exact,
        strip_rows_differing,
        strip_rows_max_delta,
    })
}

fn alpha_pixmap() -> Pixmap {
    let (width, height) = (640u32, 160u32);
    let mut data = Vec::with_capacity(width as usize * height as usize * 4);
    let mut state = 0x243f_6a88_85a3_08d3u64;
    for _ in 0..width * height {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let alpha = ((state >> 24) as u8).max(1);
        let limit = alpha as u16 + 1;
        let r = ((state as u8) as u16 % limit) as u8;
        let g = (((state >> 8) as u8) as u16 % limit) as u8;
        let b = (((state >> 16) as u8) as u16 % limit) as u8;
        data.extend_from_slice(&[r, g, b, alpha]);
    }
    Pixmap::from_parts(
        data,
        width as u16,
        height as u16,
        PixelMetadata {
            may_have_transparency: true,
            alpha_type: ImageAlphaType::AlphaPremultiplied,
        },
    )
}

fn high_entropy(width: u32, height: u32) -> Raw {
    let mut data = Vec::with_capacity(width as usize * height as usize * 4);
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    for _ in 0..width * height {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        data.extend_from_slice(&[state as u8, (state >> 8) as u8, (state >> 16) as u8, 255]);
    }
    Raw::from_rgba(width, height, data)
}

struct Metrics {
    lines: Vec<String>,
}

impl Metrics {
    fn new() -> Self {
        Self { lines: Vec::new() }
    }

    fn push(&mut self, key: &str, value: impl std::fmt::Display) {
        self.lines.push(format!("{key}={value}"));
    }

    fn push_line(&mut self, line: impl Into<String>) {
        self.lines.push(line.into());
    }

    fn line(&mut self) {
        self.lines.push(String::new());
    }
}

fn git_revision() -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo_root())
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn record_case(metrics: &mut Metrics, case: &str, raw: &Raw, production_png: &[u8], dest_y: u32) {
    metrics.push(&format!("case.{case}.width"), raw.width);
    metrics.push(&format!("case.{case}.height"), raw.height);
    metrics.push(&format!("case.{case}.pixels"), raw.pixels());
    metrics.push(&format!("case.{case}.opaque"), raw.rgb.is_some());
    metrics.push(&format!("case.{case}.dest_y"), dest_y);
    for format in [
        Format::Png,
        Format::PngFast,
        Format::Rgb,
        Format::Rgba,
        Format::RgbZlib1,
        Format::RgbZlib6,
        Format::RgbaZlib1,
        Format::RgbaZlib6,
    ] {
        let label = format.label();
        let payload = if format == Format::Png && !production_png.is_empty() {
            Ok(production_png.to_vec())
        } else {
            format.payload(raw)
        };
        match payload {
            Ok(payload) => {
                let w = wire(
                    if dest_y == 0 {
                        Action::Full
                    } else {
                        Action::Strip
                    },
                    format,
                    5000,
                    raw,
                    dest_y,
                    &payload,
                );
                metrics.push(&format!("case.{case}.{label}.raw_bytes"), w.raw_bytes);
                metrics.push(&format!("case.{case}.{label}.base64_bytes"), w.base64_bytes);
                metrics.push(&format!("case.{case}.{label}.chunks"), w.chunks);
                metrics.push(&format!("case.{case}.{label}.graphics_bytes"), w.graphics_bytes);
                metrics.push(&format!("case.{case}.{label}.wire_bytes"), w.wire_bytes);
                metrics.push_line(&format!(
                    "case.{case}.{label}.fits_encoded_cap={}",
                    w.fits_encoded_cap
                ));
                metrics.push_line(&format!("case.{case}.{label}.fits_png_cap={}", w.fits_png_cap));
                metrics.push_line(&format!("case.{case}.{label}.fnv1a={:016x}", fnv1a(&payload)));
                let decoded = decode_png_or_skip(&payload, format);
                if let Some((dw, dh, drgba)) = decoded {
                    metrics.push_line(&format!(
                        "case.{case}.{label}.decoded={}x{} pixels={}",
                        dw,
                        dh,
                        drgba.len() / 4
                    ));
                }
            }
            Err(reason) => {
                metrics.push_line(&format!("case.{case}.{label}.ineligible={reason}"));
            }
        }
    }
    metrics.push_line(&format!(
        "case.{case}.production_png_bytes={}",
        production_png.len()
    ));
    metrics.push_line(&format!(
        "case.{case}.production_png_fnv={:016x}",
        fnv1a(production_png)
    ));
}

fn decode_png_or_skip(payload: &[u8], format: Format) -> Option<(u32, u32, Vec<u8>)> {
    if !format.is_png() {
        return None;
    }
    decode_png(payload)
        .ok()
        .map(|raw| (raw.width, raw.height, raw.rgba))
}

fn record_timings(metrics: &mut Metrics, case: &str, raw: &Raw, pixmap: Option<&Pixmap>, runs: usize) {
    // Alpha extraction and encode paths. The production `into_png` includes
    // alpha conversion internally; the fast/raw/zlib rows add the separately
    // measured alpha extraction so pipelines compare like for like.
    let rgba_ms = if let Some(pixmap) = pixmap {
        measure_ms(runs, || {
            black_box((*pixmap).clone().take_rgba8(ImageAlphaType::Alpha));
        })
    } else {
        0.0
    };
    let rgb_ms = if let Some(pixmap) = pixmap {
        measure_ms(runs, || {
            black_box((*pixmap).clone().try_take_rgb8(ImageAlphaType::Alpha));
        })
    } else {
        0.0
    };
    metrics.push_line(&format!("timing.{case}.rgba_ms={rgba_ms:.3}"));
    metrics.push_line(&format!("timing.{case}.rgb_ms={rgb_ms:.3}"));
    metrics.push_line(&format!(
        "timing.{case}.alpha_source={}",
        if pixmap.is_some() { "pixmap" } else { "straight-raw" }
    ));

    let png_current_ms = if let Some(pixmap) = pixmap {
        measure_ms(runs, || {
            black_box((*pixmap).clone().into_png().unwrap());
        })
    } else {
        measure_ms(runs, || {
            black_box(encode_png(raw, PngCompression::Balanced).unwrap());
        })
    };
    metrics.push_line(&format!("timing.{case}.png_current_ms={png_current_ms:.3}"));

    let fast_ms = measure_ms(runs, || {
        black_box(encode_png(raw, PngCompression::Fast).unwrap());
    });
    metrics.push_line(&format!("timing.{case}.png_fast_ms={fast_ms:.3}"));

    for (label, level, data) in [
        ("zlib_rgb_l1", 1, raw.rgb.as_deref()),
        ("zlib_rgb_l6", 6, raw.rgb.as_deref()),
        ("zlib_rgba_l1", 1, Some(raw.rgba.as_slice())),
        ("zlib_rgba_l6", 6, Some(raw.rgba.as_slice())),
    ] {
        let Some(data) = data else { continue };
        let ms = measure_ms(runs, || {
            black_box(zlib(data, level).unwrap());
        });
        metrics.push_line(&format!("timing.{case}.{label}_ms={ms:.3}"));
    }

    let rgba = &raw.rgba;
    let base64_rgba_ms = measure_ms(runs, || {
        black_box(BASE64.encode(black_box(rgba)));
    });
    metrics.push_line(&format!("timing.{case}.base64_rgba_ms={base64_rgba_ms:.3}"));

    // Pipeline totals in milliseconds; state that these are client CPU only.
    let alpha = if raw.rgb.is_some() { rgb_ms } else { rgba_ms };
    metrics.push_line(&format!(
        "pipeline.{case}.png_current_ms={:.3}",
        png_current_ms + base64_rgba_ms
    ));
    metrics.push_line(&format!(
        "pipeline.{case}.png_fast_ms={:.3}",
        alpha + fast_ms + base64_rgba_ms
    ));
    if raw.rgb.is_some() {
        metrics.push_line(&format!(
            "pipeline.{case}.raw_rgb_ms={:.3}",
            rgb_ms + measure_ms(runs, || {
                black_box(BASE64.encode(black_box(raw.rgb.as_ref().unwrap())));
            })
        ));
        metrics.push_line(&format!(
            "pipeline.{case}.zlib_rgb_l1_ms={:.3}",
            rgb_ms
                + measure_ms(runs, || {
                    black_box(zlib(raw.rgb.as_ref().unwrap(), 1).unwrap());
                })
                + measure_ms(runs, || {
                    black_box(BASE64.encode(black_box(&zlib(raw.rgb.as_ref().unwrap(), 1).unwrap())));
                })
        ));
    }
    metrics.push_line(&format!(
        "pipeline.{case}.raw_rgba_ms={:.3}",
        rgba_ms + base64_rgba_ms
    ));
    metrics.push_line(&format!(
        "pipeline.{case}.zlib_rgba_l1_ms={:.3}",
        rgba_ms
            + measure_ms(runs, || {
                black_box(zlib(&raw.rgba, 1).unwrap());
            })
            + measure_ms(runs, || {
                black_box(BASE64.encode(black_box(&zlib(&raw.rgba, 1).unwrap())));
            })
    ));
}

/// Runs the headless comparison, writes artifacts and metrics, and returns the
/// flat `key=value` report.
pub fn run_bench() -> Result<String, String> {
    let out = out_dir();
    fs::create_dir_all(&out).map_err(|e| format!("create {}: {e}", out.display()))?;

    let decision = full_case("decision-full", &decision_path())?;
    let long = full_case("long-full", &long_path())?;
    let decision_strip = strip_case("decision-strip", &decision_path())?;
    let long_strip = strip_case("long-strip", &long_path())?;

    let entropy_full = high_entropy(1280, 784);
    let entropy_strip = high_entropy(1280, 40);

    // Exact alpha conversion: a premultiplied pixmap with partial alpha.
    let alpha_pixmap = alpha_pixmap();
    let alpha_raw = Raw::from_pixmap(&alpha_pixmap);
    let alpha_png = alpha_pixmap.clone().into_png().map_err(|e| e.to_string())?;
    let alpha_decoded = decode_png(&alpha_png)?;
    if alpha_decoded.rgba != alpha_raw.rgba {
        return Err("transparent synthetic PNG decode differs from straight RGBA".to_string());
    }
    if alpha_raw.rgb.is_some() {
        return Err("transparent synthetic fixture unexpectedly opaque".to_string());
    }

    let mut metrics = Metrics::new();
    metrics.lines.push("wirefmt bench".to_string());
    metrics.push(
        "generated_unix_seconds",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    );
    metrics.push("source_revision", git_revision());
    metrics.push("scale", SCALE);
    metrics.push("css_width", 1280);
    metrics.push("css_height", 784);
    metrics.push("physical_width", FULL_W);
    metrics.push("physical_height", FULL_H);
    metrics.push("cols", COLS);
    metrics.push("content_rows", CONTENT_ROWS);
    metrics.push("scroll_css", SCROLL_CSS);
    metrics.push("strip_css", STRIP_CSS);
    metrics.push("strip_physical", 80);
    metrics.push("strip_dest_y", 1488);
    metrics.push("chunk_bytes", CHUNK_BYTES);
    metrics.push("max_encoded_bytes", MAX_ENCODED_BYTES);
    metrics.push("max_png_bytes", MAX_PNG_BYTES);
    metrics.line();

    for (case, raw, png, dest_y) in [
        (
            "decision-full",
            &decision.raw,
            &decision.production_png,
            0u32,
        ),
        ("long-full", &long.raw, &long.production_png, 0u32),
        (
            "decision-strip",
            &decision_strip.raw,
            &decision_strip.production_png,
            decision_strip.dest_y,
        ),
        (
            "long-strip",
            &long_strip.raw,
            &long_strip.production_png,
            long_strip.dest_y,
        ),
        ("entropy-full", &entropy_full, &Vec::new(), 0u32),
        ("entropy-strip", &entropy_strip, &Vec::new(), 0u32),
        ("transparent-640x160", &alpha_raw, &alpha_png, 0u32),
    ] {
        let png = if png.is_empty() {
            encode_png(raw, PngCompression::Balanced)?
        } else {
            png.to_vec()
        };
        record_case(&mut metrics, case, raw, &png, dest_y);
    }

    metrics.push("parity.transparent_synthetic", "exact");
    metrics.push(
        "parity.decision_full",
        if decode_png(&decision.production_png)?.rgba == decision.raw.rgba {
            "exact"
        } else {
            "mismatch"
        },
    );
    metrics.push(
        "parity.long_full",
        if decode_png(&long.production_png)?.rgba == long.raw.rgba {
            "exact"
        } else {
            "mismatch"
        },
    );
    metrics.push(
        "parity.decision_strip_rows_vs_full",
        if decision_strip.strip_rows_exact {
            "exact".to_string()
        } else {
            format!(
                "differing_pixels={} max_channel_delta={}",
                decision_strip.strip_rows_differing, decision_strip.strip_rows_max_delta
            )
        },
    );
    metrics.push(
        "parity.long_strip_rows_vs_full",
        if long_strip.strip_rows_exact {
            "exact".to_string()
        } else {
            format!(
                "differing_pixels={} max_channel_delta={}",
                long_strip.strip_rows_differing, long_strip.strip_rows_max_delta
            )
        },
    );
    for (case, strip) in [
        ("decision-strip", &decision_strip),
        ("long-strip", &long_strip),
    ] {
        let fast = encode_png(&strip.raw, PngCompression::Fast)?;
        let decoded = decode_png(&fast)?;
        metrics.push(
            &format!("parity.{case}_format"),
            if decoded.rgba == strip.raw.rgba {
                "exact"
            } else {
                "mismatch"
            },
        );
    }

    // Timings. Full frames use 5 runs, strips 9, matching the bead's
    // "paired encode" requirement without making the diagnostic long.
    record_timings(
        &mut metrics,
        "decision-full",
        &decision.raw,
        Some(&decision.pixmap),
        5,
    );
    record_timings(&mut metrics, "decision-strip", &decision_strip.raw, None, 9);
    record_timings(&mut metrics, "long-full", &long.raw, Some(&long.pixmap), 5);
    record_timings(&mut metrics, "long-strip", &long_strip.raw, None, 9);
    record_timings(&mut metrics, "entropy-full", &entropy_full, None, 5);
    record_timings(&mut metrics, "entropy-strip", &entropy_strip, None, 9);
    record_timings(&mut metrics, "transparent-640x160", &alpha_raw, None, 9);

    // The production `into_png` timing is measured directly on the painter's
    // premultiplied pixmap for the full decision frame.
    let mut full_view = load_view(&decision_path(), FULL_W, FULL_H, SCALE)?;
    full_view.scroll_to(SCROLL_CSS);
    let full_png = frame_png(full_view.paint().map_err(|e| e.to_string())?)?.0;
    let full_pixmap = paint_raw(&mut full_view)?;
    let current_ms = measure_ms(9, || {
        black_box(full_pixmap.clone().into_png().unwrap());
    });
    let fast_ms = measure_ms(9, || {
        black_box(encode_png(&decision.raw, PngCompression::Fast).unwrap());
    });
    metrics.push_line(&format!("timing.decision-full.png_current_direct_ms={current_ms:.3}"));
    metrics.push_line(&format!("timing.decision-full.png_fast_direct_ms={fast_ms:.3}"));
    metrics.push_line(&format!(
        "parity.decision_full_production_bytes={}",
        full_png.len()
    ));

    // Real transparent HTML fixture, if the renderer leaves alpha.
    let transparent_html = transparent_html_path();
    if transparent_html.exists() {
        let mut view = load_view(&transparent_html, 640, 160, 1.0)?;
        let png = frame_png(view.paint().map_err(|e| e.to_string())?)?.0;
        let decoded = decode_png(&png)?;
        let pixmap = paint_raw(&mut view)?;
        let raw = Raw::from_pixmap(&pixmap);
        let transparent_pixels = raw
            .rgba
            .chunks_exact(4)
            .filter(|p| p[3] < 255)
            .count();
        metrics.push("transparent_html.width", raw.width);
        metrics.push("transparent_html.height", raw.height);
        metrics.push("transparent_html.transparent_pixels", transparent_pixels);
        metrics.push(
            "transparent_html.alpha",
            if transparent_pixels > 0 { "present" } else { "opaque" },
        );
        metrics.push(
            "transparent_html.png_vs_rgba",
            if decoded.rgba == raw.rgba { "exact" } else { "mismatch" },
        );
        let fast = encode_png(&raw, PngCompression::Fast)?;
        metrics.push(
            "transparent_html.png_fast_vs_rgba",
            if decode_png(&fast)?.rgba == raw.rgba { "exact" } else { "mismatch" },
        );
    }

    let report = metrics
        .lines
        .iter()
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else if line.contains('=') {
                line.clone()
            } else {
                line.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";

    fs::write(out.join("metrics"), &report).map_err(|e| format!("write metrics: {e}"))?;

    // Artifacts for the disposable-Ghostty helper.
    fs::write(out.join("full.png"), &decision.production_png)
        .map_err(|e| format!("write full.png: {e}"))?;
    fs::write(
        out.join("full.fast.png"),
        encode_png(&decision.raw, PngCompression::Fast)?,
    )
    .map_err(|e| format!("write full.fast.png: {e}"))?;
    fs::write(
        out.join("full.rgb.bin"),
        decision
            .raw
            .rgb
            .as_ref()
            .ok_or_else(|| "decision full is not opaque".to_string())?,
    )
    .map_err(|e| format!("write full.rgb.bin: {e}"))?;
    fs::write(out.join("full.rgba.bin"), &decision.raw.rgba)
        .map_err(|e| format!("write full.rgba.bin: {e}"))?;
    fs::write(
        out.join("full.rgb.zlib"),
        zlib(decision.raw.rgb.as_ref().unwrap(), 1)?,
    )
    .map_err(|e| format!("write full.rgb.zlib: {e}"))?;
    fs::write(out.join("full.rgba.zlib"), zlib(&decision.raw.rgba, 1)?)
        .map_err(|e| format!("write full.rgba.zlib: {e}"))?;

    fs::write(out.join("strip.png"), &decision_strip.production_png)
        .map_err(|e| format!("write strip.png: {e}"))?;
    fs::write(
        out.join("strip.fast.png"),
        encode_png(&decision_strip.raw, PngCompression::Fast)?,
    )
    .map_err(|e| format!("write strip.fast.png: {e}"))?;
    fs::write(
        out.join("strip.rgb.bin"),
        decision_strip
            .raw
            .rgb
            .as_ref()
            .ok_or_else(|| "decision strip is not opaque".to_string())?,
    )
    .map_err(|e| format!("write strip.rgb.bin: {e}"))?;
    fs::write(out.join("strip.rgba.bin"), &decision_strip.raw.rgba)
        .map_err(|e| format!("write strip.rgba.bin: {e}"))?;
    fs::write(
        out.join("strip.rgb.zlib"),
        zlib(decision_strip.raw.rgb.as_ref().unwrap(), 1)?,
    )
    .map_err(|e| format!("write strip.rgb.zlib: {e}"))?;
    fs::write(
        out.join("strip.rgba.zlib"),
        zlib(&decision_strip.raw.rgba, 1)?,
    )
    .map_err(|e| format!("write strip.rgba.zlib: {e}"))?;

    fs::write(
        out.join("meta.txt"),
        format!(
            "full_w={FULL_W}\nfull_h={FULL_H}\nstrip_w={FULL_W}\nstrip_h=80\ncols={COLS}\nrows={CONTENT_ROWS}\ndest_y=1488\n"
        ),
    )
    .map_err(|e| format!("write meta: {e}"))?;

    Ok(report)
}

/// Returns the file names the terminal helper expects, with their format.
pub fn artifact_cases() -> &'static [(&'static str, &'static str)] {
    &[
        ("full.png", "png"),
        ("full.fast.png", "png"),
        ("full.rgb.bin", "rgb"),
        ("full.rgba.bin", "rgba"),
        ("full.rgb.zlib", "rgb-zlib"),
        ("full.rgba.zlib", "rgba-zlib"),
        ("strip.png", "png"),
        ("strip.fast.png", "png"),
        ("strip.rgb.bin", "rgb"),
        ("strip.rgba.bin", "rgba"),
        ("strip.rgb.zlib", "rgb-zlib"),
        ("strip.rgba.zlib", "rgba-zlib"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "manual wire-format diagnostic; run with --ignored"]
    fn wire_format_bench() {
        let report = run_bench().expect("benchmark");
        print!("{report}");
        assert!(report.contains("parity.decision_full=exact"));
        assert!(report.contains("parity.long_full=exact"));
        assert!(report.contains("parity.transparent_synthetic=exact"));
        assert!(report.contains("parity.decision-strip_format=exact"));
        assert!(report.contains("parity.long-strip_format=exact"));
        assert!(report.contains("transparent_html.alpha=present"));
        assert!(report.contains("transparent_html.png_vs_rgba=exact"));
        assert!(report.contains("transparent_html.png_fast_vs_rgba=exact"));
    }
}
