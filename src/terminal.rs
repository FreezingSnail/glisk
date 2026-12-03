//! Terminal owner for the Glisk live pager (bead `glisk-2hp.3`).
//!
//! One owner is responsible for:
//!
//! - confirming that the input and output file descriptors refer to the same TTY;
//! - a bounded, shared-budget Ghostty/Kitty graphics + cell-pixel probe;
//! - raw mode, the alternate screen, and cell-based SGR mouse reporting;
//! - retaining input bytes while probe replies are parsed;
//! - transmitting a viewport PNG as one Kitty image with a stable image ID,
//!   explicit cell geometry, cursor preservation, and bounded chunking;
//! - painting one reserved status row above/below that geometry;
//! - recomputing geometry on resize and validating every dimension;
//! - removing the owned image and restoring saved terminal modes on normal quit,
//!   interrupt (`0x03` read in raw mode), and every handled error.
//!
//! The module is deliberately not wired into `main.rs` yet: bead `glisk-2hp.8`
//! owns that integration. The API and ordering contract are documented in
//! `docs/terminal-session.md`.
//!
//! Startup order is fixed: the caller validates/loads the document first, then
//! calls [`TerminalOwner::open`]. Probing (or tmux pane validation) happens
//! before the alternate screen is entered, so a failure leaves the normal
//! screen untouched and maps to the caller's plain-text path. The returned
//! error distinguishes timeout, unsupported graphics, unexpected replies,
//! missing geometry, incomplete replies, and actionable tmux failures.
//!
//! Inside tmux the owner does not probe the pane PTY: `crate::tmux` validates
//! the pane and attached Ghostty client instead, and the owner wraps every
//! graphics command for passthrough and paints a Unicode placeholder grid as
//! ordinary pane output.

use std::{
    collections::VecDeque,
    env,
    ffi::OsString,
    fmt,
    fs::{File, OpenOptions},
    io,
    os::fd::{AsRawFd, RawFd},
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use flate2::{Compression, write::ZlibEncoder};

use crate::tmux::{self, TmuxError, TmuxPane};

/// Stable image id (`"GLIS"`). Every frame replaces this one image.
pub const DEFAULT_IMAGE_ID: u32 = 0x474c_4953;
/// Shared budget for both probe queries, matching the feasibility note.
pub const DEFAULT_PROBE_BUDGET: Duration = Duration::from_millis(250);
/// One terminal row is reserved for search/status text.
pub const DEFAULT_STATUS_ROWS: u16 = 1;
/// Starting CSS width of one terminal column; the device scale is derived from
/// the measured cell width.
pub const DEFAULT_CSS_PX_PER_COLUMN: f64 = 8.0;
/// Base64 payload bytes per Kitty chunk.
pub const DEFAULT_CHUNK_BYTES: usize = 4000;
/// Kitty protocol chunk payload ceiling.
pub const MAX_CHUNK_BYTES: usize = 4096;
/// Provisional viewport raster budget from `FEASIBILITY.md`.
pub const MAX_RASTER_PIXELS: u32 = 8_388_608;
/// Provisional encoded PNG budget from `FEASIBILITY.md`.
pub const MAX_PNG_BYTES: usize = 4 * 1024 * 1024;
/// Bound on the base64 frame before Kitty framing.
pub const MAX_ENCODED_BYTES: usize = 4 * 1024 * 1024;

const PROBE_IMAGE_ID: u32 = 31;
const MAX_CELL_PX: u16 = 4096;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Viewport raster size from a PNG IHDR chunk. Invalid or synthetic test
/// payloads fall back to the validated geometry at the call site.
fn png_raster_size(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || &png[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(png[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(png[20..24].try_into().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}
#[derive(Debug, Clone, Copy)]
enum PayloadKind {
    Png,
    Zlib(SurfaceChannels),
}

impl PayloadKind {
    /// Kitty control fragment ending in a comma, shared by every chunk header.
    fn format_field(self, width: u32, height: u32) -> String {
        match self {
            Self::Png => "f=100,".to_string(),
            Self::Zlib(channels) => format!("f={},s={width},v={height},o=z,", channels.format_id()),
        }
    }

    fn frame_transport(self) -> FrameTransport {
        match self {
            Self::Png => FrameTransport::Png,
            Self::Zlib(channels) => channels.frame_transport(),
        }
    }
}

/// zlib level 1 (fast) straight RGB/RGBA. Matches the measured wire-format
/// recommendation: it compresses in a few milliseconds and the terminal
/// decodes it faster than PNG.
fn compress_surface(surface: &Surface<'_>) -> Result<Vec<u8>, TerminalError> {
    use std::io::Write as _;

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(surface.data)
        .map_err(|err| TerminalError::SurfaceEncode(format!("zlib: {err}")))?;
    encoder
        .finish()
        .map_err(|err| TerminalError::SurfaceEncode(format!("zlib: {err}")))
}

/// Encode a surface as PNG for the fallback path. This is intentionally only
/// reached when zlib is unavailable, rejected, or over the encoded cap.
fn encode_surface_png(surface: &Surface<'_>) -> Result<Vec<u8>, TerminalError> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, surface.width, surface.height);
        encoder.set_color(match surface.channels {
            SurfaceChannels::Rgb => png::ColorType::Rgb,
            SurfaceChannels::Rgba => png::ColorType::Rgba,
        });
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|err| TerminalError::SurfaceEncode(err.to_string()))?;
        writer
            .write_image_data(surface.data)
            .map_err(|err| TerminalError::SurfaceEncode(err.to_string()))?;
    }
    Ok(out)
}

const SAVE_CURSOR: &[u8] = b"\x1b7";
const RESTORE_CURSOR: &[u8] = b"\x1b8";
// Button events and wheel reports, encoded as SGR cell coordinates. These
// sequences go to the pane itself in tmux, just like the alternate screen.
const ENTER_SCREEN: &[u8] = b"\x1b[?1049h\x1b[?25l\x1b[?1006h\x1b[?1000h";
const LEAVE_SCREEN: &[u8] = b"\x1b[?1000l\x1b[?1006l\x1b[?25h\x1b[?1049l";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Deterministic probe outcomes. All of these select the caller's plain-text
/// path; they never fall back to guessed cell geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeFailureKind {
    /// No required reply arrived inside the shared budget.
    Timeout,
    /// The graphics query got an explicit negative reply, or no graphics reply
    /// while the cell query was answered.
    UnsupportedGraphics,
    /// A reply was present but malformed, for a foreign image id, or otherwise
    /// not a protocol reply this owner accepts.
    UnexpectedReply,
    /// Graphics support was acknowledged but no usable cell size was reported.
    MissingGeometry,
    /// The deadline arrived with a partial escape sequence still buffered.
    IncompleteReply,
}

impl ProbeFailureKind {
    /// Stable diagnostic label, useful for metrics and tests.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::UnsupportedGraphics => "unsupported-graphics",
            Self::UnexpectedReply => "unexpected-reply",
            Self::MissingGeometry => "missing-geometry",
            Self::IncompleteReply => "incomplete-reply",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeError {
    pub kind: ProbeFailureKind,
    pub detail: String,
    pub elapsed: Duration,
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "terminal probe {}: {}", self.kind.as_str(), self.detail)
    }
}

#[derive(Debug, Clone)]
pub struct GeometryError {
    pub detail: String,
}

impl fmt::Display for GeometryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "terminal geometry: {}", self.detail)
    }
}

#[derive(Debug)]
pub enum TerminalError {
    Config(String),
    NotATerminal(&'static str),
    NotSameTerminal,
    TtyOpen(String),
    RawMode(String),
    Size(String),
    Probe(ProbeError),
    Geometry(GeometryError),
    Tmux(TmuxError),
    InvalidPng,
    /// A raw surface had inconsistent dimensions, channels, or length.
    InvalidSurface(String),
    /// Encoding a raw surface as the PNG fallback failed.
    SurfaceEncode(String),
    /// A two-frame scroll patch was malformed or did not fit the established
    /// image geometry. No scroll commands were written.
    InvalidScrollPatch(String),
    /// A compose, patch, or frame-copy reply was negative, unexpected, or
    /// missing before the bounded deadline.
    Protocol(String),
    FrameTooLarge {
        png_bytes: usize,
        encoded_bytes: usize,
        limit: usize,
    },
    InputClosed,
    Finished,
    Io {
        op: &'static str,
        source: io::Error,
    },
}

impl fmt::Display for TerminalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(detail) => write!(f, "terminal config: {detail}"),
            Self::NotATerminal(which) => write!(f, "{which} is not a terminal"),
            Self::NotSameTerminal => {
                write!(f, "input and output refer to different terminals")
            }
            Self::TtyOpen(detail) => write!(f, "cannot open controlling terminal: {detail}"),
            Self::RawMode(detail) => write!(f, "raw mode: {detail}"),
            Self::Size(detail) => write!(f, "terminal size: {detail}"),
            Self::Probe(err) => write!(f, "{err}"),
            Self::Geometry(err) => write!(f, "{err}"),
            Self::Tmux(err) => write!(f, "{err}"),
            Self::InvalidPng => write!(f, "frame is not a PNG"),
            Self::InvalidSurface(detail) => write!(f, "invalid surface: {detail}"),
            Self::SurfaceEncode(detail) => write!(f, "surface PNG encode failed: {detail}"),
            Self::InvalidScrollPatch(detail) => write!(f, "invalid scroll patch: {detail}"),
            Self::Protocol(detail) => write!(f, "terminal protocol: {detail}"),
            Self::FrameTooLarge {
                png_bytes,
                encoded_bytes,
                limit,
            } => write!(
                f,
                "frame too large: {png_bytes} PNG bytes, {encoded_bytes} encoded bytes, limit {limit}"
            ),
            Self::InputClosed => write!(f, "terminal input closed"),
            Self::Finished => write!(f, "terminal session already finished"),
            Self::Io { op, source } => write!(f, "{op}: {source}"),
        }
    }
}

impl std::error::Error for TerminalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Tmux(err) => Some(err),
            _ => None,
        }
    }
}

impl From<GeometryError> for TerminalError {
    fn from(value: GeometryError) -> Self {
        Self::Geometry(value)
    }
}

// ---------------------------------------------------------------------------
// Environment hints (diagnostics only)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphicsHint {
    Ghostty,
    Kitty,
    WezTerm,
    Other(String),
    Unknown,
}

/// What the process environment proves about Ghostty frame editing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameEditingEvidence {
    /// Positive `TERM_PROGRAM=ghostty` + `TERM_PROGRAM_VERSION>=1.4` evidence.
    Supported,
    /// Explicitly old, unusable, or non-Ghostty identity.
    Unsupported,
    /// Ghostty-shaped hints without positive version evidence; XTVERSION can
    /// supply it.
    NeedsProbe,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentHint {
    pub term_program: Option<String>,
    pub term_program_version: Option<String>,
    pub term: Option<String>,
    pub kitty_window: bool,
    pub graphics: GraphicsHint,
}

impl EnvironmentHint {
    /// Read environment variables. These never decide the plain/live mode or
    /// supply geometry; the only feature decision is the explicit Ghostty
    /// frame-editing gate in [`Self::frame_editing_supported`].
    pub fn detect() -> Self {
        Self::detect_from(|key| env::var_os(key))
    }

    /// Testable form of [`Self::detect`]: `lookup` returns an environment
    /// variable value by name. `KITTY_WINDOW_ID` is tested for presence
    /// before decoding, so a non-UTF8 value still selects the Kitty path.
    fn detect_from(mut lookup: impl FnMut(&str) -> Option<OsString>) -> Self {
        let term_program = lookup("TERM_PROGRAM").and_then(|value| value.into_string().ok());
        let term_program_version =
            lookup("TERM_PROGRAM_VERSION").and_then(|value| value.into_string().ok());
        let term = lookup("TERM").and_then(|value| value.into_string().ok());
        let kitty_window = lookup("KITTY_WINDOW_ID").is_some();
        let graphics = classify_graphics(term_program.as_deref(), term.as_deref(), kitty_window);
        Self {
            term_program,
            term_program_version,
            term,
            kitty_window,
            graphics,
        }
    }

    /// Capability evidence without asking the terminal.
    ///
    /// A successful basic Kitty query proves drawing support, not animation
    /// frame editing. Ghostty 1.4.0 implements `a=f` frame overwrite but
    /// predates Kitty's feature query, so the direct path gates on Ghostty's
    /// own identity instead of assuming the action from the basic query.
    ///
    /// `TERM_PROGRAM=ghostty` plus a parsed `TERM_PROGRAM_VERSION>=1.4` is
    /// positive evidence on its own. An explicit older or unparseable version
    /// keeps the non-destructive full-frame path. Everything else that still
    /// looks like Ghostty (a stripped program name, a missing version, or a
    /// lone compatible version without a program name) is
    /// [`FrameEditingEvidence::NeedsProbe`]: the owner asks XTVERSION and only
    /// a `ghostty >=1.4` reply enables edits.
    pub fn frame_editing_evidence(&self) -> FrameEditingEvidence {
        if !matches!(self.graphics, GraphicsHint::Ghostty) {
            return FrameEditingEvidence::Unsupported;
        }
        let program_is_ghostty = self
            .term_program
            .as_deref()
            .is_some_and(|program| program.eq_ignore_ascii_case("ghostty"));
        match self
            .term_program_version
            .as_deref()
            .map(str::trim)
            .filter(|version| !version.is_empty())
        {
            Some(version) => match parse_program_version(version) {
                Some(version) if version >= MIN_FRAME_EDITING_GHOSTTY => {
                    if program_is_ghostty {
                        FrameEditingEvidence::Supported
                    } else {
                        // A compatible version without a Ghostty program name
                        // is not positive identity; ask the terminal.
                        FrameEditingEvidence::NeedsProbe
                    }
                }
                // An explicit pre-1.4 (or unusable) version is authoritative
                // and never enables edits through the probe fallback.
                Some(_) | None => FrameEditingEvidence::Unsupported,
            },
            None => FrameEditingEvidence::NeedsProbe,
        }
    }

    /// Environment-only gate. The terminal owner additionally accepts a
    /// proven XTVERSION reply when this returns
    /// [`FrameEditingEvidence::NeedsProbe`].
    pub fn frame_editing_supported(&self) -> bool {
        self.frame_editing_evidence() == FrameEditingEvidence::Supported
    }
}

fn classify_graphics(
    term_program: Option<&str>,
    term: Option<&str>,
    kitty_window: bool,
) -> GraphicsHint {
    if let Some(program) = term_program.filter(|program| !program.is_empty()) {
        if program.eq_ignore_ascii_case("ghostty") {
            return GraphicsHint::Ghostty;
        }
        if program.eq_ignore_ascii_case("wezterm") {
            return GraphicsHint::WezTerm;
        }
    }
    // Some launchers strip TERM_PROGRAM but leave Ghostty's own terminfo
    // name. Only use it when no other program identity is present.
    if term_program.is_none_or(|program| program.trim().is_empty())
        && !kitty_window
        && term.is_some_and(|term| term.eq_ignore_ascii_case("xterm-ghostty"))
    {
        return GraphicsHint::Ghostty;
    }
    if term.is_some_and(|term| term.contains("kitty")) || kitty_window {
        return GraphicsHint::Kitty;
    }
    if let Some(program) = term_program.filter(|program| !program.is_empty()) {
        return GraphicsHint::Other(program.to_string());
    }
    if let Some(term) = term.filter(|term| !term.is_empty()) {
        return GraphicsHint::Other(term.to_string());
    }
    GraphicsHint::Unknown
}

/// First Ghostty version with the verified `a=f` existing-frame overwrite path.
const MIN_FRAME_EDITING_GHOSTTY: (u32, u32) = (1, 4);

/// Pick the default full-frame transport from evidence already collected.
///
/// Kitty's protocol defines zlib-compressed direct data (`o=z`), and the
/// direct Ghostty 1.4.0 path with frame editing is the verified renderer. Both
/// still keep the PNG fallback: the first zlib full frame requires an `OK`
/// reply, and any failure downgrades the session. Any other environment stays
/// on PNG.
fn default_surface_transport(
    environment: &EnvironmentHint,
    identity: Option<&TerminalIdentity>,
    frame_editing: bool,
) -> SurfaceTransport {
    let identity_named =
        |name: &str| identity.is_some_and(|identity| identity.name.eq_ignore_ascii_case(name));
    let kitty = matches!(environment.graphics, GraphicsHint::Kitty)
        || environment.kitty_window
        || identity_named("kitty");
    let ghostty =
        matches!(environment.graphics, GraphicsHint::Ghostty) || identity_named("ghostty");
    if kitty {
        return SurfaceTransport::Zlib;
    }
    if ghostty && frame_editing {
        return SurfaceTransport::Zlib;
    }
    SurfaceTransport::Png
}

fn parse_program_version(value: &str) -> Option<(u32, u32)> {
    let value = value.trim();
    let value = value.split(['-', ' ']).next().unwrap_or(value);
    let mut parts = value.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts
        .next()?
        .trim_end_matches(|c: char| c.is_ascii_alphabetic())
        .parse::<u32>()
        .ok()?;
    Some((major, minor))
}

/// A decoded XTVERSION (DCS `>|`) reply. Ghostty 1.4.0 answers
/// `CSI > 0 q` with `ESC P > | ghostty <version> ESC \` (no spaces around the
/// delimiters).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalIdentity {
    pub name: String,
    pub version_text: String,
    pub version: Option<(u32, u32)>,
}

impl TerminalIdentity {
    /// Positive evidence for the verified `a=f` path: a Ghostty identity at
    /// 1.4 or newer. Any other name, version, or malformed value is a no.
    pub fn supports_frame_editing(&self) -> bool {
        self.name.eq_ignore_ascii_case("ghostty")
            && self
                .version
                .is_some_and(|version| version >= MIN_FRAME_EDITING_GHOSTTY)
    }

    pub fn describe(&self) -> String {
        if self.version_text.is_empty() {
            self.name.clone()
        } else {
            format!("{} {}", self.name, self.version_text)
        }
    }
}

/// Parse the body of a DCS `>|` reply (without the DCS prefix or terminator).
/// Ghostty uses `name version`; some terminals use `name(version)`.
fn parse_xtversion(body: &[u8]) -> Option<TerminalIdentity> {
    let body = body.strip_prefix(b">|")?;
    let text = std::str::from_utf8(body).ok()?.trim();
    let split = text.find([' ', '(']);
    let (name, rest) = match split {
        Some(index) => (&text[..index], &text[index..]),
        None => (text, ""),
    };
    if name.is_empty() {
        return None;
    }
    let version_text = rest
        .trim_start_matches([' ', '('])
        .trim_end_matches(')')
        .trim();
    Some(TerminalIdentity {
        name: name.to_string(),
        version_text: version_text.to_string(),
        version: parse_program_version(version_text),
    })
}

// ---------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellPixels {
    width: u16,
    height: u16,
}

impl CellPixels {
    /// Cell pixels must be positive and plausible. Zero or implausible values
    /// are a probe failure, not something to guess around.
    pub fn new(width: u16, height: u16) -> Option<Self> {
        if (1..=MAX_CELL_PX).contains(&width) && (1..=MAX_CELL_PX).contains(&height) {
            Some(Self { width, height })
        } else {
            None
        }
    }

    pub fn width(self) -> u16 {
        self.width
    }

    pub fn height(self) -> u16 {
        self.height
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    cols: u16,
    rows: u16,
    content_rows: u16,
    cell: CellPixels,
    physical_w: u32,
    physical_h: u32,
    css_w: f64,
    css_h: f64,
    scale: f64,
    status_rows: u16,
}

impl Geometry {
    pub fn compute(
        cols: u16,
        rows: u16,
        cell: CellPixels,
        status_rows: u16,
    ) -> Result<Self, GeometryError> {
        Self::compute_with_cap(cols, rows, cell, status_rows, MAX_RASTER_PIXELS)
    }

    pub fn compute_with_cap(
        cols: u16,
        rows: u16,
        cell: CellPixels,
        status_rows: u16,
        max_raster_pixels: u32,
    ) -> Result<Self, GeometryError> {
        if status_rows == 0 {
            return Err(GeometryError {
                detail: "status row count must be positive".to_string(),
            });
        }
        if cols < 2 {
            return Err(GeometryError {
                detail: format!("too few columns: {cols}"),
            });
        }
        if rows <= status_rows {
            return Err(GeometryError {
                detail: format!(
                    "no content rows: {rows} total rows with {status_rows} status rows"
                ),
            });
        }
        let content_rows = rows - status_rows;
        let physical_w = u32::from(cols) * u32::from(cell.width);
        let physical_h = u32::from(content_rows) * u32::from(cell.height);
        let pixels = u64::from(physical_w) * u64::from(physical_h);
        if pixels > u64::from(max_raster_pixels) {
            return Err(GeometryError {
                detail: format!(
                    "raster {physical_w}x{physical_h} exceeds {max_raster_pixels} pixels"
                ),
            });
        }
        let scale = f64::from(cell.width) / DEFAULT_CSS_PX_PER_COLUMN;
        if !scale.is_finite() || scale <= 0.0 {
            return Err(GeometryError {
                detail: "invalid device scale".to_string(),
            });
        }
        let css_w = f64::from(physical_w) / scale;
        let css_h = f64::from(physical_h) / scale;
        if !css_w.is_finite() || !css_h.is_finite() || css_w <= 0.0 || css_h <= 0.0 {
            return Err(GeometryError {
                detail: "invalid CSS viewport".to_string(),
            });
        }
        Ok(Self {
            cols,
            rows,
            content_rows,
            cell,
            physical_w,
            physical_h,
            css_w,
            css_h,
            scale,
            status_rows,
        })
    }

    pub fn cols(self) -> u16 {
        self.cols
    }

    pub fn rows(self) -> u16 {
        self.rows
    }

    pub fn content_rows(self) -> u16 {
        self.content_rows
    }

    pub fn status_rows(self) -> u16 {
        self.status_rows
    }

    pub fn cell(self) -> CellPixels {
        self.cell
    }

    pub fn physical_size(self) -> (u32, u32) {
        (self.physical_w, self.physical_h)
    }

    pub fn css_size(self) -> (f64, f64) {
        (self.css_w, self.css_h)
    }

    /// Center of a zero-based content cell in viewport-relative CSS pixels.
    pub fn content_cell_center(self, col: u16, row: u16) -> Option<(f32, f32)> {
        if col >= self.cols || row >= self.content_rows {
            return None;
        }
        let x = (f64::from(col) + 0.5) * self.css_w / f64::from(self.cols);
        let y = (f64::from(row) + 0.5) * self.css_h / f64::from(self.content_rows);
        Some((x as f32, y as f32))
    }

    pub fn scale(self) -> f64 {
        self.scale
    }
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TerminalConfig {
    pub probe_budget: Duration,
    pub status_rows: u16,
    pub chunk_bytes: usize,
    pub image_id: u32,
    pub max_png_bytes: usize,
    pub max_encoded_bytes: usize,
    pub max_raster_pixels: u32,
    /// Override the terminal's frame-editing capability. `None` uses the
    /// verified Ghostty gate for direct terminals and tmux detection for panes.
    pub frame_editing: Option<bool>,
    /// Override the full-frame surface transport. `None` selects zlib RGB/RGBA
    /// only for direct Kitty/Ghostty terminals that passed the graphics probe,
    /// and PNG everywhere else. tmux always defaults to PNG.
    pub surface_transport: Option<SurfaceTransport>,
    /// Test-only environment override so PTY tests do not depend on the
    /// developer's shell.
    #[cfg(test)]
    pub environment: Option<EnvironmentHint>,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            probe_budget: DEFAULT_PROBE_BUDGET,
            status_rows: DEFAULT_STATUS_ROWS,
            chunk_bytes: DEFAULT_CHUNK_BYTES,
            image_id: DEFAULT_IMAGE_ID,
            max_png_bytes: MAX_PNG_BYTES,
            max_encoded_bytes: MAX_ENCODED_BYTES,
            max_raster_pixels: MAX_RASTER_PIXELS,
            frame_editing: None,
            surface_transport: None,
            #[cfg(test)]
            environment: None,
        }
    }
}

impl TerminalConfig {
    pub fn validate(&self) -> Result<(), TerminalError> {
        if self.probe_budget.is_zero() {
            return Err(TerminalError::Config(
                "probe budget must be positive".to_string(),
            ));
        }
        if self.status_rows == 0 {
            return Err(TerminalError::Config(
                "status rows must be positive".to_string(),
            ));
        }
        if self.chunk_bytes == 0 || self.chunk_bytes > MAX_CHUNK_BYTES {
            return Err(TerminalError::Config(format!(
                "chunk bytes must be 1..={MAX_CHUNK_BYTES}"
            )));
        }
        if self.image_id == 0 || self.image_id == PROBE_IMAGE_ID {
            return Err(TerminalError::Config(
                "image id must be non-zero and distinct from the probe id".to_string(),
            ));
        }
        if self.max_png_bytes == 0 || self.max_encoded_bytes == 0 {
            return Err(TerminalError::Config(
                "frame limits must be positive".to_string(),
            ));
        }
        if self.max_raster_pixels == 0 {
            return Err(TerminalError::Config(
                "raster pixel limit must be positive".to_string(),
            ));
        }
        Ok(())
    }

    pub fn with_probe_budget(mut self, budget: Duration) -> Self {
        self.probe_budget = budget;
        self
    }

    pub fn with_chunk_bytes(mut self, bytes: usize) -> Self {
        self.chunk_bytes = bytes;
        self
    }

    pub fn with_png_limit(mut self, bytes: usize) -> Self {
        self.max_png_bytes = bytes;
        self
    }

    #[cfg(test)]
    pub fn with_frame_editing(mut self, supported: bool) -> Self {
        self.frame_editing = Some(supported);
        self
    }

    pub fn with_surface_transport(mut self, transport: SurfaceTransport) -> Self {
        self.surface_transport = Some(transport);
        self
    }

    #[cfg(test)]
    pub fn with_environment(mut self, environment: EnvironmentHint) -> Self {
        self.environment = Some(environment);
        self
    }
}

// ---------------------------------------------------------------------------
// TTY helpers
// ---------------------------------------------------------------------------

pub fn is_tty(fd: RawFd) -> bool {
    // SAFETY: isatty only inspects the descriptor.
    unsafe { libc::isatty(fd) == 1 }
}

/// True when both descriptors are TTYs for the same terminal device.
pub fn same_tty(a: RawFd, b: RawFd) -> bool {
    if !is_tty(a) || !is_tty(b) {
        return false;
    }
    let (Some(sa), Some(sb)) = (fstat(a), fstat(b)) else {
        return false;
    };
    if sa.st_rdev != 0 || sb.st_rdev != 0 {
        sa.st_rdev == sb.st_rdev
    } else {
        sa.st_dev == sb.st_dev && sa.st_ino == sb.st_ino
    }
}

fn fstat(fd: RawFd) -> Option<libc::stat> {
    // SAFETY: st is zeroed and the kernel writes it on success.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) == 0 {
            Some(st)
        } else {
            None
        }
    }
}

fn tty_name(fd: RawFd) -> Option<String> {
    let mut buffer = [0i8; 256];
    // SAFETY: buffer is writable for its full length.
    let rc = unsafe { libc::ttyname_r(fd, buffer.as_mut_ptr(), buffer.len()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: ttyname_r wrote a NUL-terminated string in buffer.
    let cstr = unsafe { std::ffi::CStr::from_ptr(buffer.as_ptr()) };
    Some(cstr.to_string_lossy().into_owned())
}

pub fn terminal_size(fd: RawFd) -> io::Result<(u16, u16)> {
    // SAFETY: winsize is plain data and TIOCGWINSZ writes it on success.
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((ws.ws_col, ws.ws_row))
    }
}

/// Input descriptor for the pager. `stdin` is used when it is the stdout TTY;
/// otherwise the device name behind stdout is opened directly. On macOS
/// `fstat`/`poll` on the `/dev/tty` pseudo-device do not identify the
/// underlying pts, so opening the name is what makes piped stdin interactive.
fn open_input(output_fd: RawFd) -> Result<(RawFd, Option<File>), TerminalError> {
    let stdin_fd = libc::STDIN_FILENO;
    if is_tty(stdin_fd) && same_tty(stdin_fd, output_fd) {
        return Ok((stdin_fd, None));
    }
    let name = tty_name(output_fd).ok_or(TerminalError::NotSameTerminal)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&name)
        .map_err(|err| TerminalError::TtyOpen(err.to_string()))?;
    let fd = file.as_raw_fd();
    if !is_tty(fd) {
        return Err(TerminalError::NotATerminal("controlling terminal"));
    }
    Ok((fd, Some(file)))
}

// ---------------------------------------------------------------------------
// Raw mode and descriptor I/O
// ---------------------------------------------------------------------------

fn read_termios(fd: RawFd) -> io::Result<libc::termios> {
    // SAFETY: termios is zeroed and filled by tcgetattr.
    unsafe {
        let mut term: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut term) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(term)
    }
}

fn set_raw(fd: RawFd) -> io::Result<()> {
    let original = read_termios(fd)?;
    let mut raw = original;
    // SAFETY: cfmakeraw only mutates the provided termios value.
    unsafe { libc::cfmakeraw(&mut raw) };
    raw.c_cc[libc::VMIN] = 1;
    raw.c_cc[libc::VTIME] = 0;
    // SAFETY: tcsetattr applies the termios value to this terminal.
    let rc = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn restore_termios(fd: RawFd, saved: &libc::termios) -> io::Result<()> {
    // SAFETY: tcsetattr applies the saved termios value.
    let rc = unsafe { libc::tcsetattr(fd, libc::TCSANOW, saved) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn write_fd(fd: RawFd, bytes: &[u8]) -> io::Result<()> {
    let mut offset = 0;
    while offset < bytes.len() {
        // SAFETY: the pointer and length are valid for this call.
        let written =
            unsafe { libc::write(fd, bytes[offset..].as_ptr().cast(), bytes.len() - offset) };
        if written < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short terminal write",
            ));
        }
        offset += written as usize;
    }
    Ok(())
}

fn read_fd(fd: RawFd, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        // SAFETY: the buffer pointer and length are valid for this call.
        let read = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if read < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(read as usize);
    }
}

fn poll_readable(fd: RawFd, timeout: Duration) -> io::Result<bool> {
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
    loop {
        // SAFETY: pfd is a single initialized pollfd.
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            return Ok(false);
        }
        if pfd.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            return Err(io::Error::other("terminal descriptor error"));
        }
        return Ok(true);
    }
}

// ---------------------------------------------------------------------------
// Reply / key scanner
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CellDims {
    width: u16,
    height: u16,
}

impl CellDims {
    fn cell(self) -> Option<CellPixels> {
        CellPixels::new(self.width, self.height)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum KittyReply {
    Ok { frame: Option<u32> },
    Negative(String),
}

#[derive(Debug, Default)]
struct Scan {
    keys: Vec<u8>,
    cell: Option<CellDims>,
    kitty: Vec<KittyReply>,
    unexpected: Option<String>,
    incomplete: bool,
    saw_protocol: bool,
    /// A DCS `>|` XTVERSION reply was consumed (parsed or not).
    saw_xtversion: bool,
    xtversion: Option<TerminalIdentity>,
}

/// Scan a complete prefix of `bytes`. The returned count is the consumed
/// length; anything left is an incomplete escape sequence that the caller must
/// retain for the next read.
fn scan_bytes(bytes: &[u8]) -> (usize, Scan) {
    scan_bytes_for_image(bytes, PROBE_IMAGE_ID)
}

/// Scan replies addressed to `image_id`. The probe uses its own image id; the
/// live owner uses its viewport id while waiting for compose/patch replies.
fn scan_bytes_for_image(bytes: &[u8], image_id: u32) -> (usize, Scan) {
    let mut scan = Scan::default();
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte != 0x1b {
            let start = i;
            while i < bytes.len() && bytes[i] != 0x1b {
                i += 1;
            }
            scan.keys.extend_from_slice(&bytes[start..i]);
            continue;
        }

        // An escape at the end of the buffer is ambiguous: it may be a lone
        // Escape key or the start of a sequence. Retain it.
        if i + 1 >= bytes.len() {
            scan.incomplete = true;
            break;
        }

        match bytes[i + 1] {
            b'[' => {
                let start = i + 2;
                let Some(end) = bytes[start..]
                    .iter()
                    .position(|b| (0x40..=0x7e).contains(b))
                    .map(|offset| start + offset)
                else {
                    scan.incomplete = true;
                    break;
                };
                let params = &bytes[start..end];
                let final_byte = bytes[end];
                if final_byte == b't' && params.first() == Some(&b'6') {
                    scan.saw_protocol = true;
                    match parse_cell_params(params) {
                        Ok(cell) => scan.cell = Some(cell),
                        Err(detail) => scan.unexpected = Some(detail),
                    }
                } else {
                    scan.keys.extend_from_slice(&bytes[i..=end]);
                }
                i = end + 1;
            }
            b'_' => {
                // APC ... ST. Kitty replies are `ESC _ G ... ESC \`.
                let Some(rel_end) = find_st(&bytes[i + 2..]) else {
                    scan.incomplete = true;
                    break;
                };
                let payload = &bytes[i + 2..i + 2 + rel_end];
                let consumed = i + 2 + rel_end + 2;
                if payload.first() != Some(&b'G') {
                    scan.keys.extend_from_slice(&bytes[i..consumed]);
                    i = consumed;
                    continue;
                }
                scan.saw_protocol = true;
                match parse_kitty_payload(payload, image_id) {
                    Ok(reply) => scan.kitty.push(reply),
                    Err(detail) => scan.unexpected = Some(detail),
                }
                i = consumed;
            }
            b']' | b'P' => {
                // OSC or DCS. Preserve complete sequences as ordinary bytes;
                // retain incomplete ones. A DCS `>|` XTVERSION reply is a
                // protocol answer, so consume it instead of delivering it as
                // keys.
                let Some(rel_end) = find_string_terminator(&bytes[i + 2..]) else {
                    scan.incomplete = true;
                    break;
                };
                let consumed = i + 2 + rel_end;
                let body = &bytes[i + 2..consumed];
                let body = body
                    .strip_suffix(b"\x1b\\")
                    .or_else(|| body.strip_suffix(b"\x07"))
                    .unwrap_or(body);
                if bytes[i + 1] == b'P' && body.starts_with(b">|") {
                    scan.saw_protocol = true;
                    scan.saw_xtversion = true;
                    scan.xtversion = parse_xtversion(body);
                } else {
                    scan.keys.extend_from_slice(&bytes[i..consumed]);
                }
                i = consumed;
            }
            b'O' => {
                if i + 2 >= bytes.len() {
                    scan.incomplete = true;
                    break;
                }
                scan.keys.extend_from_slice(&bytes[i..i + 3]);
                i += 3;
            }
            _ => {
                // Two-byte escape (Alt+key, save/restore, etc.).
                scan.keys.extend_from_slice(&bytes[i..i + 2]);
                i += 2;
            }
        }
    }
    (i, scan)
}

/// Index of `ESC \` relative to the slice start, if present.
fn find_st(bytes: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'\\' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// OSC ends with BEL or ST; DCS ends with ST. Return the consumed length.
fn find_string_terminator(bytes: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x07 {
            return Some(i + 1);
        }
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
            return Some(i + 2);
        }
        i += 1;
    }
    None
}

fn parse_cell_params(params: &[u8]) -> Result<CellDims, String> {
    let parts: Vec<&[u8]> = params.split(|b| *b == b';').collect();
    if parts.len() != 3 || parts[0] != b"6" {
        return Err(format!(
            "malformed cell-size reply: {}",
            String::from_utf8_lossy(params)
        ));
    }
    let height = parse_u16(parts[1]).ok_or_else(|| "malformed cell height".to_string())?;
    let width = parse_u16(parts[2]).ok_or_else(|| "malformed cell width".to_string())?;
    Ok(CellDims { width, height })
}

fn parse_u16(bytes: &[u8]) -> Option<u16> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn parse_kitty_payload(payload: &[u8], expected_image_id: u32) -> Result<KittyReply, String> {
    let body = payload
        .strip_prefix(b"G")
        .ok_or_else(|| "malformed Kitty APC".to_string())?;
    let Some(semi) = body.iter().position(|b| *b == b';') else {
        return Err("Kitty reply missing separator".to_string());
    };
    let control = &body[..semi];
    let message = &body[semi + 1..];
    let mut id = None;
    let mut frame = None;
    for key in control.split(|b| *b == b',') {
        if let Some(value) = key.strip_prefix(b"i=") {
            id = parse_u32(value);
        } else if let Some(value) = key.strip_prefix(b"r=") {
            frame = parse_u32(value);
        }
    }
    match id {
        Some(id) if id == expected_image_id => {}
        Some(id) => {
            return Err(format!("Kitty reply for foreign image id {id}"));
        }
        None => return Err("Kitty reply missing image id".to_string()),
    }
    let text = String::from_utf8_lossy(message);
    if text == "OK" {
        Ok(KittyReply::Ok { frame })
    } else if text.starts_with('E') {
        Ok(KittyReply::Negative(text.into_owned()))
    } else {
        Err(format!("unexpected Kitty reply: {text}"))
    }
}

fn parse_u32(bytes: &[u8]) -> Option<u32> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

// ---------------------------------------------------------------------------
// Probe
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    pub cell: CellPixels,
    pub elapsed: Duration,
    /// Decoded `CSI > 0 q` reply, present only when the probe asked for it.
    pub xtversion: Option<TerminalIdentity>,
}

fn probe_terminal(
    input_fd: RawFd,
    output_fd: RawFd,
    budget: Duration,
    keys: &mut Vec<u8>,
    tail: &mut Vec<u8>,
    ask_xtversion: bool,
) -> Result<ProbeReport, ProbeError> {
    let started = Instant::now();
    let deadline = started + budget;
    // `CSI 16 t` asks for the cell size; the Kitty query confirms graphics
    // support without creating an image. When the environment cannot prove
    // Ghostty 1.4+, `CSI > 0 q` asks for XTVERSION in the same shared budget.
    let mut queries = format!("\x1b[16t\x1b_Gi={PROBE_IMAGE_ID},a=q,t=d,f=24,s=1,v=1;AAAA\x1b\\");
    if ask_xtversion {
        queries.push_str("\x1b[>0q");
    }
    if let Err(err) = write_fd(output_fd, queries.as_bytes()) {
        return Err(ProbeError {
            kind: ProbeFailureKind::UnsupportedGraphics,
            detail: format!("cannot write probe: {err}"),
            elapsed: started.elapsed(),
        });
    }

    let mut buffer: Vec<u8> = Vec::new();
    let mut graphics: Option<KittyReply> = None;
    let mut cell: Option<CellDims> = None;
    let mut xtversion: Option<TerminalIdentity> = None;
    let mut identity_answered = !ask_xtversion;
    let mut unexpected: Option<String> = None;
    let mut saw_reply = false;
    #[allow(unused_assignments)]
    let mut incomplete = false;

    loop {
        let (consumed, scan) = scan_bytes(&buffer);
        if consumed > 0 {
            buffer.drain(..consumed);
        }
        incomplete = scan.incomplete;
        saw_reply |= scan.saw_protocol;
        keys.extend_from_slice(&scan.keys);
        if let Some(cell_dims) = scan.cell {
            cell = Some(cell_dims);
        }
        for reply in scan.kitty {
            if let KittyReply::Negative(detail) = &reply {
                return Err(ProbeError {
                    kind: ProbeFailureKind::UnsupportedGraphics,
                    detail: detail.clone(),
                    elapsed: started.elapsed(),
                });
            }
            graphics = Some(reply);
        }
        if scan.saw_xtversion {
            identity_answered = true;
            if scan.xtversion.is_some() {
                xtversion = scan.xtversion;
            }
        }
        if let Some(detail) = scan.unexpected {
            unexpected = Some(detail);
        }

        if let Some(detail) = unexpected {
            return Err(ProbeError {
                kind: ProbeFailureKind::UnexpectedReply,
                detail,
                elapsed: started.elapsed(),
            });
        }
        if graphics.is_some() && cell.and_then(CellDims::cell).is_some() && identity_answered {
            // A reply that began in this read may still be incomplete (for
            // example a partial XTVERSION after the cell and Kitty answers).
            // Hand the unconsumed tail to the live parser instead of dropping
            // it, or its suffix would arrive as ordinary keys.
            *tail = buffer;
            return Ok(ProbeReport {
                cell: cell.and_then(CellDims::cell).expect("checked"),
                elapsed: started.elapsed(),
                xtversion,
            });
        }

        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match poll_readable(input_fd, deadline - now) {
            Ok(false) => break,
            Ok(true) => {
                let mut chunk = [0u8; 1024];
                match read_fd(input_fd, &mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                    Err(err) => {
                        return Err(ProbeError {
                            kind: ProbeFailureKind::Timeout,
                            detail: format!("probe read: {err}"),
                            elapsed: started.elapsed(),
                        });
                    }
                }
            }
            Err(err) => {
                return Err(ProbeError {
                    kind: ProbeFailureKind::Timeout,
                    detail: format!("probe poll: {err}"),
                    elapsed: started.elapsed(),
                });
            }
        }
    }

    // A lone Escape at the deadline is a retained ordinary key, not a partial
    // protocol reply. It is already in `keys`; do not also carry it.
    if buffer.len() >= 2 && buffer[0] == 0x1b {
        incomplete = true;
    }
    if buffer == [0x1b] {
        keys.push(0x1b);
        buffer.clear();
    }

    let elapsed = started.elapsed();
    if graphics.is_none() && cell.is_none() && !saw_reply {
        return Err(ProbeError {
            kind: if incomplete {
                ProbeFailureKind::IncompleteReply
            } else {
                ProbeFailureKind::Timeout
            },
            detail: if incomplete {
                "partial probe reply at deadline".to_string()
            } else {
                "no probe replies before deadline".to_string()
            },
            elapsed,
        });
    }

    match (graphics, cell) {
        (Some(KittyReply::Ok { .. }), Some(dims)) => match dims.cell() {
            Some(cell) => {
                *tail = buffer;
                Ok(ProbeReport {
                    cell,
                    elapsed,
                    xtversion,
                })
            }
            None => Err(ProbeError {
                kind: ProbeFailureKind::MissingGeometry,
                detail: format!("invalid cell size {}x{}", dims.width, dims.height),
                elapsed,
            }),
        },
        (Some(KittyReply::Ok { .. }), None) => Err(ProbeError {
            kind: if incomplete {
                ProbeFailureKind::IncompleteReply
            } else {
                ProbeFailureKind::MissingGeometry
            },
            detail: if incomplete {
                "partial cell-size reply at deadline".to_string()
            } else {
                "graphics supported but no cell size reply".to_string()
            },
            elapsed,
        }),
        (None, Some(_)) => Err(ProbeError {
            kind: ProbeFailureKind::UnsupportedGraphics,
            detail: "cell size answered but graphics query did not".to_string(),
            elapsed,
        }),
        (None, None) => Err(ProbeError {
            kind: if incomplete {
                ProbeFailureKind::IncompleteReply
            } else {
                ProbeFailureKind::Timeout
            },
            detail: "no complete probe replies".to_string(),
            elapsed,
        }),
        (Some(KittyReply::Negative(detail)), _) => Err(ProbeError {
            kind: ProbeFailureKind::UnsupportedGraphics,
            detail,
            elapsed,
        }),
    }
}

// ---------------------------------------------------------------------------
// Input batch
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputBatch {
    /// Keyboard and mouse bytes, exactly as read, with interrupt bytes removed.
    pub bytes: Vec<u8>,
    /// A raw `0x03` was read (raw mode turns Ctrl+C into this byte).
    pub interrupt: bool,
}

impl InputBatch {
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty() && !self.interrupt
    }
}
// ---------------------------------------------------------------------------
// Surface transport
// ---------------------------------------------------------------------------

/// How full frames reach the terminal.
///
/// `Zlib` is the exact-pixel upgrade: straight RGB/RGBA pixels compressed with
/// zlib (`f=24`/`f=32,o=z`). `Png` is the universal fallback for tmux,
/// unverified terminals, encode failures, and anything above the encoded cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceTransport {
    Png,
    Zlib,
}

impl SurfaceTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Zlib => "zlib",
        }
    }
}

/// The wire format actually used by one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameTransport {
    Png,
    ZlibRgb,
    ZlibRgba,
}

impl FrameTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::ZlibRgb => "zlib-rgb",
            Self::ZlibRgba => "zlib-rgba",
        }
    }
}

/// Straight, un-premultiplied pixels for one full viewport surface.
///
/// Opaque frames carry three channels and use Kitty `f=24`; frames with any
/// transparency carry four channels and use `f=32`. The terminal never
/// interprets the alpha channel for RGB data.
#[derive(Debug, Clone, Copy)]
pub struct Surface<'a> {
    pub width: u32,
    pub height: u32,
    pub channels: SurfaceChannels,
    pub data: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceChannels {
    Rgb,
    Rgba,
}

impl SurfaceChannels {
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb => 3,
            Self::Rgba => 4,
        }
    }

    fn format_id(self) -> u8 {
        match self {
            Self::Rgb => 24,
            Self::Rgba => 32,
        }
    }

    fn frame_transport(self) -> FrameTransport {
        match self {
            Self::Rgb => FrameTransport::ZlibRgb,
            Self::Rgba => FrameTransport::ZlibRgba,
        }
    }
}

// ---------------------------------------------------------------------------
// Frame reporting
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameStats {
    pub png_bytes: usize,
    pub encoded_bytes: usize,
    pub chunks: usize,
    pub wire_bytes: usize,
    /// True when the frame re-established the image/placement with `a=T`
    /// instead of editing an existing frame.
    pub full_frame: bool,
    /// Wire format used for this frame.
    pub transport: FrameTransport,
}

/// One bounded two-frame scroll step.
///
/// `strip_png` must contain exactly the newly exposed rows: `abs(delta_y)` rows
/// at the full raster width. The terminal decodes it, checks the rectangle, and
/// re-encodes it as bounded zlib RGB or RGBA for an `a=f` patch.
#[derive(Debug, Clone, Copy)]
pub struct ScrollPatch<'a> {
    /// PNG of the newly exposed strip, exactly `raster_width × |delta_y|`.
    pub strip_png: &'a [u8],
    /// Physical destination row of the strip (`0` when scrolling up, the
    /// bottom edge when scrolling down).
    pub dest_y: u32,
    /// Signed physical shift of retained content. Positive means content moved
    /// toward the top (the caller scrolled down), so the strip is at the
    /// bottom. Negative means the strip is at the top.
    pub delta_y: i32,
}

/// Result of [`TerminalOwner::present_scroll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollOutcome {
    /// The hidden frame was composed, patched, and selected.
    Presented(FrameStats),
    /// This terminal, current state, or identity cannot accept the patch. No
    /// scroll output was written; present a full frame instead.
    NeedsFullFrame,
}

/// Two materialized frames under one image and one stable placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TwoFrameState {
    identity: FrameIdentity,
    /// Currently selected Kitty frame number: root `1` or the second frame `2`.
    visible: u8,
}

// ---------------------------------------------------------------------------
// Terminal owner
// ---------------------------------------------------------------------------

/// How the viewport image is placed in the terminal.
enum Placement {
    /// Direct Kitty placement: the pane is the outer terminal.
    Direct,
    /// Kitty virtual placement through tmux passthrough plus a placeholder grid.
    Tmux(TmuxPane),
}

/// Geometry and raster identity established by the last full image upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameIdentity {
    cols: u16,
    content_rows: u16,
    raster_w: u32,
    raster_h: u32,
}

pub struct TerminalOwner {
    input_fd: RawFd,
    output_fd: RawFd,
    _input_file: Option<File>,
    _output_file: Option<File>,
    saved_termios: Option<libc::termios>,
    config: TerminalConfig,
    geometry: Geometry,
    environment: EnvironmentHint,
    probe: ProbeReport,
    placement: Placement,
    image_id: u32,
    /// Parsed ordinary keys not yet returned to the caller.
    keys_pending: Vec<u8>,
    /// Incomplete escape sequence retained between reads.
    input_buffer: Vec<u8>,
    /// Owner-image replies read while waiting but belonging to a later step.
    pending_replies: VecDeque<KittyReply>,
    image_owned: bool,
    finished: bool,
    /// Last bounded tmux visibility/geometry re-check.
    tmux_last_sync: Instant,
    /// A pane became visible again; redraw the latest frame once.
    tmux_repaint: bool,
    /// Columns and content rows of the placeholder cells already in tmux.
    tmux_grid_size: Option<(u16, u16)>,
    /// The terminal accepts in-place Kitty frame edits (`a=f,r=1,X=1`).
    frame_editing: bool,
    /// Selected full-frame wire format for this session.
    surface_transport: SurfaceTransport,
    /// One successful zlib full frame completed the terminal handshake.
    zlib_confirmed: bool,
    /// Environment evidence already verifies Ghostty 1.4+, so zlib support is
    /// known and the first full frame does not need a synchronous reply.
    zlib_trusted: bool,
    /// Identity of the image and placement established by the last full upload.
    frame_identity: Option<FrameIdentity>,
    /// The next frame must be a full transmit-and-place, not a frame edit.
    force_full_frame: bool,
    /// Opt-in two-frame state. `None` means [`Self::present_scroll`] must not
    /// write and the caller must present a full frame.
    two_frame: Option<TwoFrameState>,
}

impl fmt::Debug for TerminalOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TerminalOwner")
            .field("geometry", &self.geometry)
            .field("image_id", &self.image_id)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl TerminalOwner {
    /// Open the standard TTY for output and the controlling terminal for input.
    ///
    /// `stdout` must be a TTY. If `stdin` is not the same TTY (for example
    /// `cat report.html | glisk -`), `/dev/tty` is opened for input and checked
    /// against the output device. A missing or mismatched TTY is an error, so
    /// the caller can choose plain text.
    #[allow(dead_code)] // Wired in by bead glisk-2hp.8.
    pub fn open() -> Result<Self, TerminalError> {
        Self::open_with_config(TerminalConfig::default())
    }

    #[allow(dead_code)] // Wired in by bead glisk-2hp.8.
    pub fn open_with_config(config: TerminalConfig) -> Result<Self, TerminalError> {
        config.validate()?;
        let output_fd = libc::STDOUT_FILENO;
        if !is_tty(output_fd) {
            return Err(TerminalError::NotATerminal("stdout"));
        }
        let (input_fd, input_file) = open_input(output_fd)?;

        if tmux::is_candidate() {
            let pane = tmux::detect().map_err(TerminalError::Tmux)?;
            return Self::establish_tmux(input_fd, output_fd, input_file, pane, config);
        }

        Self::establish(input_fd, output_fd, input_file, None, config)
    }

    /// Test/integration constructor. The descriptors must both be TTYs for the
    /// same terminal; neither is closed by the owner.
    pub fn from_fds(
        input_fd: RawFd,
        output_fd: RawFd,
        config: TerminalConfig,
    ) -> Result<Self, TerminalError> {
        Self::establish(input_fd, output_fd, None, None, config)
    }

    fn establish(
        input_fd: RawFd,
        output_fd: RawFd,
        input_file: Option<File>,
        output_file: Option<File>,
        config: TerminalConfig,
    ) -> Result<Self, TerminalError> {
        config.validate()?;
        if !is_tty(input_fd) {
            return Err(TerminalError::NotATerminal("input"));
        }
        if !is_tty(output_fd) {
            return Err(TerminalError::NotATerminal("output"));
        }
        // When input was opened from the stdout terminal device, the shared
        // probe below is the authoritative same-terminal check. `from_fds`
        // callers still get the strict device comparison.
        if input_file.is_none() && !same_tty(input_fd, output_fd) {
            return Err(TerminalError::NotSameTerminal);
        }

        let saved =
            read_termios(input_fd).map_err(|err| TerminalError::RawMode(err.to_string()))?;
        set_raw(input_fd).map_err(|err| TerminalError::RawMode(err.to_string()))?;

        #[cfg(test)]
        let environment = config
            .environment
            .clone()
            .unwrap_or_else(EnvironmentHint::detect);
        #[cfg(not(test))]
        let environment = EnvironmentHint::detect();
        // Only ask the terminal when the environment cannot prove frame
        // editing on its own and the caller did not override the decision.
        let ask_xtversion = config.frame_editing.is_none()
            && environment.frame_editing_evidence() == FrameEditingEvidence::NeedsProbe;

        let mut pending_keys = Vec::new();
        // An incomplete reply tail read during the probe (for example a
        // partial XTVERSION that finishes after startup) is seeded into the
        // live parser rather than delivered as ordinary keys.
        let mut pending_input = Vec::new();
        let probe = match probe_terminal(
            input_fd,
            output_fd,
            config.probe_budget,
            &mut pending_keys,
            &mut pending_input,
            ask_xtversion,
        ) {
            Ok(report) => report,
            Err(err) => {
                let _ = restore_termios(input_fd, &saved);
                return Err(TerminalError::Probe(err));
            }
        };

        let (cols, rows) = match terminal_size(output_fd) {
            Ok(size) => size,
            Err(err) => {
                let _ = restore_termios(input_fd, &saved);
                return Err(TerminalError::Size(err.to_string()));
            }
        };
        let geometry = match Geometry::compute_with_cap(
            cols,
            rows,
            probe.cell,
            config.status_rows,
            config.max_raster_pixels,
        ) {
            Ok(geometry) => geometry,
            Err(err) => {
                let _ = restore_termios(input_fd, &saved);
                return Err(TerminalError::Geometry(err));
            }
        };

        if let Err(err) = Self::enter_screen(output_fd) {
            let _ = restore_termios(input_fd, &saved);
            return Err(err);
        }

        let image_id = config.image_id;
        let frame_editing =
            config
                .frame_editing
                .unwrap_or_else(|| match environment.frame_editing_evidence() {
                    FrameEditingEvidence::Supported => true,
                    FrameEditingEvidence::Unsupported => false,
                    FrameEditingEvidence::NeedsProbe => probe
                        .xtversion
                        .as_ref()
                        .is_some_and(TerminalIdentity::supports_frame_editing),
                });
        let surface_transport = config.surface_transport.unwrap_or_else(|| {
            default_surface_transport(&environment, probe.xtversion.as_ref(), frame_editing)
        });
        // Verified Ghostty 1.4+ (environment or XTVERSION) is also the
        // measured zlib implementation, so no extra round trip is needed.
        let zlib_trusted = environment.frame_editing_evidence() == FrameEditingEvidence::Supported
            || probe
                .xtversion
                .as_ref()
                .is_some_and(TerminalIdentity::supports_frame_editing);
        Ok(Self {
            input_fd,
            output_fd,
            _input_file: input_file,
            _output_file: output_file,
            saved_termios: Some(saved),
            image_id,
            config,
            geometry,
            environment,
            probe,
            placement: Placement::Direct,
            keys_pending: pending_keys,
            input_buffer: pending_input,
            pending_replies: VecDeque::new(),
            image_owned: false,
            finished: false,
            tmux_last_sync: Instant::now(),
            tmux_repaint: false,
            tmux_grid_size: None,
            frame_editing,
            surface_transport,
            zlib_confirmed: false,
            zlib_trusted,
            frame_identity: None,
            force_full_frame: false,
            two_frame: None,
        })
    }

    /// tmux placement: validate a measured pane/client, then enter the
    /// pane-local alternate screen. No probe is sent, because `CSI 16t` and
    /// `ESC _G` do not reach the outer Ghostty through the pane PTY.
    fn establish_tmux(
        input_fd: RawFd,
        output_fd: RawFd,
        input_file: Option<File>,
        pane: TmuxPane,
        config: TerminalConfig,
    ) -> Result<Self, TerminalError> {
        config.validate()?;
        if !is_tty(input_fd) {
            return Err(TerminalError::NotATerminal("input"));
        }
        if !is_tty(output_fd) {
            return Err(TerminalError::NotATerminal("output"));
        }
        if input_file.is_none() && !same_tty(input_fd, output_fd) {
            return Err(TerminalError::NotSameTerminal);
        }

        let cell = CellPixels::new(pane.cell_width(), pane.cell_height()).ok_or_else(|| {
            TerminalError::Tmux(TmuxError {
                kind: tmux::TmuxFailureKind::Geometry,
                detail: format!(
                    "client {} reports cell size {}x{}; expected 1..=4096",
                    pane.client_tty(),
                    pane.cell_width(),
                    pane.cell_height()
                ),
            })
        })?;
        let (cols, rows) =
            terminal_size(output_fd).map_err(|err| TerminalError::Size(err.to_string()))?;
        let geometry = Geometry::compute_with_cap(
            cols,
            rows,
            cell,
            config.status_rows,
            config.max_raster_pixels,
        )?;

        let saved =
            read_termios(input_fd).map_err(|err| TerminalError::RawMode(err.to_string()))?;
        set_raw(input_fd).map_err(|err| TerminalError::RawMode(err.to_string()))?;
        if let Err(err) = Self::enter_screen(output_fd) {
            let _ = restore_termios(input_fd, &saved);
            return Err(err);
        }

        // tmux detection already validated exactly one attached Ghostty 1.4+
        // client, the version with the verified frame-edit path.
        let environment = EnvironmentHint::detect();
        let frame_editing = config.frame_editing.unwrap_or(true);
        // tmux passthrough stays on the universal PNG transport: a pane cannot
        // observe whether the outer terminal accepted `o=z`, so it must not
        // risk a silently dropped frame.
        let surface_transport = config.surface_transport.unwrap_or(SurfaceTransport::Png);
        Ok(Self {
            input_fd,
            output_fd,
            _input_file: input_file,
            _output_file: None,
            saved_termios: Some(saved),
            config,
            geometry,
            environment,
            probe: ProbeReport {
                cell,
                elapsed: Duration::ZERO,
                xtversion: None,
            },
            placement: Placement::Tmux(pane),
            image_id: tmux::session_image_id(),
            keys_pending: Vec::new(),
            input_buffer: Vec::new(),
            pending_replies: VecDeque::new(),
            image_owned: false,
            finished: false,
            tmux_last_sync: Instant::now(),
            tmux_repaint: false,
            tmux_grid_size: None,
            frame_editing,
            surface_transport,
            zlib_confirmed: false,
            zlib_trusted: false,
            frame_identity: None,
            force_full_frame: false,
            two_frame: None,
        })
    }

    pub fn geometry(&self) -> Geometry {
        self.geometry
    }

    pub fn image_id(&self) -> u32 {
        self.image_id
    }

    /// `"direct"` for a Ghostty/Kitty terminal, `"tmux"` for the passthrough
    /// placeholder path. Metrics and diagnostics only.
    pub fn placement_name(&self) -> &'static str {
        match self.placement {
            Placement::Direct => "direct",
            Placement::Tmux(_) => "tmux",
        }
    }

    /// One-line tmux/client description for metrics and the status line.
    pub fn tmux_summary(&self) -> Option<String> {
        match &self.placement {
            Placement::Direct => None,
            Placement::Tmux(pane) => Some(pane.summary()),
        }
    }

    pub fn tmux_visible(&self) -> Option<bool> {
        match &self.placement {
            Placement::Direct => None,
            Placement::Tmux(pane) => Some(pane.visible()),
        }
    }

    /// True once after the pane becomes visible again. The caller redraws the
    /// latest frame so a reattached/refocused pane shows current pixels even
    /// when graphics output was dropped while it was hidden.
    pub fn take_repaint_request(&mut self) -> bool {
        std::mem::take(&mut self.tmux_repaint)
    }

    pub fn environment(&self) -> &EnvironmentHint {
        &self.environment
    }

    /// Whether this owner will use in-place Kitty frame edits for steady
    /// same-size frames. Metrics and diagnostics only.
    pub fn frame_editing_supported(&self) -> bool {
        self.frame_editing
    }

    /// Selected full-frame transport. The first zlib frame may still downgrade
    /// to PNG if the terminal rejects the handshake.
    pub fn surface_transport(&self) -> SurfaceTransport {
        self.surface_transport
    }

    /// Whether [`Self::present_two_frame`] and [`Self::present_scroll`] can use
    /// the two-frame `a=c` + `a=f` + `a=a` sequence. Only verified direct
    /// Ghostty is eligible; tmux and other terminals keep the full path.
    pub fn two_frame_supported(&self) -> bool {
        matches!(self.placement, Placement::Direct) && self.frame_editing
    }

    /// True after a full frame has materialized both slots and before any
    /// identity change, failure, reset, resize, or fallback.
    pub fn two_frame_ready(&self) -> bool {
        self.two_frame.is_some() && !self.force_full_frame
    }

    pub fn probe_report(&self) -> ProbeReport {
        self.probe.clone()
    }

    /// Decoded XTVERSION identity, when the direct probe asked for one.
    pub fn terminal_identity(&self) -> Option<&TerminalIdentity> {
        self.probe.xtversion.as_ref()
    }

    /// Read the current grid size via `TIOCGWINSZ` and recompute geometry when
    /// it changed. Cell pixel size is retained; call [`Self::resize_with_cell`]
    /// after a font-size change, or [`Self::reprobe_cell`] to measure it again.
    ///
    /// In tmux mode this also performs a bounded (at most once per
    /// [`tmux::SYNC_INTERVAL`]) re-check of pane visibility and the attached
    /// client's cell pixels. A client font zoom or pane resize therefore
    /// reflows, and a pane returning to view requests one repaint.
    pub fn refresh_size(&mut self) -> Result<Option<Geometry>, TerminalError> {
        self.ensure_live()?;

        if let Placement::Tmux(pane) = &mut self.placement {
            let mut changed = false;
            if self.tmux_last_sync.elapsed() >= tmux::SYNC_INTERVAL {
                self.tmux_last_sync = Instant::now();
                let refresh = pane.sync().map_err(TerminalError::Tmux)?;
                changed |= refresh.geometry_changed;
                if refresh.became_visible {
                    self.tmux_repaint = true;
                    // Graphics output may have been dropped or evicted while
                    // hidden. Re-establish the image and placement instead of
                    // editing a frame that may no longer exist.
                    self.force_full_frame = true;
                    self.two_frame = None;
                }
            }
            let (cols, rows) = terminal_size(self.output_fd)
                .map_err(|err| TerminalError::Size(err.to_string()))?;
            if cols != self.geometry.cols() || rows != self.geometry.rows() {
                changed = true;
            }
            if !changed {
                return Ok(None);
            }
            let cell = CellPixels::new(pane.cell_width(), pane.cell_height()).ok_or_else(|| {
                TerminalError::Tmux(TmuxError {
                    kind: tmux::TmuxFailureKind::Geometry,
                    detail: format!(
                        "client {} reports cell size {}x{}; expected 1..=4096",
                        pane.client_tty(),
                        pane.cell_width(),
                        pane.cell_height()
                    ),
                })
            })?;
            return Ok(Some(self.resize_with_cell(cols, rows, cell)?));
        }

        let (cols, rows) =
            terminal_size(self.output_fd).map_err(|err| TerminalError::Size(err.to_string()))?;
        if cols == self.geometry.cols() && rows == self.geometry.rows() {
            return Ok(None);
        }
        Ok(Some(self.resize(cols, rows)?))
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<Geometry, TerminalError> {
        self.resize_with_cell(cols, rows, self.geometry.cell())
    }

    pub fn resize_with_cell(
        &mut self,
        cols: u16,
        rows: u16,
        cell: CellPixels,
    ) -> Result<Geometry, TerminalError> {
        self.ensure_live()?;
        let geometry = Geometry::compute_with_cap(
            cols,
            rows,
            cell,
            self.config.status_rows,
            self.config.max_raster_pixels,
        )?;
        self.geometry = geometry;
        // A resize changes placement identity and may also invalidate the
        // second frame's raster. Force the next full present to bootstrap.
        self.two_frame = None;
        self.pending_replies.clear();
        Ok(geometry)
    }

    /// Re-run only the bounded cell-size query, retaining ordinary keys. Used
    /// after a font-size change, not on every resize event.
    pub fn reprobe_cell(&mut self) -> Result<CellPixels, TerminalError> {
        self.ensure_live()?;
        if matches!(self.placement, Placement::Tmux(_)) {
            // Cell pixels come from tmux client metadata, not a pane query.
            return Ok(self.geometry.cell());
        }
        let started = Instant::now();
        let deadline = started + self.config.probe_budget;
        if let Err(err) = write_fd(self.output_fd, b"\x1b[16t") {
            return Err(TerminalError::Io {
                op: "cell reprobe write",
                source: err,
            });
        }
        let mut buffer = std::mem::take(&mut self.input_buffer);
        loop {
            let (consumed, scan) = scan_bytes(&buffer);
            if consumed > 0 {
                buffer.drain(..consumed);
            }
            self.keys_pending.extend_from_slice(&scan.keys);
            if let Some(cell) = scan.cell.and_then(CellDims::cell) {
                self.input_buffer = buffer;
                return Ok(cell);
            }
            if let Some(detail) = scan.unexpected {
                self.input_buffer = buffer;
                return Err(TerminalError::Probe(ProbeError {
                    kind: ProbeFailureKind::UnexpectedReply,
                    detail,
                    elapsed: started.elapsed(),
                }));
            }
            let now = Instant::now();
            if now >= deadline {
                self.input_buffer = buffer;
                return Err(TerminalError::Probe(ProbeError {
                    kind: if scan.incomplete {
                        ProbeFailureKind::IncompleteReply
                    } else {
                        ProbeFailureKind::Timeout
                    },
                    detail: "no cell-size reply".to_string(),
                    elapsed: started.elapsed(),
                }));
            }
            match poll_readable(self.input_fd, deadline - now) {
                Ok(false) => {}
                Ok(true) => {
                    let mut chunk = [0u8; 512];
                    match read_fd(self.input_fd, &mut chunk) {
                        Ok(0) => {
                            self.input_buffer = buffer;
                            return Err(TerminalError::InputClosed);
                        }
                        Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                        Err(err) => {
                            self.input_buffer = buffer;
                            return Err(TerminalError::Io {
                                op: "cell reprobe read",
                                source: err,
                            });
                        }
                    }
                }
                Err(err) => {
                    self.input_buffer = buffer;
                    return Err(TerminalError::Io {
                        op: "cell reprobe poll",
                        source: err,
                    });
                }
            }
        }
    }

    /// Poll for keyboard and mouse input. Late probe replies are consumed; ordinary
    /// bytes are returned unchanged. A `0x03` byte sets [`InputBatch::interrupt`]
    /// and is removed from `bytes`; the caller must then quit and call
    /// [`Self::finish`] (or drop the owner).
    pub fn poll_input(&mut self, timeout: Duration) -> Result<Option<InputBatch>, TerminalError> {
        self.ensure_live()?;
        if !self.keys_pending.is_empty() {
            return Ok(Some(self.take_batch()));
        }
        let ready = poll_readable(self.input_fd, timeout).map_err(|err| TerminalError::Io {
            op: "input poll",
            source: err,
        })?;
        if !ready {
            // A lone Escape is ambiguous; after an idle poll treat it as a key
            // so the pager can dismiss search or fall back.
            if self.input_buffer == [0x1b] {
                self.input_buffer.clear();
                self.keys_pending.push(0x1b);
                return Ok(Some(self.take_batch()));
            }
            return Ok(None);
        }
        let mut chunk = [0u8; 4096];
        let read = read_fd(self.input_fd, &mut chunk).map_err(|err| TerminalError::Io {
            op: "input read",
            source: err,
        })?;
        if read == 0 {
            return Err(TerminalError::InputClosed);
        }
        self.input_buffer.extend_from_slice(&chunk[..read]);
        let (consumed, scan) = scan_bytes(&self.input_buffer);
        if consumed > 0 {
            self.input_buffer.drain(..consumed);
        }
        // Late probe replies and foreign protocol replies are consumed, not
        // delivered as keys.
        self.keys_pending.extend_from_slice(&scan.keys);
        if self.keys_pending.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.take_batch()))
    }

    fn take_batch(&mut self) -> InputBatch {
        let mut batch = InputBatch::default();
        for byte in std::mem::take(&mut self.keys_pending) {
            if byte == 0x03 {
                batch.interrupt = true;
            } else {
                batch.bytes.push(byte);
            }
        }
        batch
    }

    /// Transmit one viewport PNG and place it above the reserved status row with
    /// the stable image id. The cursor is saved/restored around the write, and
    /// `C=1` keeps placement from moving it.
    ///
    /// The first frame, a changed raster/placement identity, and a recovery
    /// request use a full `a=T` transmit-and-place. Same-identity updates on a
    /// verified frame-editing renderer overwrite base frame 1 with `a=f` so the
    /// existing placement and pixels stay visible until the final chunk.
    ///
    /// This is the existing production path and never creates a second frame.
    /// Calling it while an opt-in two-frame session is active forces a clean
    /// full bootstrap on the next transmit.
    pub fn present(&mut self, png: &[u8]) -> Result<FrameStats, TerminalError> {
        self.ensure_live()?;
        if self.two_frame.take().is_some() {
            self.frame_identity = None;
            self.force_full_frame = true;
        }
        self.pending_replies.clear();
        self.present_full(png)
    }

    fn present_full(&mut self, png: &[u8]) -> Result<FrameStats, TerminalError> {
        self.ensure_live()?;
        if !png.starts_with(PNG_SIGNATURE) {
            return Err(TerminalError::InvalidPng);
        }
        if png.len() > self.config.max_png_bytes {
            return Err(TerminalError::FrameTooLarge {
                png_bytes: png.len(),
                encoded_bytes: 0,
                limit: self.config.max_png_bytes,
            });
        }
        let raster = png_raster_size(png).unwrap_or(self.geometry.physical_size());
        self.present_payload(png, png.len(), PayloadKind::Png, raster, false)
    }

    /// Transmit one straight RGB/RGBA surface as an exact-pixel full frame.
    ///
    /// Opaque surfaces use zlib RGB (`f=24,o=z`); surfaces the painter marked
    /// transparent use zlib RGBA (`f=32,o=z`). The first zlib full frame asks
    /// for a reply (`q=0`) inside the probe budget; a negative or missing
    /// reply downgrades the session to the PNG fallback, which is also used
    /// whenever compression fails or exceeds the encoded cap.
    pub fn present_surface(&mut self, surface: Surface<'_>) -> Result<FrameStats, TerminalError> {
        self.ensure_live()?;
        if self.two_frame.take().is_some() {
            self.frame_identity = None;
            self.force_full_frame = true;
        }
        self.pending_replies.clear();
        self.validate_surface(&surface)?;

        if self.surface_transport == SurfaceTransport::Zlib {
            match compress_surface(&surface) {
                Ok(compressed) => {
                    let payload = BASE64.encode(&compressed);
                    if payload.len() <= self.config.max_encoded_bytes {
                        let confirm = !self.zlib_confirmed
                            && !self.zlib_trusted
                            && matches!(self.placement, Placement::Direct);
                        match self.present_payload(
                            &compressed,
                            surface.data.len(),
                            PayloadKind::Zlib(surface.channels),
                            (surface.width, surface.height),
                            confirm,
                        ) {
                            Ok(stats) => {
                                self.zlib_confirmed = true;
                                return Ok(stats);
                            }
                            // The terminal did not accept the zlib handshake.
                            // Drop the unconfirmed image and repaint with PNG.
                            Err(TerminalError::Protocol(_)) => {
                                self.surface_transport = SurfaceTransport::Png;
                                self.frame_identity = None;
                                self.force_full_frame = true;
                                self.pending_replies.clear();
                            }
                            Err(err) => return Err(err),
                        }
                    }
                }
                Err(_) => {
                    // Compression cannot fail for a validated surface in
                    // practice, but the fallback keeps the frame exact.
                    self.surface_transport = SurfaceTransport::Png;
                }
            }
        }

        let png = encode_surface_png(&surface)?;
        if png.len() > self.config.max_png_bytes {
            return Err(TerminalError::FrameTooLarge {
                png_bytes: png.len(),
                encoded_bytes: 0,
                limit: self.config.max_png_bytes,
            });
        }
        self.present_payload(
            &png,
            png.len(),
            PayloadKind::Png,
            (surface.width, surface.height),
            false,
        )
    }

    /// Validate bounds and channel layout before any allocation or write.
    fn validate_surface(&self, surface: &Surface<'_>) -> Result<(), TerminalError> {
        let invalid = |detail: String| Err(TerminalError::InvalidSurface(detail));
        if surface.width == 0 || surface.height == 0 {
            return invalid(format!(
                "empty surface {}x{}",
                surface.width, surface.height
            ));
        }
        if surface.width > u32::from(u16::MAX) || surface.height > u32::from(u16::MAX) {
            return invalid(format!(
                "surface {}x{} exceeds Kitty's u16 dimensions",
                surface.width, surface.height
            ));
        }
        let pixels = u64::from(surface.width) * u64::from(surface.height);
        if pixels > u64::from(self.config.max_raster_pixels) {
            return invalid(format!(
                "surface {}x{} ({pixels} pixels) exceeds {} pixels",
                surface.width, surface.height, self.config.max_raster_pixels
            ));
        }
        let expected = pixels as usize * surface.channels.bytes_per_pixel();
        if surface.data.len() != expected {
            return invalid(format!(
                "surface data is {} bytes, expected {expected} for {}x{} {:?}",
                surface.data.len(),
                surface.width,
                surface.height,
                surface.channels
            ));
        }
        Ok(())
    }

    fn present_payload(
        &mut self,
        payload: &[u8],
        source_bytes: usize,
        kind: PayloadKind,
        (raster_w, raster_h): (u32, u32),
        confirm: bool,
    ) -> Result<FrameStats, TerminalError> {
        self.ensure_live()?;
        let encoded = BASE64.encode(payload);
        if encoded.len() > self.config.max_encoded_bytes {
            return Err(TerminalError::FrameTooLarge {
                png_bytes: source_bytes,
                encoded_bytes: encoded.len(),
                limit: self.config.max_encoded_bytes,
            });
        }

        let geometry = self.geometry;
        let grid_size = (geometry.cols(), geometry.content_rows());
        let identity = FrameIdentity {
            cols: geometry.cols(),
            content_rows: geometry.content_rows(),
            raster_w,
            raster_h,
        };
        let full_frame =
            !self.frame_editing || self.force_full_frame || self.frame_identity != Some(identity);
        // Only a direct terminal can observe the reply. tmux never confirms.
        let confirm = confirm && full_frame && matches!(self.placement, Placement::Direct);
        let quiet = if confirm { 0 } else { 2 };
        let format = kind.format_field(raster_w, raster_h);

        let chunks: Vec<&[u8]> = encoded.as_bytes().chunks(self.config.chunk_bytes).collect();
        let mut wire = Vec::with_capacity(encoded.len() + chunks.len() * 64 + 64);
        let mut grid = None;
        // A recovery full frame must abort any partially transferred edit
        // first. Otherwise Ghostty would consume the new a=T as another
        // continuation of the incomplete a=f load.
        let abort_pending = full_frame && self.force_full_frame;
        match &self.placement {
            Placement::Direct => {
                if abort_pending {
                    wire.extend_from_slice(
                        format!("\x1b_Ga=d,d=I,i={},q=2\x1b\\", self.image_id).as_bytes(),
                    );
                }
                wire.extend_from_slice(SAVE_CURSOR);
                wire.extend_from_slice(b"\x1b[H");
                for (index, chunk) in chunks.iter().enumerate() {
                    let more = usize::from(index + 1 < chunks.len());
                    if full_frame {
                        if index == 0 {
                            wire.extend_from_slice(
                                format!(
                                    "\x1b_Ga=T,{format}i={},q={quiet},C=1,c={},r={},m={more};",
                                    self.image_id,
                                    geometry.cols(),
                                    geometry.content_rows()
                                )
                                .as_bytes(),
                            );
                        } else {
                            wire.extend_from_slice(format!("\x1b_Gm={more};").as_bytes());
                        }
                    } else if index == 0 {
                        wire.extend_from_slice(
                            format!(
                                "\x1b_Ga=f,{format}i={},r=1,X=1,q={quiet},m={more};",
                                self.image_id
                            )
                            .as_bytes(),
                        );
                    } else {
                        wire.extend_from_slice(format!("\x1b_Ga=f,m={more};").as_bytes());
                    }
                    wire.extend_from_slice(chunk);
                    wire.extend_from_slice(b"\x1b\\");
                }
                wire.extend_from_slice(RESTORE_CURSOR);
            }
            Placement::Tmux(_) => {
                if abort_pending {
                    wire.extend_from_slice(&tmux::delete_command(self.image_id));
                }
                // Each Kitty command is a separate DCS passthrough. Full
                // frames transmit and place the image; steady same-identity
                // frames overwrite base frame 1 so the existing virtual
                // placement and pixels stay visible until the final chunk.
                for (index, chunk) in chunks.iter().enumerate() {
                    let more = usize::from(index + 1 < chunks.len());
                    let mut inner = Vec::with_capacity(chunk.len() + 80);
                    if full_frame {
                        if index == 0 {
                            inner.extend_from_slice(
                                format!(
                                    "\x1b_Ga=T,{format}i={},p=1,q={quiet},U=1,c={},r={},m={more};",
                                    self.image_id,
                                    geometry.cols(),
                                    geometry.content_rows()
                                )
                                .as_bytes(),
                            );
                        } else {
                            inner.extend_from_slice(format!("\x1b_Gm={more};").as_bytes());
                        }
                    } else if index == 0 {
                        inner.extend_from_slice(
                            format!(
                                "\x1b_Ga=f,{format}i={},r=1,X=1,q={quiet},m={more};",
                                self.image_id
                            )
                            .as_bytes(),
                        );
                    } else {
                        inner.extend_from_slice(format!("\x1b_Ga=f,m={more};").as_bytes());
                    }
                    inner.extend_from_slice(chunk);
                    inner.extend_from_slice(b"\x1b\\");
                    wire.extend_from_slice(&tmux::wrap_dcs(&inner));
                }
                // Rewriting the grid clears the pane and can flash. Keep the
                // existing placeholder cells while scrolling at the same size;
                // rebuild them after a geometry change so the new dimensions
                // are covered.
                if self.tmux_grid_size != Some(grid_size) {
                    grid = Some(
                        tmux::placeholder_grid(self.image_id, grid_size.0, grid_size.1)
                            .map_err(TerminalError::Tmux)?,
                    );
                }
            }
        }

        // Mark the image as owned before the write: a partial transmission can
        // still register the image, and cleanup must delete it.
        self.image_owned = true;
        if let Err(err) = write_fd(self.output_fd, &wire) {
            // A partial full upload may have removed the old image, and a
            // partial edit is not a valid continuation. Recover with a fresh
            // full transmit-and-place on the next frame.
            self.frame_identity = None;
            self.force_full_frame = true;
            return Err(TerminalError::Io {
                op: "viewport frame write",
                source: err,
            });
        }
        let grid_bytes = match grid {
            Some(grid) => {
                if let Err(err) = write_fd(self.output_fd, &grid) {
                    self.frame_identity = None;
                    self.force_full_frame = true;
                    return Err(TerminalError::Io {
                        op: "placeholder grid write",
                        source: err,
                    });
                }
                self.tmux_grid_size = Some(grid_size);
                grid.len()
            }
            None => 0,
        };
        if confirm
            && let Err(err) = self.wait_owner_reply(
                Instant::now() + self.config.probe_budget,
                None,
                "full frame",
            )
        {
            self.frame_identity = None;
            self.force_full_frame = true;
            return Err(err);
        }
        if full_frame {
            self.frame_identity = Some(identity);
        }
        self.force_full_frame = false;
        Ok(FrameStats {
            png_bytes: source_bytes,
            encoded_bytes: encoded.len(),
            chunks: chunks.len(),
            wire_bytes: wire.len() + grid_bytes,
            full_frame,
            transport: kind.frame_transport(),
        })
    }

    /// Opt-in full frame that also materializes the hidden second slot.
    ///
    /// The first call (or any call after a reset, identity change, resize, or
    /// failure) forces a clean `a=T` transmit-and-place and then uploads the same
    /// PNG as frame 2 with one `a=f,c=1` copy. Later same-identity calls update
    /// only the visible frame, because the next [`Self::present_scroll`]
    /// overwrites the hidden frame before selecting it.
    ///
    /// On an unsupported terminal or tmux this is exactly [`Self::present`].
    pub fn present_two_frame(&mut self, png: &[u8]) -> Result<FrameStats, TerminalError> {
        self.ensure_live()?;
        self.pending_replies.clear();
        if !self.two_frame_supported() {
            self.two_frame = None;
            return self.present_full(png);
        }

        let geometry = self.geometry;
        let (raster_w, raster_h) = png_raster_size(png).unwrap_or(geometry.physical_size());
        let identity = FrameIdentity {
            cols: geometry.cols(),
            content_rows: geometry.content_rows(),
            raster_w,
            raster_h,
        };
        if let Some(state) = self.two_frame {
            if state.identity == identity && !self.force_full_frame && self.frame_editing {
                return self.present_visible_edit(png, state.visible);
            }
        }

        // Unknown frame numbering after a reset or a prior scroll: re-create the
        // image and both slots from the same full payload.
        self.two_frame = None;
        self.frame_identity = None;
        self.force_full_frame = true;
        let mut stats = self.present_full(png)?;
        let copy_wire = self.create_second_frame(png, identity)?;
        self.two_frame = Some(TwoFrameState {
            identity,
            visible: 1,
        });
        stats.wire_bytes = stats.wire_bytes.saturating_add(copy_wire);
        Ok(stats)
    }

    /// Apply one bounded two-frame scroll step.
    ///
    /// Eligibility is deliberately narrow: direct, verified frame-editing
    /// Ghostty, a current two-frame identity, no forced recovery, and a strip
    /// that exactly matches the newly exposed rectangle. The hidden frame is
    /// composed from the visible frame, patched, and only then selected. The
    /// selection is silent, so it is written after the patch reply and never
    /// awaited.
    pub fn present_scroll(
        &mut self,
        patch: ScrollPatch<'_>,
    ) -> Result<ScrollOutcome, TerminalError> {
        self.ensure_live()?;
        if !self.two_frame_supported() || self.force_full_frame {
            return Ok(ScrollOutcome::NeedsFullFrame);
        }
        let Some(state) = self.two_frame else {
            return Ok(ScrollOutcome::NeedsFullFrame);
        };
        if state.identity.cols != self.geometry.cols()
            || state.identity.content_rows != self.geometry.content_rows()
        {
            self.reset_two_frame_recovery();
            return Ok(ScrollOutcome::NeedsFullFrame);
        }

        let hidden = if state.visible == 1 { 2 } else { 1 };
        let prepared = match prepare_scroll_patch(
            patch,
            state.identity,
            self.image_id,
            hidden,
            self.config.chunk_bytes,
            self.config.max_png_bytes,
            self.config.max_encoded_bytes,
        ) {
            Ok(prepared) => prepared,
            Err(err) => {
                self.reset_two_frame_recovery();
                return Err(err);
            }
        };

        let visible = state.visible;
        let width = state.identity.raster_w;
        let height = state.identity.raster_h;
        let rows = prepared.rows;
        let delta = patch.delta_y;
        let compose = if delta > 0 {
            format!(
                "\x1b_Ga=c,i={},r={visible},c={hidden},w={width},h={},X=0,Y={delta},x=0,y=0,C=1,q=0\x1b\\",
                self.image_id,
                height - rows
            )
        } else {
            format!(
                "\x1b_Ga=c,i={},r={visible},c={hidden},w={width},h={},X=0,Y=0,x=0,y={rows},C=1,q=0\x1b\\",
                self.image_id,
                height - rows
            )
        };
        let deadline = Instant::now() + self.config.probe_budget;
        if let Err(err) = write_fd(self.output_fd, compose.as_bytes()) {
            self.reset_two_frame_recovery();
            return Err(TerminalError::Io {
                op: "two-frame compose write",
                source: err,
            });
        }
        if let Err(err) = self.wait_owner_reply(deadline, None, "two-frame compose") {
            self.reset_two_frame_recovery();
            return Err(err);
        }

        let patch_wire = prepared.wire;
        if let Err(err) = write_fd(self.output_fd, &patch_wire) {
            self.reset_two_frame_recovery();
            return Err(TerminalError::Io {
                op: "two-frame patch write",
                source: err,
            });
        }
        if let Err(err) =
            self.wait_owner_reply(deadline, Some(u32::from(hidden)), "two-frame patch")
        {
            self.reset_two_frame_recovery();
            return Err(err);
        }

        // Selection is silent by protocol. Never wait for or require a reply.
        let select = format!("\x1b_Ga=a,i={},c={hidden}\x1b\\", self.image_id);
        if let Err(err) = write_fd(self.output_fd, select.as_bytes()) {
            self.reset_two_frame_recovery();
            return Err(TerminalError::Io {
                op: "two-frame select write",
                source: err,
            });
        }
        self.two_frame = Some(TwoFrameState {
            identity: state.identity,
            visible: hidden,
        });
        Ok(ScrollOutcome::Presented(FrameStats {
            png_bytes: patch.strip_png.len(),
            encoded_bytes: prepared.encoded_bytes,
            chunks: prepared.chunks,
            wire_bytes: compose.len() + patch_wire.len() + select.len(),
            full_frame: false,
            transport: prepared.transport,
        }))
    }

    /// Replace the currently visible frame with a new full PNG, keeping the
    /// stable placement and both slots. Only used while two-frame state is live.
    fn present_visible_edit(&mut self, png: &[u8], frame: u8) -> Result<FrameStats, TerminalError> {
        if !png.starts_with(PNG_SIGNATURE) {
            return Err(TerminalError::InvalidPng);
        }
        if png.len() > self.config.max_png_bytes {
            return Err(TerminalError::FrameTooLarge {
                png_bytes: png.len(),
                encoded_bytes: 0,
                limit: self.config.max_png_bytes,
            });
        }
        let encoded = BASE64.encode(png);
        if encoded.len() > self.config.max_encoded_bytes {
            return Err(TerminalError::FrameTooLarge {
                png_bytes: png.len(),
                encoded_bytes: encoded.len(),
                limit: self.config.max_encoded_bytes,
            });
        }
        let chunks: Vec<&[u8]> = encoded.as_bytes().chunks(self.config.chunk_bytes).collect();
        let mut wire = Vec::with_capacity(encoded.len() + chunks.len() * 48 + 64);
        wire.extend_from_slice(SAVE_CURSOR);
        wire.extend_from_slice(b"\x1b[H");
        for (index, chunk) in chunks.iter().enumerate() {
            let more = usize::from(index + 1 < chunks.len());
            if index == 0 {
                wire.extend_from_slice(
                    format!(
                        "\x1b_Ga=f,f=100,i={},r={frame},X=1,q=2,m={more};",
                        self.image_id
                    )
                    .as_bytes(),
                );
            } else {
                wire.extend_from_slice(format!("\x1b_Ga=f,m={more};").as_bytes());
            }
            wire.extend_from_slice(chunk);
            wire.extend_from_slice(b"\x1b\\");
        }
        wire.extend_from_slice(RESTORE_CURSOR);
        if let Err(err) = write_fd(self.output_fd, &wire) {
            self.reset_two_frame_recovery();
            return Err(TerminalError::Io {
                op: "two-frame visible frame write",
                source: err,
            });
        }
        Ok(FrameStats {
            png_bytes: png.len(),
            encoded_bytes: encoded.len(),
            chunks: chunks.len(),
            wire_bytes: wire.len(),
            full_frame: false,
            transport: FrameTransport::Png,
        })
    }

    /// Upload `png` once as frame 2 under the existing image. This is the only
    /// step that creates a second materialized frame; steady scrolls compose
    /// into it and never re-place the image.
    fn create_second_frame(
        &mut self,
        png: &[u8],
        identity: FrameIdentity,
    ) -> Result<usize, TerminalError> {
        let encoded = BASE64.encode(png);
        let chunks: Vec<&[u8]> = encoded.as_bytes().chunks(self.config.chunk_bytes).collect();
        let mut wire = Vec::with_capacity(encoded.len() + chunks.len() * 48 + 64);
        wire.extend_from_slice(SAVE_CURSOR);
        for (index, chunk) in chunks.iter().enumerate() {
            let more = usize::from(index + 1 < chunks.len());
            if index == 0 {
                wire.extend_from_slice(
                    format!(
                        "\x1b_Ga=f,f=100,i={},c=1,X=1,s={},v={},q=0,m={more};",
                        self.image_id, identity.raster_w, identity.raster_h
                    )
                    .as_bytes(),
                );
            } else {
                wire.extend_from_slice(format!("\x1b_Ga=f,m={more};").as_bytes());
            }
            wire.extend_from_slice(chunk);
            wire.extend_from_slice(b"\x1b\\");
        }
        wire.extend_from_slice(RESTORE_CURSOR);
        let deadline = Instant::now() + self.config.probe_budget;
        if let Err(err) = write_fd(self.output_fd, &wire) {
            self.reset_two_frame_recovery();
            return Err(TerminalError::Io {
                op: "two-frame slot write",
                source: err,
            });
        }
        if let Err(err) = self.wait_owner_reply(deadline, Some(2), "two-frame frame copy") {
            self.reset_two_frame_recovery();
            return Err(err);
        }
        Ok(wire.len())
    }

    /// Wait for one owner-image reply while retaining every ordinary input byte
    /// encountered. The whole update shares one bounded deadline.
    fn wait_owner_reply(
        &mut self,
        deadline: Instant,
        expected_frame: Option<u32>,
        label: &'static str,
    ) -> Result<(), TerminalError> {
        let mut buffer = std::mem::take(&mut self.input_buffer);
        let result = loop {
            if let Some(reply) = self.pending_replies.pop_front() {
                break match reply {
                    KittyReply::Ok { frame } => {
                        if expected_frame.is_some_and(|expected| frame != Some(expected)) {
                            Err(TerminalError::Protocol(format!(
                                "{label} replied for frame {frame:?}, expected {expected_frame:?}"
                            )))
                        } else {
                            Ok(())
                        }
                    }
                    KittyReply::Negative(detail) => Err(TerminalError::Protocol(format!(
                        "{label} rejected: {detail}"
                    ))),
                };
            }
            let (consumed, scan) = scan_bytes_for_image(&buffer, self.image_id);
            if consumed > 0 {
                buffer.drain(..consumed);
            }
            self.keys_pending.extend_from_slice(&scan.keys);
            if !scan.kitty.is_empty() {
                self.pending_replies.extend(scan.kitty);
                continue;
            }
            if let Some(detail) = scan.unexpected {
                break Err(TerminalError::Protocol(format!("{label} reply: {detail}")));
            }
            let now = Instant::now();
            if now >= deadline {
                break Err(TerminalError::Protocol(format!("{label} reply timed out")));
            }
            match poll_readable(self.input_fd, deadline - now) {
                Ok(false) => {}
                Ok(true) => {
                    let mut chunk = [0u8; 512];
                    match read_fd(self.input_fd, &mut chunk) {
                        Ok(0) => break Err(TerminalError::InputClosed),
                        Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                        Err(err) => {
                            break Err(TerminalError::Io {
                                op: "two-frame reply read",
                                source: err,
                            });
                        }
                    }
                }
                Err(err) => {
                    break Err(TerminalError::Io {
                        op: "two-frame reply poll",
                        source: err,
                    });
                }
            }
        };
        self.input_buffer = buffer;
        result
    }

    /// Forget both slots and require a clean full transmit-and-place. A failed
    /// compose/patch can leave frame content uncertain, so the image identity is
    /// dropped as well.
    fn reset_two_frame_recovery(&mut self) {
        self.two_frame = None;
        self.frame_identity = None;
        self.force_full_frame = true;
        self.pending_replies.clear();
    }

    /// Paint the last terminal row. Control characters are stripped and the text
    /// is truncated to the grid width. The cursor is preserved.
    pub fn paint_status(&mut self, text: &str) -> Result<(), TerminalError> {
        self.ensure_live()?;
        let clean = sanitize_status(text, self.geometry.cols());
        let sequence = format!("\x1b7\x1b[{};1H\x1b[2K{clean}\x1b8", self.geometry.rows());
        write_fd(self.output_fd, sequence.as_bytes()).map_err(|err| TerminalError::Io {
            op: "status row write",
            source: err,
        })
    }

    /// Paint a full-screen plain-text frame, one sanitized string per row.
    /// Used by the report picker between live image sessions. Rows and cells
    /// are cleared before writing, and the cursor is preserved.
    pub fn paint_screen(&mut self, lines: &[String]) -> Result<(), TerminalError> {
        self.ensure_live()?;
        let cols = self.geometry.cols();
        let rows = usize::from(self.geometry.rows());
        let mut sequence = String::from("\x1b7\x1b[H");
        for row in 0..rows {
            if row > 0 {
                sequence.push_str("\r\n");
            }
            sequence.push_str("\x1b[2K");
            if let Some(line) = lines.get(row) {
                sequence.push_str(&sanitize_status(line, cols));
            }
        }
        sequence.push_str("\x1b[J\x1b8");
        write_fd(self.output_fd, sequence.as_bytes()).map_err(|err| TerminalError::Io {
            op: "picker screen write",
            source: err,
        })
    }

    /// Delete the owned viewport image and forget its placement identity, so a
    /// later [`Self::present`] transmits a full frame. The alternate screen and
    /// raw-mode session stay open for the picker.
    pub fn clear_image(&mut self) -> Result<(), TerminalError> {
        self.ensure_live()?;
        let mut sequence = Vec::new();
        if self.image_owned {
            match &self.placement {
                Placement::Direct => sequence.extend_from_slice(
                    format!("\x1b_Ga=d,d=I,i={},q=2\x1b\\", self.image_id).as_bytes(),
                ),
                Placement::Tmux(_) => {
                    sequence.extend_from_slice(&tmux::delete_command(self.image_id))
                }
            }
            self.image_owned = false;
        }
        self.frame_identity = None;
        self.force_full_frame = true;
        self.two_frame = None;
        self.tmux_grid_size = None;
        if sequence.is_empty() {
            return Ok(());
        }
        write_fd(self.output_fd, &sequence).map_err(|err| TerminalError::Io {
            op: "viewport image delete",
            source: err,
        })
    }

    fn enter_screen(output_fd: RawFd) -> Result<(), TerminalError> {
        write_fd(output_fd, ENTER_SCREEN).map_err(|source| {
            // A short write can leave some of the terminal modes enabled.
            let _ = write_fd(output_fd, LEAVE_SCREEN);
            TerminalError::Io {
                op: "enter alternate screen",
                source,
            }
        })
    }

    /// Delete the owned image, disable mouse reporting, show the cursor, leave
    /// the alternate screen, and restore saved termios. Idempotent and called
    /// from `Drop` as a backstop.
    pub fn finish(&mut self) -> Result<(), TerminalError> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;

        let mut sequence = Vec::new();
        if self.image_owned {
            match &self.placement {
                Placement::Direct => sequence.extend_from_slice(
                    format!("\x1b_Ga=d,d=I,i={},q=2\x1b\\", self.image_id).as_bytes(),
                ),
                Placement::Tmux(_) => {
                    sequence.extend_from_slice(&tmux::delete_command(self.image_id))
                }
            }
            self.image_owned = false;
        }
        sequence.extend_from_slice(LEAVE_SCREEN);

        let write_result = write_fd(self.output_fd, &sequence);
        let restore_result = match self.saved_termios.take() {
            Some(saved) => restore_termios(self.input_fd, &saved),
            None => Ok(()),
        };

        if let Err(err) = write_result {
            return Err(TerminalError::Io {
                op: "terminal cleanup write",
                source: err,
            });
        }
        if let Err(err) = restore_result {
            return Err(TerminalError::RawMode(format!(
                "restore terminal modes: {err}"
            )));
        }
        Ok(())
    }

    fn ensure_live(&self) -> Result<(), TerminalError> {
        if self.finished {
            Err(TerminalError::Finished)
        } else {
            Ok(())
        }
    }
}

impl Drop for TerminalOwner {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

struct PreparedScrollPatch {
    wire: Vec<u8>,
    encoded_bytes: usize,
    chunks: usize,
    rows: u32,
    transport: FrameTransport,
}

/// Decode the caller's strip PNG, validate it against the established raster,
/// compress to zlib RGB/RGBA, and frame it as a bounded chunked `a=f` patch.
fn prepare_scroll_patch(
    patch: ScrollPatch<'_>,
    identity: FrameIdentity,
    image_id: u32,
    frame: u8,
    chunk_bytes: usize,
    max_png_bytes: usize,
    max_encoded_bytes: usize,
) -> Result<PreparedScrollPatch, TerminalError> {
    let width = identity.raster_w;
    let height = identity.raster_h;
    if patch.delta_y == 0 {
        return Err(TerminalError::InvalidScrollPatch(
            "delta_y must be non-zero".to_string(),
        ));
    }
    let rows = patch.delta_y.unsigned_abs();
    if rows >= height {
        return Err(TerminalError::InvalidScrollPatch(format!(
            "delta_y {} must be smaller than raster height {height}",
            patch.delta_y
        )));
    }
    let expected_dest = if patch.delta_y > 0 { height - rows } else { 0 };
    if patch.dest_y != expected_dest {
        return Err(TerminalError::InvalidScrollPatch(format!(
            "dest_y {} does not match the exposed {} rows at {}",
            patch.dest_y, rows, expected_dest
        )));
    }
    if patch.strip_png.len() > max_png_bytes {
        return Err(TerminalError::FrameTooLarge {
            png_bytes: patch.strip_png.len(),
            encoded_bytes: 0,
            limit: max_png_bytes,
        });
    }
    let (pixels, color) = decode_patch_png(patch.strip_png, width, rows)?;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    {
        use std::io::Write as _;
        encoder.write_all(&pixels).map_err(|err| {
            TerminalError::InvalidScrollPatch(format!("zlib encode failed: {err}"))
        })?;
    }
    let compressed = encoder
        .finish()
        .map_err(|err| TerminalError::InvalidScrollPatch(format!("zlib encode failed: {err}")))?;
    let payload = BASE64.encode(&compressed);
    if payload.len() > max_encoded_bytes {
        return Err(TerminalError::FrameTooLarge {
            png_bytes: patch.strip_png.len(),
            encoded_bytes: payload.len(),
            limit: max_encoded_bytes,
        });
    }
    let chunks: Vec<&[u8]> = payload.as_bytes().chunks(chunk_bytes).collect();
    let mut wire = Vec::with_capacity(payload.len() + chunks.len() * 64);
    for (index, chunk) in chunks.iter().enumerate() {
        let more = usize::from(index + 1 < chunks.len());
        if index == 0 {
            wire.extend_from_slice(
                format!(
                    "\x1b_Ga=f,f={},i={image_id},r={frame},x=0,y={},s={width},v={rows},o=z,X=1,q=0,m={more};",
                    color.format_id(),
                    patch.dest_y
                )
                .as_bytes(),
            );
        } else {
            wire.extend_from_slice(format!("\x1b_Ga=f,m={more};").as_bytes());
        }
        wire.extend_from_slice(chunk);
        wire.extend_from_slice(b"\x1b\\");
    }
    Ok(PreparedScrollPatch {
        wire,
        encoded_bytes: payload.len(),
        chunks: chunks.len(),
        rows,
        transport: color.frame_transport(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatchColor {
    Rgb,
    Rgba,
}

impl PatchColor {
    fn format_id(self) -> u8 {
        match self {
            Self::Rgb => 24,
            Self::Rgba => 32,
        }
    }

    fn frame_transport(self) -> FrameTransport {
        match self {
            Self::Rgb => FrameTransport::ZlibRgb,
            Self::Rgba => FrameTransport::ZlibRgba,
        }
    }
}

/// Bounded PNG decode for a scroll strip. Returns straight RGB or RGBA bytes.
fn decode_patch_png(
    png: &[u8],
    expected_width: u32,
    expected_height: u32,
) -> Result<(Vec<u8>, PatchColor), TerminalError> {
    use std::io::Cursor;

    let invalid = |detail: String| TerminalError::InvalidScrollPatch(detail);
    let limits = png::Limits {
        bytes: (expected_width as usize)
            .saturating_mul(expected_height as usize)
            .saturating_mul(4)
            .saturating_add(1024),
    };
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(png), limits);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|err| invalid(format!("strip PNG header: {err}")))?;
    let info = reader.info();
    if info.width != expected_width || info.height != expected_height {
        return Err(invalid(format!(
            "strip PNG is {}x{}, expected {expected_width}x{expected_height}",
            info.width, info.height
        )));
    }
    if info.bit_depth != png::BitDepth::Eight {
        return Err(invalid(format!(
            "strip PNG depth {:?}, expected 8-bit",
            info.bit_depth
        )));
    }
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| invalid("strip PNG output size overflow".to_string()))?;
    if size > expected_width as usize * expected_height as usize * 4 {
        return Err(invalid(
            "strip PNG expands beyond its rectangle".to_string(),
        ));
    }
    let mut buffer = vec![0; size];
    let output = reader
        .next_frame(&mut buffer)
        .map_err(|err| invalid(format!("strip PNG decode: {err}")))?;
    let data = &buffer[..output.buffer_size()];
    match output.color_type {
        png::ColorType::Rgb => Ok((data.to_vec(), PatchColor::Rgb)),
        png::ColorType::Rgba => {
            if data.chunks_exact(4).any(|pixel| pixel[3] != 0xff) {
                Ok((data.to_vec(), PatchColor::Rgba))
            } else {
                let mut rgb = Vec::with_capacity(data.len() / 4 * 3);
                for pixel in data.chunks_exact(4) {
                    rgb.extend_from_slice(&pixel[..3]);
                }
                Ok((rgb, PatchColor::Rgb))
            }
        }
        png::ColorType::Grayscale => {
            let mut rgb = Vec::with_capacity(data.len() * 3);
            for value in data {
                rgb.extend_from_slice(&[*value, *value, *value]);
            }
            Ok((rgb, PatchColor::Rgb))
        }
        png::ColorType::GrayscaleAlpha => {
            let mut rgba = Vec::with_capacity(data.len() * 2);
            for pixel in data.chunks_exact(2) {
                rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]]);
            }
            if rgba.chunks_exact(4).any(|pixel| pixel[3] != 0xff) {
                Ok((rgba, PatchColor::Rgba))
            } else {
                let mut rgb = Vec::with_capacity(rgba.len() / 4 * 3);
                for pixel in rgba.chunks_exact(4) {
                    rgb.extend_from_slice(&pixel[..3]);
                }
                Ok((rgb, PatchColor::Rgb))
            }
        }
        other => Err(invalid(format!(
            "unsupported strip PNG color type {other:?}"
        ))),
    }
}

fn sanitize_status(text: &str, cols: u16) -> String {
    let mut chars = text.chars().peekable();
    let mut output = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '\t' => output.push(' '),
            '\x1b' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') | Some('P') | Some('_') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            control if control.is_control() => {}
            visible => output.push(visible),
        }
    }
    let max = usize::from(cols);
    if output.chars().count() > max {
        output = output.chars().take(max.saturating_sub(1)).collect();
        output.push('…');
    }
    output
}

// ---------------------------------------------------------------------------
// Tests for parser details that do not need a pseudo-terminal.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod parser_tests {
    use std::os::unix::ffi::OsStringExt;

    use super::*;

    #[test]
    fn scanner_retains_probe_replies_and_keys() {
        let bytes = b"\x1b[6;34;17t\x1b_Gi=31;OK\x1b\\j";
        let (consumed, scan) = scan_bytes(bytes);
        assert_eq!(consumed, bytes.len());
        assert_eq!(
            scan.cell,
            Some(CellDims {
                width: 17,
                height: 34
            })
        );
        assert_eq!(scan.kitty, vec![KittyReply::Ok { frame: None }]);
        assert_eq!(scan.keys, b"j");
    }

    #[test]
    fn scanner_marks_partial_reply_incomplete() {
        let bytes = b"\x1b_Gi=31;OK\x1b\\\x1b[6;34";
        let (consumed, scan) = scan_bytes(bytes);
        assert_eq!(consumed, 12);
        assert!(scan.incomplete);
        assert_eq!(scan.kitty, vec![KittyReply::Ok { frame: None }]);
    }

    #[test]
    fn scanner_consumes_xtversion_without_losing_keys() {
        let bytes = b"\x1bP>|ghostty 1.4.0\x1b\\j";
        let (consumed, scan) = scan_bytes(bytes);
        assert_eq!(consumed, bytes.len());
        assert!(scan.saw_xtversion);
        assert_eq!(scan.keys, b"j");
        let identity = scan.xtversion.expect("identity");
        assert_eq!(identity.name, "ghostty");
        assert_eq!(identity.version_text, "1.4.0");
        assert_eq!(identity.version, Some((1, 4)));
        assert!(identity.supports_frame_editing());
    }

    #[test]
    fn scanner_rejects_foreign_and_malformed_identity() {
        let foreign = scan_bytes(b"\x1bP>|kitty(0.40.0)\x1b\\").1;
        assert!(foreign.saw_xtversion);
        let foreign = foreign.xtversion.expect("parsed");
        assert_eq!(foreign.name, "kitty");
        assert!(!foreign.supports_frame_editing());

        let malformed = scan_bytes(b"\x1bP>|\xff\xfe\x1b\\").1;
        assert!(malformed.saw_xtversion);
        assert_eq!(malformed.xtversion, None);
        assert!(malformed.keys.is_empty());

        // Non-XTVERSION DCS stays ordinary input.
        let other = scan_bytes(b"\x1bPq#0;2;0;0;0\x1b\\").1;
        assert!(!other.saw_xtversion);
        assert_eq!(other.keys, b"\x1bPq#0;2;0;0;0\x1b\\");
    }

    #[test]
    fn scanner_retains_split_xtversion_until_complete() {
        let (consumed, scan) = scan_bytes(b"\x1bP>|ghostty 1.");
        assert_eq!(consumed, 0);
        assert!(scan.incomplete);
        assert!(scan.keys.is_empty());

        let (consumed, scan) = scan_bytes(b"\x1bP>|ghostty 1.4.0\x1b\\j");
        assert_eq!(consumed, 20);
        assert!(scan.saw_xtversion);
        assert_eq!(scan.keys, b"j");
        assert!(scan.xtversion.expect("identity").supports_frame_editing());
    }

    #[test]
    fn xtversion_parser_handles_supported_shapes() {
        let ghostty = parse_xtversion(b">|ghostty 1.4.0").expect("ghostty");
        assert_eq!(ghostty.version, Some((1, 4)));
        assert!(ghostty.supports_frame_editing());

        let old = parse_xtversion(b">|ghostty 1.3.9").expect("old");
        assert!(!old.supports_frame_editing());

        let paren = parse_xtversion(b">|kitty(0.40.0)").expect("paren");
        assert_eq!(paren.name, "kitty");
        assert_eq!(paren.version, Some((0, 40)));

        // Names alone are parseable but never prove frame editing.
        let name_only = parse_xtversion(b">|ghostty").expect("name only");
        assert_eq!(name_only.version, None);
        assert!(!name_only.supports_frame_editing());

        assert_eq!(parse_xtversion(b">|"), None);
        assert_eq!(parse_xtversion(b"ghostty 1.4.0"), None);
    }

    #[test]
    fn status_is_sanitized_and_truncated() {
        assert_eq!(sanitize_status("hi\x1b[31mthere\n", 8), "hithere");
        assert_eq!(sanitize_status("abcdef", 4), "abc…");
    }

    #[test]
    fn frame_editing_gate_requires_verified_ghostty() {
        let hint =
            |program: Option<&str>, version: Option<&str>, term: Option<&str>| EnvironmentHint {
                term_program: program.map(str::to_string),
                term_program_version: version.map(str::to_string),
                term: term.map(str::to_string),
                kitty_window: false,
                graphics: classify_graphics(program, term, false),
            };
        let program = |program: &str, version: Option<&str>| hint(Some(program), version, None);
        assert!(program("ghostty", Some("1.4.0")).frame_editing_supported());
        assert!(program("ghostty", Some("1.4.0-2.fc42")).frame_editing_supported());
        assert!(program("ghostty", Some("2.0")).frame_editing_supported());
        assert!(!program("ghostty", Some("1.3.9")).frame_editing_supported());
        assert!(!program("kitty", Some("0.51.0")).frame_editing_supported());
        assert!(!program("WezTerm", Some("20240203")).frame_editing_supported());
        assert_eq!(
            program("ghostty", None).frame_editing_evidence(),
            FrameEditingEvidence::NeedsProbe
        );

        // A launcher may strip both Ghostty program hints while leaving the
        // terminfo name. That is only a reason to ask the terminal; it is not
        // positive version evidence on its own.
        assert_eq!(
            hint(None, None, Some("xterm-ghostty")).frame_editing_evidence(),
            FrameEditingEvidence::NeedsProbe
        );
        assert_eq!(
            hint(Some("ghostty"), None, Some("xterm-ghostty")).frame_editing_evidence(),
            FrameEditingEvidence::NeedsProbe
        );
        assert_eq!(
            hint(Some(""), None, Some("xterm-ghostty")).frame_editing_evidence(),
            FrameEditingEvidence::NeedsProbe
        );
        // A compatible version without a Ghostty program name is not positive
        // identity; the probe has to resolve it.
        assert_eq!(
            hint(None, Some("1.4.0"), Some("xterm-ghostty")).frame_editing_evidence(),
            FrameEditingEvidence::NeedsProbe
        );
        // An explicit old version is authoritative over the terminfo name.
        assert_eq!(
            hint(Some("ghostty"), Some("1.3.9"), Some("xterm-ghostty")).frame_editing_evidence(),
            FrameEditingEvidence::Unsupported
        );
        assert_eq!(
            hint(None, Some("1.3.9"), Some("xterm-ghostty")).frame_editing_evidence(),
            FrameEditingEvidence::Unsupported
        );
        // A malformed explicit version never enables the fallback.
        assert_eq!(
            hint(Some("ghostty"), Some("preview"), Some("xterm-ghostty")).frame_editing_evidence(),
            FrameEditingEvidence::Unsupported
        );
        // A conflicting program identity is never overridden by TERM.
        assert!(!hint(Some("tmux"), None, Some("xterm-ghostty")).frame_editing_supported());
        assert!(!hint(None, None, Some("xterm-256color")).frame_editing_supported());

        let identity = TerminalIdentity {
            name: "ghostty".to_string(),
            version_text: "1.4.0".to_string(),
            version: Some((1, 4)),
        };
        assert!(identity.supports_frame_editing());
        let old = TerminalIdentity {
            name: "ghostty".to_string(),
            version_text: "1.3.9".to_string(),
            version: Some((1, 3)),
        };
        assert!(!old.supports_frame_editing());
        let other = TerminalIdentity {
            name: "kitty".to_string(),
            version_text: "0.40.0".to_string(),
            version: Some((0, 40)),
        };
        assert!(!other.supports_frame_editing());
    }

    #[test]
    fn environment_detection_uses_ghostty_terminfo_probe_trigger() {
        let env = |pairs: &[(&str, OsString)]| {
            let pairs: Vec<(String, OsString)> = pairs
                .iter()
                .map(|(key, value)| (key.to_string(), value.clone()))
                .collect();
            EnvironmentHint::detect_from(|key| {
                pairs
                    .iter()
                    .find(|(name, _)| name == key)
                    .map(|(_, value)| value.clone())
            })
        };
        let text = |pairs: &[(&str, &str)]| {
            let owned: Vec<(&str, OsString)> = pairs
                .iter()
                .map(|(key, value)| (*key, OsString::from(value)))
                .collect();
            env(&owned)
        };

        let direct = text(&[("TERM", "xterm-ghostty")]);
        assert_eq!(direct.graphics, GraphicsHint::Ghostty);
        assert_eq!(
            direct.frame_editing_evidence(),
            FrameEditingEvidence::NeedsProbe
        );

        let conflicted = text(&[
            ("TERM", "xterm-ghostty"),
            ("TERM_PROGRAM", "tmux"),
            ("TERM_PROGRAM_VERSION", "3.5a"),
        ]);
        assert_eq!(conflicted.graphics, GraphicsHint::Other("tmux".into()));
        assert!(!conflicted.frame_editing_supported());

        let kitty_window = text(&[("TERM", "xterm-ghostty"), ("KITTY_WINDOW_ID", "1")]);
        assert_eq!(kitty_window.graphics, GraphicsHint::Kitty);
        assert!(!kitty_window.frame_editing_supported());

        // Presence, not UTF8 validity, selects the Kitty path.
        let non_utf8_kitty = env(&[("KITTY_WINDOW_ID", OsString::from_vec(vec![b'1', 0xff]))]);
        assert!(non_utf8_kitty.kitty_window);
        assert_eq!(non_utf8_kitty.graphics, GraphicsHint::Kitty);

        let versioned = text(&[
            ("TERM", "xterm-ghostty"),
            ("TERM_PROGRAM", "ghostty"),
            ("TERM_PROGRAM_VERSION", "1.4.0"),
        ]);
        assert_eq!(versioned.graphics, GraphicsHint::Ghostty);
        assert!(versioned.frame_editing_supported());
    }

    #[test]
    fn zlib_transport_needs_verified_direct_kitty_or_ghostty() {
        let env = |pairs: &[(&str, &str)]| {
            EnvironmentHint::detect_from(|key| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| OsString::from(value))
            })
        };
        let kitty = env(&[("TERM", "xterm-kitty"), ("KITTY_WINDOW_ID", "1")]);
        assert_eq!(
            default_surface_transport(&kitty, None, false),
            SurfaceTransport::Zlib
        );

        let ghostty = env(&[
            ("TERM", "xterm-ghostty"),
            ("TERM_PROGRAM", "ghostty"),
            ("TERM_PROGRAM_VERSION", "1.4.0"),
        ]);
        assert_eq!(
            default_surface_transport(&ghostty, None, true),
            SurfaceTransport::Zlib
        );
        // A Ghostty identity without the verified frame-edit path keeps PNG.
        assert_eq!(
            default_surface_transport(&ghostty, None, false),
            SurfaceTransport::Png
        );

        let plain = env(&[("TERM", "xterm-256color")]);
        assert_eq!(
            default_surface_transport(&plain, None, false),
            SurfaceTransport::Png
        );

        let probed = TerminalIdentity {
            name: "kitty".to_string(),
            version_text: "0.40.0".to_string(),
            version: Some((0, 40)),
        };
        assert_eq!(
            default_surface_transport(&plain, Some(&probed), false),
            SurfaceTransport::Zlib
        );
    }

    #[test]
    fn geometry_validates_dimensions() {
        let cell = CellPixels::new(16, 32).unwrap();
        let geometry = Geometry::compute(80, 24, cell, 1).unwrap();
        assert_eq!(geometry.content_rows(), 23);
        assert_eq!(geometry.physical_size(), (1280, 736));
        assert_eq!(geometry.css_size(), (640.0, 368.0));
        assert_eq!(geometry.scale(), 2.0);
        assert!(Geometry::compute(80, 1, cell, 1).is_err());
        assert!(Geometry::compute(1, 24, cell, 1).is_err());
        assert!(Geometry::compute(80, 24, cell, 0).is_err());
    }
}
