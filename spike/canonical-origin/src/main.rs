//! Canonical-origin sampling feasibility spike (glisk-2hp.19.9).
//!
//! The retained-pixel path in `src/viewport.rs` assumes that a document row
//! rasterizes to the same bytes whenever the framebuffer translation changes by
//! a whole number of physical pixels. Vello CPU 0.3.0 samples paint at *target*
//! coordinates (`sample = target pixel + paint origin`), so moving the scene
//! changes the coordinate at which gradients, glyphs, and images are evaluated.
//!
//! This harness records the same fixtures in *document* coordinates and
//! rasterizes them into a viewport-sized target with a signed scene offset
//! (`vendor/vello_cpu` patch). The fine rasterizer then samples every document
//! row at its absolute scene coordinate, independent of scroll position.
//!
//! It measures, for fractional gradients, glyph runs, raster images, blurred
//! rounded rects, box shadows, filter layers, clipping, and root backgrounds at
//! 1x/1.5x/2x:
//!
//! * exact same-document-row parity across scroll positions (the 19.4 oracle);
//! * canonical full-frame drift relative to the current direct-paint output;
//! * canonical strip parity;
//! * render time and the document-height / memory bounds.
//!
//! Run: `cargo run --release --offline` from this directory.

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use vello_cpu::{
    filter_effects::{EdgeMode, Filter, FilterPrimitive},
    kurbo::{Affine, Point, Rect},
    peniko::{Blob, Color, Extend, FontData, Gradient, ImageQuality, ImageSampler},
    Glyph, Image, ImageSource, Pixmap, RasterizerSettings, RenderContext, RenderSettings, Resources,
};

const WIDTH: u16 = 192;
const HEIGHT: u16 = 160;
const DOC_CSS_HEIGHT: f64 = 340.0;
const SCALES: [f64; 3] = [1.0, 1.5, 2.0];
const SCROLLS_PHYS: [i32; 5] = [0, 13, 37, 61, 97];
const TIMING_ITERATIONS: usize = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    FractionalGradient,
    Glyphs,
    RasterImage,
    Blur,
    BoxShadow,
    FilterLayer,
    Clipping,
    RootBackgroundDoc,
    RootBackgroundSolid,
    RootBackgroundViewport,
}

impl Class {
    const ALL: [Class; 10] = [
        Class::FractionalGradient,
        Class::Glyphs,
        Class::RasterImage,
        Class::Blur,
        Class::BoxShadow,
        Class::FilterLayer,
        Class::Clipping,
        Class::RootBackgroundDoc,
        Class::RootBackgroundSolid,
        Class::RootBackgroundViewport,
    ];

    fn name(self) -> &'static str {
        match self {
            Class::FractionalGradient => "fractional-gradient",
            Class::Glyphs => "glyphs",
            Class::RasterImage => "raster-image",
            Class::Blur => "blur",
            Class::BoxShadow => "box-shadow",
            Class::FilterLayer => "filter-layer",
            Class::Clipping => "clipping",
            Class::RootBackgroundDoc => "root-background-doc",
            Class::RootBackgroundSolid => "root-background-solid",
            Class::RootBackgroundViewport => "root-background-viewport",
        }
    }

    /// Classes whose content is a function of the document coordinate and must
    /// satisfy exact same-row parity. The viewport-attached non-solid root
    /// background is measured but recorded as an exclusion: its pixels are a
    /// function of the target row, so it cannot be reconstructed by row
    /// shifting without a separately composited background layer.
    fn required(self) -> bool {
        self != Class::RootBackgroundViewport
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Canonical,
    Legacy,
}

struct Drift {
    rows_compared: usize,
    differing_pixels: usize,
    max_delta: u8,
}

impl Drift {
    fn exact(&self) -> bool {
        self.differing_pixels == 0
    }
}

fn main() {
    let font = font_data();
    if font.is_none() {
        eprintln!(
            "note: no usable system font found; the glyph class is reported as skipped"
        );
    }

    println!("# Canonical-origin sampling spike results");
    println!();
    println!(
        "viewport {WIDTH}x{HEIGHT} physical px, document {DOC_CSS_HEIGHT} CSS px, \
         scroll positions {SCROLLS_PHYS:?} physical px"
    );
    println!();

    let mut failures = 0usize;
    for &scale in &SCALES {
        let doc_phys = document_height(scale);
        println!(
            "## scale {scale}x (document {} physical px, {} vello rows)",
            doc_phys,
            doc_phys / 4
        );
        println!();
        println!(
            "| class | legacy same-row drift | canonical same-row drift | canonical vs legacy full frame | required |"
        );
        println!("|---|---:|---:|---:|:---:|");
        for class in Class::ALL {
            if class == Class::Glyphs && font.is_none() {
                println!("| {} | skipped (no font) | skipped (no font) | skipped | yes |", class.name());
                failures += 1;
                continue;
            }
            let mut legacy_drift = 0usize;
            let mut canon_drift = 0usize;
            let mut cross = (0usize, 0u8);
            for (i, &a) in SCROLLS_PHYS.iter().enumerate() {
                for &b in &SCROLLS_PHYS[i + 1..] {
                    let legacy_a = render_frame(Mode::Legacy, class, scale, a, HEIGHT, font.as_ref());
                    let legacy_b = render_frame(Mode::Legacy, class, scale, b, HEIGHT, font.as_ref());
                    legacy_drift += compare_doc_rows(&legacy_a, a, &legacy_b, b, scale).differing_pixels;
                    let canon_a = render_frame(Mode::Canonical, class, scale, a, HEIGHT, font.as_ref());
                    let canon_b = render_frame(Mode::Canonical, class, scale, b, HEIGHT, font.as_ref());
                    canon_drift += compare_doc_rows(&canon_a, a, &canon_b, b, scale).differing_pixels;
                }
            }
            for &scroll in SCROLLS_PHYS.iter().filter(|&&s| s != 0) {
                let legacy = render_frame(Mode::Legacy, class, scale, scroll, HEIGHT, font.as_ref());
                let canon = render_frame(Mode::Canonical, class, scale, scroll, HEIGHT, font.as_ref());
                let drift = compare_targets(&legacy, &canon);
                cross.0 = cross.0.max(drift.differing_pixels);
                cross.1 = cross.1.max(drift.max_delta);
            }
            let required = class.required();
            if required && canon_drift != 0 {
                failures += 1;
            }
            println!(
                "| {} | {} px | {} px | {} px, max delta {} | {} |",
                class.name(),
                legacy_drift,
                canon_drift,
                cross.0,
                cross.1,
                if required { "yes" } else { "no (exclusion)" }
            );
        }
        println!();
    }

    // Strip parity: a canonical strip for newly exposed rows must equal the
    // matching rows of a fresh canonical frame.
    println!("## canonical strip parity (fractional gradient)");
    println!();
    println!("| scale | shift | rows | differing px | max delta |");
    println!("|---|---:|---:|---:|---:|");
    for &scale in &SCALES {
        for &shift in &[13i32, 37, 48] {
            let fresh = render_frame(Mode::Canonical, Class::FractionalGradient, scale, shift, HEIGHT, font.as_ref());
            let strip_top = HEIGHT as i32 - shift;
            let strip = render_frame(
                Mode::Canonical,
                Class::FractionalGradient,
                scale,
                shift + strip_top,
                shift as u16,
                font.as_ref(),
            );
            let mut drift = Drift {
                rows_compared: 0,
                differing_pixels: 0,
                max_delta: 0,
            };
            let row_len = usize::from(WIDTH) * 4;
            for y in 0..shift as usize {
                let strip_row = y * row_len;
                let fresh_row = (strip_top as usize + y) * row_len;
                for x in 0..usize::from(WIDTH) {
                    let a = strip_row + x * 4;
                    let b = fresh_row + x * 4;
                    let left = &strip.data_as_u8_slice()[a..a + 4];
                    let right = &fresh.data_as_u8_slice()[b..b + 4];
                    drift.rows_compared += 1;
                    if left != right {
                        drift.differing_pixels += 1;
                        drift.max_delta = drift
                            .max_delta
                            .max(left.iter().zip(right).map(|(l, r)| l.abs_diff(*r)).max().unwrap_or(0));
                    }
                }
            }
            if !drift.exact() {
                failures += 1;
            }
            println!(
                "| {scale}x | {shift} | {} | {} | {} |",
                drift.rows_compared, drift.differing_pixels, drift.max_delta
            );
        }
    }
    println!();

    // Timing and memory bounds.
    println!("## cost and bounds");
    println!();
    println!(
        "| scale | mode | full frame median | target | intermediate | scene row state | rows |"
    );
    println!("|---|---|---:|---:|---:|---:|---:|");
    for &scale in &SCALES {
        let doc_phys = document_height(scale);
        let row_state = vello_cpu::estimated_scene_row_state_bytes(doc_phys);
        for mode in [Mode::Legacy, Mode::Canonical] {
            let median = median_render_us(mode, Class::FractionalGradient, scale, 0, HEIGHT, font.as_ref());
            println!(
                "| {scale}x | {} | {:.3} ms | {} B | {} B | {} B | {} |",
                if mode == Mode::Canonical { "canonical" } else { "legacy" },
                median / 1000.0,
                doc_phys_to_target_bytes(),
                if mode == Mode::Canonical { 3 * usize::from(WIDTH) * 4 } else { 0 },
                row_state,
                doc_phys / 4
            );
        }
    }
    println!();
    println!(
        "| scale | strip shift | target | strip median | full frame median | strip/full |"
    );
    println!("|---|---:|---:|---:|---:|---:|");
    for &scale in &SCALES {
        let shift = 37i32;
        let strip = median_render_us(Mode::Canonical, Class::FractionalGradient, scale, 200, shift as u16, font.as_ref());
        let full = median_render_us(Mode::Canonical, Class::FractionalGradient, scale, 200, HEIGHT, font.as_ref());
        println!(
            "| {scale}x | {shift} | {} B | {:.3} ms | {:.3} ms | {:.2} |",
            usize::from(WIDTH) * shift as usize * 4,
            strip / 1000.0,
            full / 1000.0,
            strip / full
        );
    }
    println!();

    println!("## scene-height limits");
    println!();
    for &scale in &SCALES {
        println!(
            "- {scale}x: RenderContext scene height is u16, so the document-space scene is capped at \
             {} physical px = {:.0} CSS px.",
            u16::MAX,
            f64::from(u16::MAX) / scale
        );
    }
    println!(
        "- Per-frame bucketer state is one row per 4 physical scene rows: \
         {} B of target plus O(doc_height/4) row state (measured below).",
        doc_phys_to_target_bytes()
    );
    println!();

    // Tall-document scaling: per-row state cost.
    println!("## tall-document cost (2x, fractional gradient, scroll 0)");
    println!();
    println!("| CSS height | physical rows | vello rows | scene row state | median render | target |");
    println!("|---|---:|---:|---:|---:|---:|");
    for css_height in [340.0f64, 2_000.0, 8_000.0, 30_000.0] {
        let doc_phys = document_height_for(2.0, css_height);
        let median = median_tall_doc_us(doc_phys);
        println!(
            "| {css_height:.0} | {doc_phys} | {} | {} B | {:.3} ms | {} B |",
            doc_phys / 4,
            vello_cpu::estimated_scene_row_state_bytes(doc_phys),
            median / 1000.0,
            doc_phys_to_target_bytes()
        );
    }
    println!();

    // Root-background accounting.
    println!("## root-background accounting");
    println!();
    println!(
        "- Solid viewport-attached root background is row-invariant and can be reused \
         (uniform paint)."
    );
    println!(
        "- Document-anchored (scrolling) root background satisfies same-document-row parity."
    );
    println!(
        "- Non-solid viewport-attached root background is target-row content: the same \
         document row has a different color at each scroll position, so it cannot be \
         reconstructed from retained pixels. It must either force a full-frame \
         fallback or be detected and composited as a separate per-frame background layer."
    );
    println!();

    println!("## verdict");
    println!();
    if failures == 0 {
        println!("PASS: exact same-document-row parity for every required class at 1x/1.5x/2x.");
    } else {
        println!(
            "FAIL: {failures} required measurement(s) were not exact; see the tables above."
        );
    }

    if failures != 0 {
        std::process::exit(1);
    }
}

fn document_height(scale: f64) -> u16 {
    document_height_for(scale, DOC_CSS_HEIGHT)
}

fn document_height_for(scale: f64, css_height: f64) -> u16 {
    let raw = (css_height * scale).ceil() as u32;
    let aligned = raw.div_ceil(4) * 4;
    u16::try_from(aligned).expect("document height fits in u16")
}

fn doc_phys_to_target_bytes() -> usize {
    usize::from(WIDTH) * usize::from(HEIGHT) * 4
}

/// Record and rasterize one fixture.
///
/// `scroll` is the physical document pixel at the top of the target and
/// `target_height` is the number of physical rows to produce. For a full frame
/// this is `HEIGHT`; for a strip it is the newly exposed row count.
fn render_frame(
    mode: Mode,
    class: Class,
    scale: f64,
    scroll: i32,
    target_height: u16,
    font: Option<&FontData>,
) -> Pixmap {
    let doc_phys = document_height(scale);
    let scene_height = match mode {
        Mode::Canonical => doc_phys,
        Mode::Legacy => HEIGHT,
    };
    let base = match mode {
        Mode::Canonical => Affine::IDENTITY,
        Mode::Legacy => Affine::translate((0.0, -f64::from(scroll))),
    };
    // The vendored Regions mapping can only crop at tile-aligned scene rows.
    // Canonical frames therefore render a tile-aligned band into a fixed
    // viewport + 3-row intermediate, then copy the requested rows out. Paint is
    // still sampled at the absolute document coordinate, so the copy does not
    // change any pixel.
    let (render_height, offset, crop_rows) = match mode {
        Mode::Canonical => {
            let aligned = scroll - scroll.rem_euclid(4);
            let crop = (scroll - aligned) as u16;
            (target_height + crop, (0, -aligned), crop as usize)
        }
        Mode::Legacy => (target_height, (0, 0), 0),
    };
    let mut ctx = RenderContext::new_with(
        WIDTH,
        scene_height,
        RenderSettings {
            // Deterministic single-threaded timing.
            num_threads: 0,
            ..RenderSettings::default()
        },
    );
    let mut resources = Resources::new();
    ctx.set_transform(base);

    // Emulate Blitz's viewport clipping. The clip is expressed in document
    // coordinates. Filter layers are the exception: Vello applies the filter
    // in pixmap-local space, so a viewport-clipped layer bbox shifts with the
    // scroll position and changes the kernel phase. An effect-aware recorder
    // must keep filter-layer bounds canonical (here: the whole document). See
    // RESULTS.md.
    let doc_top = f64::from(scroll);
    let clip = if mode == Mode::Canonical && class == Class::FilterLayer {
        Rect::new(0.0, 0.0, f64::from(WIDTH), f64::from(doc_phys))
    } else {
        Rect::new(
            0.0,
            doc_top,
            f64::from(WIDTH),
            doc_top + f64::from(target_height),
        )
    };
    ctx.push_clip_rect(&clip);

    draw(
        &mut ctx,
        &mut resources,
        class,
        scale,
        doc_phys,
        scroll,
        font,
    );

    ctx.pop_clip();

    let mut target = Pixmap::new(WIDTH, render_height);
    ctx.render_with(
        target.as_mut(),
        &mut resources,
        RasterizerSettings {
            offset,
            ..RasterizerSettings::default()
        },
    );
    if crop_rows == 0 {
        target
    } else {
        crop_pixmap(&target, crop_rows, usize::from(target_height))
    }
}

/// Copy `height` rows starting at `first_row` into a new pixmap.
fn crop_pixmap(source: &Pixmap, first_row: usize, height: usize) -> Pixmap {
    let row_len = usize::from(WIDTH) * 4;
    let mut out = Pixmap::new(WIDTH, height as u16);
    for y in 0..height {
        let src = (first_row + y) * row_len;
        let dst = y * row_len;
        out.data_as_u8_slice_mut()[dst..dst + row_len]
            .copy_from_slice(&source.data_as_u8_slice()[src..src + row_len]);
    }
    out
}

fn draw(
    ctx: &mut RenderContext,
    resources: &mut Resources,
    class: Class,
    scale: f64,
    doc_phys: u16,
    scroll: i32,
    font: Option<&FontData>,
) {
    let s = scale;
    let width = f64::from(WIDTH);
    let doc_bottom = f64::from(doc_phys);
    let view_top = f64::from(scroll);
    let view_bottom = view_top + f64::from(HEIGHT);

    // Content fixtures paint on a solid viewport background. Solid paint is
    // row-invariant, so it isolates the class under test.
    if !matches!(
        class,
        Class::RootBackgroundDoc | Class::RootBackgroundSolid | Class::RootBackgroundViewport
    ) {
        ctx.set_paint(Color::from_rgb8(0xff, 0xff, 0xff));
        ctx.fill_rect(&Rect::new(0.0, view_top, width, view_bottom));
    }

    match class {
        Class::FractionalGradient => {
            // Same fractional endpoints as the renderer-translation fixture,
            // repeated down the document so every scroll position sees one.
            for top in [0.0f64, 160.0, 320.0] {
                let start = Point::new(69.369_527_200_674_26 * s, (top - 21.156_532_363_366_48) * s);
                let end = Point::new(130.630_472_799_325_73 * s, (top + 147.156_532_363_366_47) * s);
                gradient_fill(
                    ctx,
                    Rect::new(0.0, top * s, 194.0 * s, (top + 120.0) * s),
                    start,
                    end,
                );
            }
        }
        Class::Glyphs => {
            let Some(font) = font else { return };
            for (i, top) in [16.0f64, 94.0, 172.0, 250.0].iter().enumerate() {
                let size = (16.0 * s) as f32;
                let x = 12.0 * s + (i as f64) * 3.0 + 0.31;
                let y = (top + 18.0) * s + 0.37;
                glyphs(ctx, resources, font, size, x, y, &[36, 37, 38, 39, 40, 41, 42, 43]);
            }
        }
        Class::RasterImage => {
            let image = Arc::new(pattern_pixmap());
            for (i, top) in [30.0f64, 108.0, 186.0, 264.0].iter().enumerate() {
                let x = 18.0 * s + (i as f64) * 2.5 + 0.5;
                let y = (top + 8.0) * s + 0.25;
                ctx.set_paint(Image {
                    image: ImageSource::Pixmap(image.clone()),
                    sampler: ImageSampler {
                        x_extend: Extend::Pad,
                        y_extend: Extend::Pad,
                        quality: ImageQuality::Medium,
                        alpha: 1.0,
                    },
                });
                ctx.fill_rect(&Rect::new(x, y, x + 24.0 * s, y + 24.0 * s));
            }
        }
        Class::Blur => {
            ctx.set_paint(Color::from_rgba8(0, 0, 0, 140));
            ctx.fill_blurred_rounded_rect(
                &Rect::new(18.0 * s, 44.0 * s, width - 18.0 * s, 152.0 * s),
                9.0 * s as f32,
                18.0 * s as f32,
                false,
            );
            ctx.fill_blurred_rounded_rect(
                &Rect::new(24.0 * s, 196.0 * s, width - 24.0 * s, 300.0 * s),
                5.0 * s as f32,
                9.0 * s as f32,
                false,
            );
        }
        Class::BoxShadow => {
            for (i, top) in [34.0f64, 132.0, 230.0].iter().enumerate() {
                let inset = 12.0 * s + (i as f64) * 2.0;
                ctx.set_paint(Color::from_rgba8(0, 0, 0, 90));
                ctx.fill_blurred_rounded_rect(
                    &Rect::new(inset, (top + 8.0) * s, width - inset, (top + 70.0) * s),
                    7.0 * s as f32,
                    12.0 * s as f32,
                    false,
                );
            }
        }
        Class::FilterLayer => {
            let filter = Filter::from_primitive(FilterPrimitive::GaussianBlur {
                std_deviation: 4.0 * s as f32 + 0.3,
                edge_mode: EdgeMode::Duplicate,
            });
            ctx.push_filter_layer(filter);
            gradient_fill(
                ctx,
                Rect::new(20.0 * s, 40.0 * s, width - 20.0 * s, 150.0 * s),
                Point::new(20.0 * s, 40.0 * s + 0.31),
                Point::new(width - 20.0 * s, 150.0 * s - 0.47),
            );
            ctx.pop_layer();
            ctx.set_paint(Color::from_rgba8(0x20, 0x60, 0xa0, 190));
            ctx.fill_rect(&Rect::new(
                26.0 * s,
                190.0 * s,
                width - 26.0 * s,
                286.0 * s,
            ));
        }
        Class::Clipping => {
            ctx.push_clip_rect(&Rect::new(
                14.0 * s + 0.5,
                36.0 * s - 0.25,
                width - 16.0 * s,
                150.0 * s,
            ));
            for i in 0..14 {
                let x = 10.0 * s + (i as f64) * 13.0 * s + 0.37;
                ctx.set_paint(Color::from_rgb8(0x20, 0x40, (i * 13) as u8));
                ctx.fill_rect(&Rect::new(x, 20.0 * s, x + 9.0 * s, doc_bottom - 20.0 * s));
            }
            ctx.pop_clip();
            ctx.push_clip_rect(&Rect::new(
                20.0 * s,
                190.0 * s + 0.5,
                width - 20.0 * s,
                300.0 * s,
            ));
            gradient_fill(
                ctx,
                Rect::new(0.0, 180.0 * s, width, doc_bottom),
                Point::new(0.0, 181.0 * s + 0.19),
                Point::new(width, doc_bottom - 0.41),
            );
            ctx.pop_clip();
        }
        Class::RootBackgroundDoc => {
            gradient_fill(
                ctx,
                Rect::new(0.0, 0.0, width, doc_bottom),
                Point::new(6.0 + 0.31, 11.0 - 0.17),
                Point::new(width - 3.0 - 0.42, doc_bottom + 0.29),
            );
        }
        Class::RootBackgroundSolid => {
            ctx.set_paint(Color::from_rgb8(0x30, 0x80, 0xc0));
            ctx.fill_rect(&Rect::new(0.0, view_top, width, view_bottom));
        }
        Class::RootBackgroundViewport => {
            // Viewport-attached: the gradient's geometry tracks the viewport,
            // not the document.
            gradient_fill(
                ctx,
                Rect::new(0.0, view_top, width, view_bottom),
                Point::new(0.0, view_top + 0.37),
                Point::new(width, view_bottom - 0.41),
            );
        }
    }
}

fn gradient_fill(ctx: &mut RenderContext, rect: Rect, start: Point, end: Point) {
    let gradient = Gradient::new_linear(start, end).with_stops([
        (0.0f32, Color::from_rgb8(0x10, 0x20, 0x30)),
        (0.45, Color::from_rgb8(0x30, 0x60, 0xa0)),
        (1.0, Color::from_rgb8(0xe0, 0xb0, 0x40)),
    ]);
    ctx.set_paint(gradient);
    ctx.fill_rect(&rect);
}

fn glyphs(
    ctx: &mut RenderContext,
    resources: &mut Resources,
    font: &FontData,
    size: f32,
    x: f64,
    y: f64,
    ids: &[u32],
) {
    let base = *ctx.transform();
    ctx.set_transform(base * Affine::translate((x, y)));
    let mut offset = 0.0f32;
    let glyph_list: Vec<Glyph> = ids
        .iter()
        .map(|&id| {
            let glyph = Glyph {
                id,
                x: offset,
                y: 0.0,
            };
            offset += size * 0.82;
            glyph
        })
        .collect();
    let _ = ctx
        .glyph_run(resources, font)
        .font_size(size)
        .fill_glyphs(glyph_list.into_iter());
    ctx.set_transform(base);
}

fn pattern_pixmap() -> Pixmap {
    let mut pixmap = Pixmap::new(24, 24);
    let data = pixmap.data_as_u8_slice_mut();
    for y in 0..24usize {
        for x in 0..24usize {
            let i = (y * 24 + x) * 4;
            data[i] = (x * 11) as u8;
            data[i + 1] = (y * 9) as u8;
            data[i + 2] = ((x + y) * 7) as u8;
            data[i + 3] = 255;
        }
    }
    pixmap.set_may_have_transparency(false);
    pixmap
}

fn font_data() -> Option<FontData> {
    static FONT: OnceLock<Option<FontData>> = OnceLock::new();
    FONT.get_or_init(|| {
        const CANDIDATES: [&str; 4] = [
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
            "/System/Library/Fonts/SFNS.ttf",
        ];
        CANDIDATES.iter().find_map(|path| {
            let bytes = std::fs::read(path).ok()?;
            Some(FontData::new(Blob::from(bytes), 0))
        })
    })
    .clone()
}

/// Compare rows that show the same physical document row in two frames.
fn compare_doc_rows(a: &Pixmap, a_scroll: i32, b: &Pixmap, b_scroll: i32, _scale: f64) -> Drift {
    let row_len = usize::from(WIDTH) * 4;
    let a_top = a_scroll;
    let a_bottom = a_scroll + i32::from(HEIGHT);
    let b_top = b_scroll;
    let b_bottom = b_scroll + i32::from(HEIGHT);
    let lo = a_top.max(b_top);
    let hi = a_bottom.min(b_bottom);
    let mut drift = Drift {
        rows_compared: 0,
        differing_pixels: 0,
        max_delta: 0,
    };
    for doc_row in lo..hi {
        let a_row = (doc_row - a_top) as usize * row_len;
        let b_row = (doc_row - b_top) as usize * row_len;
        for x in 0..usize::from(WIDTH) {
            let ai = a_row + x * 4;
            let bi = b_row + x * 4;
            let left = &a.data_as_u8_slice()[ai..ai + 4];
            let right = &b.data_as_u8_slice()[bi..bi + 4];
            drift.rows_compared += 1;
            if left != right {
                drift.differing_pixels += 1;
                drift.max_delta = drift.max_delta.max(
                    left.iter()
                        .zip(right)
                        .map(|(l, r)| l.abs_diff(*r))
                        .max()
                        .unwrap_or(0),
                );
            }
        }
    }
    drift
}

fn compare_targets(a: &Pixmap, b: &Pixmap) -> Drift {
    let row_len = usize::from(WIDTH) * 4;
    let mut drift = Drift {
        rows_compared: 0,
        differing_pixels: 0,
        max_delta: 0,
    };
    for y in 0..usize::from(HEIGHT) {
        for x in 0..usize::from(WIDTH) {
            let ai = y * row_len + x * 4;
            let bi = y * row_len + x * 4;
            let left = &a.data_as_u8_slice()[ai..ai + 4];
            let right = &b.data_as_u8_slice()[bi..bi + 4];
            drift.rows_compared += 1;
            if left != right {
                drift.differing_pixels += 1;
                drift.max_delta = drift.max_delta.max(
                    left.iter()
                        .zip(right)
                        .map(|(l, r)| l.abs_diff(*r))
                        .max()
                        .unwrap_or(0),
                );
            }
        }
    }
    drift
}

fn median_render_us(
    mode: Mode,
    class: Class,
    scale: f64,
    scroll: i32,
    height: u16,
    font: Option<&FontData>,
) -> f64 {
    let mut samples = Vec::with_capacity(TIMING_ITERATIONS);
    for _ in 0..TIMING_ITERATIONS {
        let start = Instant::now();
        let _ = render_frame(mode, class, scale, scroll, height, font);
        samples.push(start.elapsed().as_secs_f64() * 1_000_000.0);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    samples[samples.len() / 2]
}

fn median_tall_doc_us(doc_phys: u16) -> f64 {
    // Measure the cost of the document-height scene bound itself: a single
    // viewport-sized gradient is recorded and rasterized while the context's
    // scene height is `doc_phys`.
    let mut samples = Vec::with_capacity(TIMING_ITERATIONS);
    for _ in 0..TIMING_ITERATIONS {
        let start = Instant::now();
        let mut ctx = RenderContext::new_with(
            WIDTH,
            doc_phys,
            RenderSettings {
                num_threads: 0,
                ..RenderSettings::default()
            },
        );
        let mut resources = Resources::new();
        ctx.push_clip_rect(&Rect::new(0.0, 0.0, f64::from(WIDTH), f64::from(HEIGHT)));
        gradient_fill(
            &mut ctx,
            Rect::new(0.0, 0.0, f64::from(WIDTH), f64::from(HEIGHT)),
            Point::new(0.0, 0.37),
            Point::new(f64::from(WIDTH), f64::from(HEIGHT) - 0.41),
        );
        ctx.pop_clip();
        let mut target = Pixmap::new(WIDTH, HEIGHT);
        ctx.render_with(
            target.as_mut(),
            &mut resources,
            RasterizerSettings {
                offset: (0, 0),
                ..RasterizerSettings::default()
            },
        );
        samples.push(start.elapsed().as_secs_f64() * 1_000_000.0);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    samples[samples.len() / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn required_classes() -> impl Iterator<Item = Class> {
        Class::ALL.into_iter().filter(|class| class.required())
    }

    #[test]
    fn canonical_same_document_row_parity_is_exact() {
        let font = font_data();
        for &scale in &SCALES {
            for class in required_classes() {
                if class == Class::Glyphs && font.is_none() {
                    continue;
                }
                for &a in &SCROLLS_PHYS {
                    for &b in &SCROLLS_PHYS {
                        if a >= b {
                            continue;
                        }
                        let frame_a =
                            render_frame(Mode::Canonical, class, scale, a, HEIGHT, font.as_ref());
                        let frame_b =
                            render_frame(Mode::Canonical, class, scale, b, HEIGHT, font.as_ref());
                        let drift = compare_doc_rows(&frame_a, a, &frame_b, b, scale);
                        assert!(
                            drift.exact(),
                            "{} at {scale}x scroll {a}->{b}: {} differing pixels, max delta {}",
                            class.name(),
                            drift.differing_pixels,
                            drift.max_delta
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn canonical_strip_matches_fresh_frame() {
        let font = font_data();
        for &scale in &SCALES {
            for &shift in &[13i32, 37, 48] {
                let fresh = render_frame(
                    Mode::Canonical,
                    Class::FractionalGradient,
                    scale,
                    200 + shift,
                    HEIGHT,
                    font.as_ref(),
                );
                let strip_top = HEIGHT as i32 - shift;
                let strip = render_frame(
                    Mode::Canonical,
                    Class::FractionalGradient,
                    scale,
                    200 + shift + strip_top,
                    shift as u16,
                    font.as_ref(),
                );
                let row_len = usize::from(WIDTH) * 4;
                for y in 0..shift as usize {
                    let strip_row = y * row_len;
                    let fresh_row = (strip_top as usize + y) * row_len;
                    assert_eq!(
                        &strip.data_as_u8_slice()[strip_row..strip_row + row_len],
                        &fresh.data_as_u8_slice()[fresh_row..fresh_row + row_len],
                        "strip row {y} at {scale}x shift {shift}"
                    );
                }
            }
        }
    }

    #[test]
    fn viewport_attached_background_is_not_document_row_invariant() {
        // Accounting test for the architectural exclusion: a non-solid
        // viewport-attached root background is a function of the target row,
        // not the document row, so row-shifting cannot reproduce it.
        let font = font_data();
        let a = render_frame(Mode::Canonical, Class::RootBackgroundViewport, 2.0, 0, HEIGHT, font.as_ref());
        let b = render_frame(Mode::Canonical, Class::RootBackgroundViewport, 2.0, 37, HEIGHT, font.as_ref());
        let drift = compare_doc_rows(&a, 0, &b, 37, 2.0);
        assert!(
            !drift.exact(),
            "expected the viewport-attached background to fail document-row parity"
        );
    }

    #[test]
    fn legacy_fractional_gradient_drift_is_bounded_by_one_level() {
        let font = font_data();
        let a = render_frame(Mode::Legacy, Class::FractionalGradient, 1.0, 0, HEIGHT, font.as_ref());
        let b = render_frame(Mode::Legacy, Class::FractionalGradient, 1.0, 37, HEIGHT, font.as_ref());
        let drift = compare_doc_rows(&a, 0, &b, 37, 1.0);
        assert!(
            drift.max_delta <= 1,
            "legacy gradient drift exceeded one level: {}",
            drift.max_delta
        );
    }
}
