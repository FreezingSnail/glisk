//! Glyph atlas vs direct rendering baseline spike (`glisk-2hp.19.14`).
//!
//! Scratch-only comparison of the current Vello CPU default glyph path
//! (`atlas_cache(false)`, what anyrender/the product painter uses) against
//! `atlas_cache(true)` on the recorded Glisk text fixtures, plus fractional
//! non-text paths that atlas cannot affect.
//!
//! It measures, at 1x/1.5x/2x:
//!
//! * exact default-vs-atlas full-frame pixel/channel deltas, max delta, bbox,
//!   and sample locations;
//! * exact overlapping same-document-row parity over both content directions
//!   and the scroll deltas used by the renderer evidence tests;
//! * cold versus warm (persistent `Resources`) atlas parity, because the
//!   product painter currently creates a new painter/resources per frame;
//! * hinting and two font faces;
//! * fractional circles alone and mixed with glyphs, to show whether atlas
//!   fixes retained-row reuse beyond text;
//! * cold/warm render timing and allocator-measured atlas memory.
//!
//! Nothing here changes the product renderer, pager, config, default oracle, or
//! committed files. See README.md / RESULTS.md for the measured conclusion.
//!
//! Run from this directory:
//!
//! ```sh
//! cargo run --release --offline
//! cargo test --release --offline
//! ```

use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Instant;

use anyrender::Paint;
use anyrender::recording::{GlyphRunCommand, RenderCommand, Scene};
use blitz_dom::DocumentConfig;
use blitz_html::HtmlDocument;
use blitz_traits::shell::{ColorScheme, Viewport as BlitzViewport};
use glifo::FontEmbolden;
use vello_cpu::kurbo::{Affine, Circle, Diagonal2, Rect, Shape};
use vello_cpu::peniko::{Color, FontData, Style};
use vello_cpu::{Glyph, Pixmap, RenderContext, Resources};

const WIDTH_CSS: f64 = 220.0;
const HEIGHT_CSS: f64 = 140.0;
const SCALES: [f64; 3] = [1.0, 1.5, 2.0];
const SCROLL_DELTAS: [i32; 8] = [4, 8, 12, 16, 20, 24, 40, 80];
const TIMING_RUNS: usize = 15;
const ATLAS_PAGE_BYTES: usize = 4096 * 4096 * 4;

// ---------------------------------------------------------------------------
// Allocation accounting
// ---------------------------------------------------------------------------

struct CountingAllocator;

static CURRENT_ALLOC: AtomicIsize = AtomicIsize::new(0);
static PEAK_ALLOC: AtomicIsize = AtomicIsize::new(0);

fn note_alloc(size: usize) {
    let current = CURRENT_ALLOC.fetch_add(size as isize, Ordering::SeqCst) + size as isize;
    PEAK_ALLOC.fetch_max(current, Ordering::SeqCst);
}

fn note_dealloc(size: usize) {
    CURRENT_ALLOC.fetch_sub(size as isize, Ordering::SeqCst);
}

// SAFETY: forwards every call to the system allocator, only adding bookkeeping.
unsafe impl std::alloc::GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let pointer = unsafe { std::alloc::System.alloc(layout) };
        if !pointer.is_null() {
            note_alloc(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: std::alloc::Layout) {
        unsafe { std::alloc::System.dealloc(pointer, layout) };
        note_dealloc(layout.size());
    }

    unsafe fn realloc(
        &self,
        pointer: *mut u8,
        layout: std::alloc::Layout,
        new_size: usize,
    ) -> *mut u8 {
        let new_pointer = unsafe { std::alloc::System.realloc(pointer, layout, new_size) };
        if !new_pointer.is_null() {
            note_dealloc(layout.size());
            note_alloc(new_size);
        }
        new_pointer
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn alloc_mark() -> isize {
    let current = CURRENT_ALLOC.load(Ordering::SeqCst);
    PEAK_ALLOC.store(current, Ordering::SeqCst);
    current
}

fn alloc_since(base: isize) -> (isize, isize) {
    let net = CURRENT_ALLOC.load(Ordering::SeqCst) - base;
    let peak = PEAK_ALLOC.load(Ordering::SeqCst) - base;
    (net, peak.max(net))
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    GlyphText,
    FractionalPaths,
    Mixed,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::GlyphText => "glyph-text",
            Kind::FractionalPaths => "fractional-paths",
            Kind::Mixed => "mixed-glyph-path",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Default,
    AtlasCold,
    AtlasWarm,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Default => "default-direct",
            Mode::AtlasCold => "atlas-cold",
            Mode::AtlasWarm => "atlas-warm",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    /// Content moves down the framebuffer (scroll up).
    ContentDown,
    /// Content moves up the framebuffer (scroll down).
    ContentUp,
}

impl Direction {
    fn name(self) -> &'static str {
        match self {
            Direction::ContentDown => "content+",
            Direction::ContentUp => "content-",
        }
    }

    fn signed(self, delta: i32) -> i32 {
        match self {
            Direction::ContentDown => delta,
            Direction::ContentUp => -delta,
        }
    }
}

#[derive(Clone, Copy)]
struct CircleFixture {
    cx: f64,
    cy: f64,
    radius: f64,
}

const CIRCLES: [CircleFixture; 3] = [
    CircleFixture {
        cx: 113.3,
        cy: 84.823,
        radius: 9.19,
    },
    CircleFixture {
        cx: 128.6,
        cy: 84.166,
        radius: 3.98,
    },
    CircleFixture {
        cx: 61.25,
        cy: 84.1,
        radius: 6.3,
    },
];

fn fixture_html() -> String {
    // Same decision-report text fixture family used by the product viewport and
    // glyph evidence tests.
    let mut html = String::from(
        "<!doctype html><html><head><style>\
         html, body { margin: 0; padding: 0; background: #ffffff; color: #101010; }\
         body { font: 16px monospace; }\
         p, h1, h2 { margin: 0 0 8px 0; }\
         a { color: #0033aa; }\
         </style></head><body>\
         <h1 id=\"top\">Decision report</h1>\
         <p><a id=\"link\" href=\"#last\">Jump to the end</a></p>",
    );
    for index in 0..12 {
        html.push_str(&format!(
            "<p id=\"line{index}\">Line {index}: plain block text for glyph parity.</p>"
        ));
    }
    html.push_str("</body></html>");
    html
}

fn record_runs(
    scale: f64,
    hint_override: Option<bool>,
    font_override: Option<&FontData>,
) -> (Vec<GlyphRunCommand>, u16, u16) {
    let width = (WIDTH_CSS * scale).round() as u32;
    let height = (HEIGHT_CSS * scale).round() as u32;
    let html = fixture_html();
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
    let mut scene = Scene::new();
    blitz_paint::paint_scene(&mut scene, &mut document, scale, width, height, 0, 0);
    let mut runs: Vec<GlyphRunCommand> = scene
        .commands
        .into_iter()
        .filter_map(|command| match command {
            RenderCommand::GlyphRun(run) => Some(run),
            _ => None,
        })
        .collect();
    for run in &mut runs {
        if let Some(hint) = hint_override {
            run.hint = hint;
        }
        if let Some(font) = font_override {
            run.font_data = font.clone();
        }
    }
    (runs, width as u16, height as u16)
}

fn font_at(path: &str) -> Option<FontData> {
    let bytes = std::fs::read(path).ok()?;
    Some(FontData::new(vello_cpu::peniko::Blob::from(bytes), 0))
}

fn sans_font() -> Option<FontData> {
    [
        "/System/Library/Fonts/Supplemental/Arial.ttf",
        "/System/Library/Fonts/Helvetica.ttc",
        "/System/Library/Fonts/SFNS.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    ]
    .into_iter()
    .find_map(font_at)
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn solid_color(paint: &Paint) -> Option<Color> {
    match paint {
        Paint::Solid(color) => Some(*color),
        _ => None,
    }
}

fn draw_glyph_runs(
    context: &mut RenderContext,
    resources: &mut Resources,
    runs: &[GlyphRunCommand],
    atlas: bool,
    shift: Affine,
) {
    for run in runs {
        let Some(color) = solid_color(&run.brush) else {
            // The recorded decision fixture is solid text. Non-solid brushes
            // are reported by the caller and skipped rather than silently
            // flattened.
            continue;
        };
        if run.embolden.x != 0.0 || run.embolden.y != 0.0 {
            // Not present in this fixture; construct the embolden settings to
            // keep the replay faithful if it ever appears.
            let embolden = FontEmbolden::new(Diagonal2::new(run.embolden.x, run.embolden.y));
            let _ = embolden;
            panic!("fixture gained synthetic embolden; extend the replay");
        }
        context.set_transform(shift * run.transform);
        context.set_paint(color);
        let glyphs = || {
            run.glyphs.iter().map(|glyph| Glyph {
                id: glyph.id,
                x: glyph.x,
                y: glyph.y,
            })
        };
        match &run.style {
            Style::Fill(fill) => {
                context.set_fill_rule(*fill);
                let builder = context
                    .glyph_run(resources, &run.font_data)
                    .font_size(run.font_size)
                    .hint(run.hint)
                    .normalized_coords(&run.normalized_coords)
                    .glyph_transform(run.glyph_transform.unwrap_or_default())
                    .atlas_cache(atlas);
                let _ = builder.fill_glyphs(glyphs());
            }
            Style::Stroke(stroke) => {
                context.set_stroke(stroke.clone());
                let builder = context
                    .glyph_run(resources, &run.font_data)
                    .font_size(run.font_size)
                    .hint(run.hint)
                    .normalized_coords(&run.normalized_coords)
                    .glyph_transform(run.glyph_transform.unwrap_or_default())
                    .atlas_cache(atlas);
                let _ = builder.stroke_glyphs(glyphs());
            }
        }
    }
}

fn draw_fractional_paths(context: &mut RenderContext, scale: f64, shift: Affine) {
    context.set_transform(shift);
    context.set_paint(Color::BLACK);
    for circle in CIRCLES {
        let shape = Circle::new(
            (circle.cx * scale, circle.cy * scale),
            circle.radius * scale,
        );
        context.fill_path(&shape.to_path(0.05));
    }
}

fn render_frame(
    kind: Kind,
    runs: &[GlyphRunCommand],
    scale: f64,
    width: u16,
    height: u16,
    content_shift: i32,
    atlas: bool,
    resources: &mut Resources,
) -> Pixmap {
    let mut context = RenderContext::new(width, height);
    context.set_transform(Affine::IDENTITY);
    context.set_paint(Color::WHITE);
    context.fill_rect(&Rect::new(0.0, 0.0, f64::from(width), f64::from(height)));
    let shift = Affine::translate((0.0, f64::from(content_shift)));
    if matches!(kind, Kind::GlyphText | Kind::Mixed) {
        draw_glyph_runs(&mut context, resources, runs, atlas, shift);
    }
    if matches!(kind, Kind::FractionalPaths | Kind::Mixed) {
        draw_fractional_paths(&mut context, scale, shift);
    }
    let mut pixmap = Pixmap::new(width, height);
    context.render(pixmap.as_mut(), resources);
    pixmap
}

fn cold_frame(
    kind: Kind,
    runs: &[GlyphRunCommand],
    scale: f64,
    width: u16,
    height: u16,
    shift: i32,
    atlas: bool,
) -> Pixmap {
    let mut resources = Resources::new();
    render_frame(
        kind,
        runs,
        scale,
        width,
        height,
        shift,
        atlas,
        &mut resources,
    )
}

// ---------------------------------------------------------------------------
// Comparison
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct Drift {
    rows: usize,
    pixels: usize,
    channels: usize,
    max_delta: u8,
    bbox: Option<(u16, u16, u16, u16)>,
    sample_locations: Vec<(u16, u16)>,
}

impl Drift {
    fn absorb(&mut self, x: u16, y: u16, delta: u8) {
        self.pixels += 1;
        self.channels += usize::from(delta != 0);
        self.max_delta = self.max_delta.max(delta);
        self.bbox = Some(match self.bbox {
            None => (x, y, x, y),
            Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
        });
        if self.sample_locations.len() < 12 && !self.sample_locations.contains(&(x, y)) {
            self.sample_locations.push((x, y));
        }
    }
}

fn row_bytes(pixmap: &Pixmap, row: u16) -> &[u8] {
    let width = usize::from(pixmap.width());
    let start = usize::from(row) * width * 4;
    &pixmap.data_as_u8_slice()[start..start + width * 4]
}

/// Compare two equally sized frames where `after` is `before` translated down
/// by `dy` pixels (`dy` may be negative). Only overlapping document rows are
/// compared. Pixel parity is exact; channel max is reported for context.
fn shifted_drift(before: &Pixmap, after: &Pixmap, dy: i32) -> Drift {
    assert_eq!(before.width(), after.width());
    assert_eq!(before.height(), after.height());
    let width = before.width();
    let height = i32::from(before.height());
    // `after` is `before` translated down by `dy`, so before row y appears at
    // after row y + dy. Compare only rows present in both frames.
    let start = (-dy).max(0);
    let end = (height - dy).min(height);
    let mut drift = Drift::default();
    for y in start..end {
        let before_row = row_bytes(before, y as u16);
        let after_row = row_bytes(after, (y + dy) as u16);
        drift.rows += 1;
        for x in 0..usize::from(width) {
            let left = &before_row[x * 4..x * 4 + 4];
            let right = &after_row[x * 4..x * 4 + 4];
            let pixel_max = left
                .iter()
                .zip(right)
                .map(|(left, right)| left.abs_diff(*right))
                .max()
                .unwrap_or(0);
            if pixel_max != 0 {
                drift.absorb(x as u16, y as u16, pixel_max);
            }
        }
    }
    drift
}

fn parity_for(
    kind: Kind,
    runs: &[GlyphRunCommand],
    scale: f64,
    width: u16,
    height: u16,
    mode: Mode,
    direction: Direction,
    delta: i32,
) -> Drift {
    let signed = direction.signed(delta);
    match mode {
        Mode::Default => {
            let before = cold_frame(kind, runs, scale, width, height, 0, false);
            let after = cold_frame(kind, runs, scale, width, height, signed, false);
            shifted_drift(&before, &after, signed)
        }
        Mode::AtlasCold => {
            let before = cold_frame(kind, runs, scale, width, height, 0, true);
            let after = cold_frame(kind, runs, scale, width, height, signed, true);
            shifted_drift(&before, &after, signed)
        }
        Mode::AtlasWarm => {
            let mut resources = Resources::new();
            let before = render_frame(kind, runs, scale, width, height, 0, true, &mut resources);
            let after = render_frame(
                kind,
                runs,
                scale,
                width,
                height,
                signed,
                true,
                &mut resources,
            );
            shifted_drift(&before, &after, signed)
        }
    }
}

// ---------------------------------------------------------------------------
// Timing and memory
// ---------------------------------------------------------------------------

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(|left, right| left.total_cmp(right));
    values[values.len() / 2]
}

fn time_default_cold(runs: &[GlyphRunCommand], scale: f64, width: u16, height: u16) -> (f64, f64) {
    let mut samples = Vec::with_capacity(TIMING_RUNS);
    for _ in 0..TIMING_RUNS {
        let start = Instant::now();
        let frame = cold_frame(Kind::GlyphText, runs, scale, width, height, 0, false);
        std::hint::black_box(frame.data_as_u8_slice());
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    let p95 = {
        let mut sorted = samples.clone();
        sorted.sort_by(|left, right| left.total_cmp(right));
        sorted[(sorted.len() - 1) * 95 / 100]
    };
    (median(&mut samples), p95)
}

fn time_atlas_cold(runs: &[GlyphRunCommand], scale: f64, width: u16, height: u16) -> (f64, f64) {
    let mut samples = Vec::with_capacity(TIMING_RUNS);
    for _ in 0..TIMING_RUNS {
        let start = Instant::now();
        let frame = cold_frame(Kind::GlyphText, runs, scale, width, height, 0, true);
        std::hint::black_box(frame.data_as_u8_slice());
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    let p95 = {
        let mut sorted = samples.clone();
        sorted.sort_by(|left, right| left.total_cmp(right));
        sorted[(sorted.len() - 1) * 95 / 100]
    };
    (median(&mut samples), p95)
}

fn time_atlas_warm(runs: &[GlyphRunCommand], scale: f64, width: u16, height: u16) -> (f64, f64) {
    let mut resources = Resources::new();
    let warm = render_frame(
        Kind::GlyphText,
        runs,
        scale,
        width,
        height,
        0,
        true,
        &mut resources,
    );
    std::hint::black_box(warm.data_as_u8_slice());
    drop(warm);
    let mut samples = Vec::with_capacity(TIMING_RUNS);
    for _ in 0..TIMING_RUNS {
        let start = Instant::now();
        let frame = render_frame(
            Kind::GlyphText,
            runs,
            scale,
            width,
            height,
            0,
            true,
            &mut resources,
        );
        std::hint::black_box(frame.data_as_u8_slice());
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    let p95 = {
        let mut sorted = samples.clone();
        sorted.sort_by(|left, right| left.total_cmp(right));
        sorted[(sorted.len() - 1) * 95 / 100]
    };
    (median(&mut samples), p95)
}

/// Net and peak allocation for one fresh-resources render, excluding the
/// returned target pixels so the glyph-cache cost is legible.
fn cold_alloc(
    kind: Kind,
    runs: &[GlyphRunCommand],
    scale: f64,
    width: u16,
    height: u16,
    atlas: bool,
) -> (isize, isize) {
    let base = alloc_mark();
    let mut resources = Resources::new();
    let frame = render_frame(kind, runs, scale, width, height, 0, atlas, &mut resources);
    let (net, peak) = alloc_since(base);
    std::hint::black_box(frame.data_as_u8_slice());
    let target = (width as isize) * (height as isize) * 4;
    (net - target, peak - target)
}

/// Allocation for a second render with a persistent `Resources` atlas.
fn warm_alloc(runs: &[GlyphRunCommand], scale: f64, width: u16, height: u16) -> (isize, isize) {
    let mut resources = Resources::new();
    let cold = render_frame(
        Kind::GlyphText,
        runs,
        scale,
        width,
        height,
        0,
        true,
        &mut resources,
    );
    std::hint::black_box(cold.data_as_u8_slice());
    drop(cold);
    let base = alloc_mark();
    let frame = render_frame(
        Kind::GlyphText,
        runs,
        scale,
        width,
        height,
        0,
        true,
        &mut resources,
    );
    let (net, peak) = alloc_since(base);
    std::hint::black_box(frame.data_as_u8_slice());
    let target = (width as isize) * (height as isize) * 4;
    (net - target, peak - target)
}

// ---------------------------------------------------------------------------
// Reporting helpers
// ---------------------------------------------------------------------------

fn fmt_bbox(drift: &Drift) -> String {
    match drift.bbox {
        None => "-".to_string(),
        Some((x0, y0, x1, y1)) => format!("({x0},{y0})-({x1},{y1})"),
    }
}

fn fmt_locations(drift: &Drift) -> String {
    if drift.sample_locations.is_empty() {
        "-".to_string()
    } else {
        drift
            .sample_locations
            .iter()
            .map(|(x, y)| format!("({x},{y})"))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn fmt_cell(drift: &Drift) -> String {
    format!("{}/{}", drift.pixels, drift.max_delta)
}

// ---------------------------------------------------------------------------
// Main experiment
// ---------------------------------------------------------------------------

fn main() {
    println!("# Glyph atlas baseline spike results");
    println!();
    println!(
        "viewport {WIDTH_CSS}x{HEIGHT_CSS} CSS px, scales {SCALES:?}, \
         scroll deltas {SCROLL_DELTAS:?} physical px"
    );
    println!(
        "allocator bookkeeping active; atlas page constants are \
         {ATLAS_PAGE_BYTES} bytes (4096x4096 RGBA) for the vendored crate"
    );
    println!();

    let sans = sans_font();
    if sans.is_none() {
        eprintln!("note: no secondary sans font found; font matrix uses recorded face only");
    }

    for &scale in &SCALES {
        let (runs, width, height) = record_runs(scale, None, None);
        let non_solid = runs
            .iter()
            .filter(|run| solid_color(&run.brush).is_none())
            .count();
        println!(
            "## scale {scale}x ({width}x{height} physical px, {} recorded glyph runs, \
             {} non-solid)",
            runs.len(),
            non_solid
        );
        println!();

        // Full-frame default-vs-atlas delta at three absolute content offsets.
        println!("### Full-frame default vs atlas (same content position)");
        println!();
        println!("| content shift | pixels | channels | max | bbox | sample locations |");
        println!("|---:|---:|---:|---:|---|---|");
        for shift in [-20i32, 0, 20] {
            let default = cold_frame(Kind::GlyphText, &runs, scale, width, height, shift, false);
            let atlas = cold_frame(Kind::GlyphText, &runs, scale, width, height, shift, true);
            let drift = shifted_drift(&default, &atlas, 0);
            println!(
                "| {shift:+} | {} | {} | {} | {} | {} |",
                drift.pixels,
                drift.channels,
                drift.max_delta,
                fmt_bbox(&drift),
                fmt_locations(&drift)
            );
        }
        println!();

        // Same-document-row parity over both directions/deltas and cache modes.
        for kind in [Kind::GlyphText, Kind::FractionalPaths, Kind::Mixed] {
            println!("### Same-document-row parity: {}", kind.name());
            println!();
            println!(
                "| mode | direction | {} | total px | max | worst delta |",
                SCROLL_DELTAS
                    .iter()
                    .map(|delta| format!("{delta}"))
                    .collect::<Vec<_>>()
                    .join(" | ")
            );
            println!(
                "|---|---|{}---:|---:|---:|",
                "---:|".repeat(SCROLL_DELTAS.len())
            );
            for mode in [Mode::Default, Mode::AtlasCold, Mode::AtlasWarm] {
                for direction in [Direction::ContentDown, Direction::ContentUp] {
                    let mut cells = Vec::new();
                    let mut total = Drift::default();
                    let mut worst_delta = 0;
                    for delta in SCROLL_DELTAS {
                        let drift =
                            parity_for(kind, &runs, scale, width, height, mode, direction, delta);
                        if drift.pixels > 0 && worst_delta == 0 {
                            worst_delta = delta;
                        }
                        total.rows += drift.rows;
                        total.pixels += drift.pixels;
                        total.channels += drift.channels;
                        total.max_delta = total.max_delta.max(drift.max_delta);
                        cells.push(fmt_cell(&drift));
                    }
                    println!(
                        "| {} | {} | {} | {} | {} | {} |",
                        mode.name(),
                        direction.name(),
                        cells.join(" | "),
                        total.pixels,
                        total.max_delta,
                        if worst_delta == 0 {
                            "-".to_string()
                        } else {
                            worst_delta.to_string()
                        }
                    );
                }
            }
            println!();
        }

        // Order sensitivity: paint the same glyph set in reverse run order
        // (simulating a scroll where content leaves and is recorded in a
        // different order). A cold atlas allocates slots in visit order, so
        // identical glyphs can land in different slots; a persistent cache
        // keeps the original slots.
        if runs.len() > 1 {
            println!("### Atlas cache/order sensitivity (same glyph set, reversed run order)");
            println!();
            println!("| mode | pixels | channels | max | bbox | sample locations |");
            println!("|---|---:|---:|---:|---|---|");
            let mut reversed = runs.clone();
            reversed.reverse();
            for mode in [Mode::AtlasCold, Mode::AtlasWarm] {
                let drift = match mode {
                    Mode::AtlasCold => {
                        let first =
                            cold_frame(Kind::GlyphText, &runs, scale, width, height, 0, true);
                        let second =
                            cold_frame(Kind::GlyphText, &reversed, scale, width, height, 0, true);
                        shifted_drift(&first, &second, 0)
                    }
                    Mode::AtlasWarm => {
                        let mut resources = Resources::new();
                        let first = render_frame(
                            Kind::GlyphText,
                            &runs,
                            scale,
                            width,
                            height,
                            0,
                            true,
                            &mut resources,
                        );
                        let second = render_frame(
                            Kind::GlyphText,
                            &reversed,
                            scale,
                            width,
                            height,
                            0,
                            true,
                            &mut resources,
                        );
                        shifted_drift(&first, &second, 0)
                    }
                    Mode::Default => unreachable!(),
                };
                println!(
                    "| {} | {} | {} | {} | {} | {} |",
                    mode.name(),
                    drift.pixels,
                    drift.channels,
                    drift.max_delta,
                    fmt_bbox(&drift),
                    fmt_locations(&drift)
                );
            }
            println!();
        }

        // Font/hint matrix.
        println!("### Hinting/font matrix (delta 20, both directions)");
        println!();
        println!(
            "| font | hint | default px down/up | atlas-warm px down/up | \
             default vs atlas frame px/ch/max |"
        );
        println!("|---|---|---:|---:|---:|");
        let mut faces: Vec<(&str, Option<FontData>)> = vec![("recorded", None)];
        if let Some(ref sans) = sans {
            faces.push(("sans", Some(sans.clone())));
        }
        for (face_name, face) in faces {
            for hint in [true, false] {
                let (variant, _, _) = record_runs(scale, Some(hint), face.as_ref());
                let down_default = parity_for(
                    Kind::GlyphText,
                    &variant,
                    scale,
                    width,
                    height,
                    Mode::Default,
                    Direction::ContentDown,
                    20,
                );
                let up_default = parity_for(
                    Kind::GlyphText,
                    &variant,
                    scale,
                    width,
                    height,
                    Mode::Default,
                    Direction::ContentUp,
                    20,
                );
                let down_atlas = parity_for(
                    Kind::GlyphText,
                    &variant,
                    scale,
                    width,
                    height,
                    Mode::AtlasWarm,
                    Direction::ContentDown,
                    20,
                );
                let up_atlas = parity_for(
                    Kind::GlyphText,
                    &variant,
                    scale,
                    width,
                    height,
                    Mode::AtlasWarm,
                    Direction::ContentUp,
                    20,
                );
                let default_frame =
                    cold_frame(Kind::GlyphText, &variant, scale, width, height, 0, false);
                let atlas_frame =
                    cold_frame(Kind::GlyphText, &variant, scale, width, height, 0, true);
                let frame_drift = shifted_drift(&default_frame, &atlas_frame, 0);
                println!(
                    "| {face_name} | {hint} | {}/{} | {}/{} | {}/{}/{} |",
                    down_default.pixels,
                    up_default.pixels,
                    down_atlas.pixels,
                    up_atlas.pixels,
                    frame_drift.pixels,
                    frame_drift.channels,
                    frame_drift.max_delta
                );
            }
        }
        println!();

        // Cost and memory.
        println!("### Cost and memory (glyph fixture)");
        println!();
        println!(
            "| mode | median ms | p95 ms | cold net B | cold peak B | warm net B | \
             implied atlas pages |"
        );
        println!("|---|---:|---:|---:|---:|---:|---:|");
        let (default_median, default_p95) = time_default_cold(&runs, scale, width, height);
        let (atlas_cold_median, atlas_cold_p95) = time_atlas_cold(&runs, scale, width, height);
        let (atlas_warm_median, atlas_warm_p95) = time_atlas_warm(&runs, scale, width, height);
        let (default_cold_net, default_cold_peak) =
            cold_alloc(Kind::GlyphText, &runs, scale, width, height, false);
        let (atlas_cold_net, atlas_cold_peak) =
            cold_alloc(Kind::GlyphText, &runs, scale, width, height, true);
        let (atlas_warm_net, _) = warm_alloc(&runs, scale, width, height);
        let extra = (atlas_cold_net - default_cold_net).max(0) as usize;
        let pages = (extra + ATLAS_PAGE_BYTES / 2) / ATLAS_PAGE_BYTES;
        println!(
            "| default | {default_median:.3} | {default_p95:.3} | \
             {default_cold_net} | {default_cold_peak} | - | 0 |"
        );
        println!(
            "| atlas-cold | {atlas_cold_median:.3} | {atlas_cold_p95:.3} | \
             {atlas_cold_net} | {atlas_cold_peak} | - | {pages} |"
        );
        println!(
            "| atlas-warm | {atlas_warm_median:.3} | {atlas_warm_p95:.3} | \
             - | - | {atlas_warm_net} | {pages} |"
        );
        println!();
        println!(
            "Atlas cold allocation over default: {extra} B (~{:.1} MiB), \
             consistent with {pages} lazily allocated 4096x4096 RGBA page(s).",
            extra as f64 / (1024.0 * 1024.0)
        );
        println!();
    }

    println!("## Notes");
    println!();
    println!(
        "- The default column is the unchanged `render()` path (`atlas_cache(false)`); \
         no product renderer, config, pager, or oracle file was modified."
    );
    println!(
        "- Product `Viewport::paint` constructs a new `VelloCpuScenePainter` (new \
         `Resources`) per frame, which corresponds to `atlas-cold`, not `atlas-warm`."
    );
    println!(
        "- `atlas-warm` deliberately persists one `Resources` across the pair of frames; \
         that is a follow-on product change, not current behavior."
    );
    println!(
        "- Fractional paths are unaffected by the glyph atlas flag; a mixed scene can only \
         become exact once path coverage also samples at a stable document coordinate."
    );
}

// ---------------------------------------------------------------------------
// Permanent scratch-crate tests (run with `cargo test --release --offline`)
// ---------------------------------------------------------------------------

#[cfg(test)]
fn render_with_default_settings(
    kind: Kind,
    runs: &[GlyphRunCommand],
    scale: f64,
    width: u16,
    height: u16,
) -> Pixmap {
    let mut context = RenderContext::new(width, height);
    context.set_transform(Affine::IDENTITY);
    context.set_paint(Color::WHITE);
    context.fill_rect(&Rect::new(0.0, 0.0, f64::from(width), f64::from(height)));
    let shift = Affine::IDENTITY;
    if matches!(kind, Kind::GlyphText | Kind::Mixed) {
        draw_glyph_runs(&mut context, &mut Resources::new(), runs, false, shift);
    }
    if matches!(kind, Kind::FractionalPaths | Kind::Mixed) {
        draw_fractional_paths(&mut context, scale, shift);
    }
    let mut pixmap = Pixmap::new(width, height);
    context.render_with(
        pixmap.as_mut(),
        &mut Resources::new(),
        vello_cpu::RasterizerSettings::default(),
    );
    pixmap
}

#[test]
fn default_replay_matches_default_rasterizer_settings() {
    for scale in SCALES {
        let (runs, width, height) = record_runs(scale, None, None);
        let default = cold_frame(Kind::GlyphText, &runs, scale, width, height, 0, false);
        let settings = render_with_default_settings(Kind::GlyphText, &runs, scale, width, height);
        assert_eq!(
            default.data_as_u8_slice(),
            settings.data_as_u8_slice(),
            "{scale}x: the harness default must stay byte-identical to default settings"
        );
    }
}

#[test]
fn atlas_warm_glyph_rows_are_exact_in_both_directions() {
    for scale in SCALES {
        let (runs, width, height) = record_runs(scale, None, None);
        for direction in [Direction::ContentDown, Direction::ContentUp] {
            for delta in SCROLL_DELTAS {
                let drift = parity_for(
                    Kind::GlyphText,
                    &runs,
                    scale,
                    width,
                    height,
                    Mode::AtlasWarm,
                    direction,
                    delta,
                );
                assert_eq!(
                    drift.pixels,
                    0,
                    "{scale}x {} {delta}: warm atlas glyph rows must be exact, got {} px max {}",
                    direction.name(),
                    drift.pixels,
                    drift.max_delta
                );
            }
        }
    }
}

#[test]
fn atlas_warm_handles_reversed_run_order() {
    for scale in SCALES {
        let (runs, width, height) = record_runs(scale, None, None);
        if runs.len() < 2 {
            return;
        }
        let mut reversed = runs.clone();
        reversed.reverse();
        let mut resources = Resources::new();
        let first = render_frame(
            Kind::GlyphText,
            &runs,
            scale,
            width,
            height,
            0,
            true,
            &mut resources,
        );
        let second = render_frame(
            Kind::GlyphText,
            &reversed,
            scale,
            width,
            height,
            0,
            true,
            &mut resources,
        );
        let drift = shifted_drift(&first, &second, 0);
        assert_eq!(
            drift.pixels, 0,
            "{scale}x: persistent atlas must reuse slots across run order changes"
        );
    }
}

#[test]
fn atlas_does_not_remove_fractional_path_drift() {
    let mut observed = 0;
    for scale in SCALES {
        let (runs, width, height) = record_runs(scale, None, None);
        for direction in [Direction::ContentDown, Direction::ContentUp] {
            for delta in SCROLL_DELTAS {
                let drift = parity_for(
                    Kind::FractionalPaths,
                    &runs,
                    scale,
                    width,
                    height,
                    Mode::AtlasWarm,
                    direction,
                    delta,
                );
                assert!(
                    drift.max_delta <= 1,
                    "{scale}x {} {delta}: path drift must stay one level",
                    direction.name()
                );
                observed += drift.pixels;
            }
        }
    }
    assert!(
        observed > 0,
        "fractional paths must still drift with the glyph atlas enabled"
    );
}

#[test]
fn atlas_does_not_remove_mixed_scene_path_drift() {
    let mut observed = 0;
    for scale in SCALES {
        let (runs, width, height) = record_runs(scale, None, None);
        for direction in [Direction::ContentDown, Direction::ContentUp] {
            for delta in SCROLL_DELTAS {
                let drift = parity_for(
                    Kind::Mixed,
                    &runs,
                    scale,
                    width,
                    height,
                    Mode::AtlasWarm,
                    direction,
                    delta,
                );
                assert!(
                    drift.max_delta <= 1,
                    "{scale}x {} {delta}: mixed drift must stay one level",
                    direction.name()
                );
                observed += drift.pixels;
            }
        }
    }
    assert!(
        observed > 0,
        "a mixed glyph+path scene must retain path drift under the atlas"
    );
}

#[test]
fn default_glyph_drift_when_present_is_sparse_and_one_level() {
    let (runs, width, height) = record_runs(1.0, None, None);
    let mut observed = 0;
    for direction in [Direction::ContentDown, Direction::ContentUp] {
        for delta in SCROLL_DELTAS {
            let drift = parity_for(
                Kind::GlyphText,
                &runs,
                1.0,
                width,
                height,
                Mode::Default,
                direction,
                delta,
            );
            assert!(
                drift.max_delta <= 1,
                "default glyph drift must stay one level, got {}",
                drift.max_delta
            );
            observed += drift.pixels;
        }
    }
    // This fixture produces sparse default drift on macOS; do not fail on a
    // platform where the rounding boundary is not hit, but record it.
    eprintln!("default 1x sparse glyph drift pixels: {observed}");
}
