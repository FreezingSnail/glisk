//! Focused font/glyph evidence for canonical scene origins
//! (`glisk-2hp.19.13`).
//!
//! Two properties are covered:
//!
//! 1. The opt-in signed scene origin crops one recorded scene without moving
//!    paint sampling, so the same scene rows stay byte-identical in the crop at
//!    positive, negative, tile-aligned, and sub-tile origins at 1x/1.5x/2x.
//! 2. The default `render()` path and `render_with(RasterizerSettings::
//!    default())` stay byte-identical.
//!
//! These tests also record the blocked part of `glisk-2hp.19.13`: hinted glyph
//! outlines and fractional paths rendered by the default (non-atlas) path are
//! not integer-translation invariant. The coverage of one sparse sample can
//! move by one 8-bit level when the *same* document content is painted at a
//! different absolute scene coordinate, so retained default-path rows cannot be
//! reused exactly across scroll positions. The atlas-cached glyph path is
//! translation-exact, but switching the default path to it would change default
//! output. See `docs/evidence/glyph-scene-origin.md` for the source-level
//! analysis and the measurements that leave the bead open.

use anyrender::recording::{GlyphRunCommand, RenderCommand, Scene};
use blitz_dom::DocumentConfig;
use blitz_html::HtmlDocument;
use blitz_traits::shell::{ColorScheme, Viewport as BlitzViewport};
use vello_cpu::kurbo::{Affine, Circle, Shape};
use vello_cpu::peniko::{Color, FontData};
use vello_cpu::{Glyph, Pixmap, RasterizeError, RasterizerSettings, RenderContext, Resources};

const SCENE_WIDTH: u16 = 240;
const SCENE_HEIGHT: u16 = 200;

const CROP_HEIGHT: f64 = 64.0;

fn system_font() -> Option<FontData> {
    use std::sync::OnceLock;
    static FONT: OnceLock<Option<FontData>> = OnceLock::new();
    FONT.get_or_init(|| {
        const CANDIDATES: [&str; 7] = [
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
            "/System/Library/Fonts/SFNS.ttf",
            "/System/Library/Fonts/Menlo.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        ];
        CANDIDATES.iter().find_map(|path| {
            let bytes = std::fs::read(path).ok()?;
            Some(FontData::new(vello_cpu::peniko::Blob::from(bytes), 0))
        })
    })
    .clone()
}

/// Record a tiny real Blitz scene so the glyph probes use the same monospace
/// font resolution as the pager, including its fractional glyph positions.
fn blitz_monospace_runs() -> Vec<GlyphRunCommand> {
    let mut html = String::from(
        "<!doctype html><html><head><style>\
         html, body { margin: 0; padding: 0; background: #ffffff; color: #101010; }\
         body { font: 16px monospace; }\
         p, h1, h2 { margin: 0 0 8px 0; }\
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
    let html = html.as_str();
    let config = DocumentConfig {
        viewport: Some(BlitzViewport::new(220, 140, 1.0, ColorScheme::Dark)),
        ..Default::default()
    };
    let mut document = HtmlDocument::from_html(html, config).into_inner();
    document.resolve(0.0);
    let mut scene = Scene::new();
    blitz_paint::paint_scene(&mut scene, &mut document, 1.0, 220, 140, 0, 0);
    scene
        .commands
        .into_iter()
        .filter_map(|command| match command {
            RenderCommand::GlyphRun(run) => Some(run),
            _ => None,
        })
        .collect()
}

fn render_full(context: &RenderContext, width: u16, height: u16) -> Pixmap {
    let mut pixmap = Pixmap::new(width, height);
    context.render(pixmap.as_mut(), &mut Resources::new());
    pixmap
}

fn render_default_settings(context: &RenderContext, width: u16, height: u16) -> Pixmap {
    let mut pixmap = Pixmap::new(width, height);
    context.render_with(
        pixmap.as_mut(),
        &mut Resources::new(),
        RasterizerSettings::default(),
    );
    pixmap
}

fn render_crop(
    context: &RenderContext,
    width: u16,
    height: u16,
    origin: (i32, i32),
) -> Result<Pixmap, RasterizeError> {
    let mut pixmap = Pixmap::new(width, height);
    context.try_render_with(
        pixmap.as_mut(),
        &mut Resources::new(),
        RasterizerSettings {
            scene_origin: origin,
            ..RasterizerSettings::default()
        },
    )?;
    Ok(pixmap)
}

fn draw_glyph_scene(context: &mut RenderContext, font: &FontData, scale: f64, size: f32) {
    context.set_paint(Color::from_rgb8(0x10, 0x10, 0x10));
    let mut resources = Resources::new();
    for (row, y) in [12.0f64, 52.0, 96.0, 140.0].into_iter().enumerate() {
        let glyphs: Vec<Glyph> = (0..12u32)
            .map(|index| Glyph {
                id: 36 + (index * 7 + row as u32 * 3) % 54,
                x: index as f32 * 11.7 + 0.375,
                y: 0.0,
            })
            .collect();
        context.set_transform(Affine::translate((3.25 * scale, y * scale)));
        let _ = context
            .glyph_run(&mut resources, font)
            .font_size(size)
            .hint(true)
            .fill_glyphs(glyphs.into_iter());
    }
}

fn scene_size(scale: f64) -> (u16, u16) {
    (
        (f64::from(SCENE_WIDTH) * scale).round() as u16,
        (f64::from(SCENE_HEIGHT) * scale).round() as u16,
    )
}

fn row_bytes(pixmap: &Pixmap, row: u16, width: u16) -> &[u8] {
    let stride = usize::from(pixmap.width()) * 4;
    let start = usize::from(row) * stride;
    &pixmap.data_as_u8_slice()[start..start + usize::from(width) * 4]
}

fn assert_crop_matches_oracle(oracle: &Pixmap, crop: &Pixmap, scene_height: u16, origin_y: i32) {
    let width = crop.width();
    for target_row in 0..crop.height() {
        let scene_row = i64::from(target_row) + i64::from(origin_y);
        let target = row_bytes(crop, target_row, width);
        if (0..i64::from(scene_height)).contains(&scene_row) {
            let expect = row_bytes(oracle, scene_row as u16, width);
            assert_eq!(
                target, expect,
                "origin {origin_y}: crop row {target_row} must equal scene row {scene_row}"
            );
        } else {
            assert!(
                target.iter().all(|byte| *byte == 0),
                "origin {origin_y}: crop row {target_row} outside the scene must stay clear"
            );
        }
    }
}

#[test]
fn same_scene_glyph_rows_are_exact_across_scene_origins() {
    let Some(font) = system_font() else {
        eprintln!("no usable system font; skipping scene-origin glyph parity");
        return;
    };

    for scale in [1.0, 1.5, 2.0] {
        let (width, height) = scene_size(scale);
        let size = (16.0 * scale) as f32;
        let mut context = RenderContext::new(width, height);
        draw_glyph_scene(&mut context, &font, scale, size);
        let oracle = render_full(&context, width, height);

        let target_height = (CROP_HEIGHT * scale).round() as u16;
        let min_origin = -i32::from(target_height);
        let max_origin = i32::from(height) - i32::from(target_height);
        // Tile-aligned and sub-tile origins, above and below zero.
        let origins = [0, 4, 8, 16, -4, -8, -16, 1, 2, 3, 5, 7, 13, -1, -3, -5, -13];
        for origin_y in origins {
            if origin_y < min_origin || origin_y > max_origin {
                continue;
            }
            let crop = render_crop(&context, width, target_height, (0, origin_y))
                .unwrap_or_else(|error| panic!("{scale}x origin {origin_y}: {error}"));
            assert_crop_matches_oracle(&oracle, &crop, height, origin_y);
        }
    }
}

#[test]
fn default_render_matches_render_with_default_settings() {
    let Some(font) = system_font() else {
        eprintln!("no usable system font; skipping default render parity");
        return;
    };

    for scale in [1.0, 1.5, 2.0] {
        let (width, height) = scene_size(scale);
        let mut context = RenderContext::new(width, height);
        draw_glyph_scene(&mut context, &font, scale, (16.0 * scale) as f32);
        let default_render = render_full(&context, width, height);
        let default_settings = render_default_settings(&context, width, height);
        assert_eq!(
            default_render.data_as_u8_slice(),
            default_settings.data_as_u8_slice(),
            "{scale}x: render() must stay byte-identical to default settings"
        );
    }
}

/// Number of differing channels between overlapping rows of two equally sized
/// frames whose scene translation differs by `delta_y`.
fn shifted_channel_diff(before: &Pixmap, after: &Pixmap, delta_y: u16) -> (usize, usize) {
    let row_len = usize::from(before.width()) * 4;
    let shift = usize::from(delta_y);
    let rows = usize::from(before.height()) - shift;
    let mut differing = 0;
    for y in 0..rows {
        let a = row_bytes(before, (y + shift) as u16, before.width());
        let b = row_bytes(after, y as u16, before.width());
        for x in 0..row_len {
            if a[x] != b[x] {
                differing += 1;
            }
        }
    }
    (differing, rows * row_len)
}

fn render_glyph_run(
    font: &FontData,
    run: &GlyphRunCommand,
    delta_y: f64,
    atlas_cache: bool,
) -> Pixmap {
    let mut context = RenderContext::new(220, 140);
    context.set_transform(run.transform * Affine::translate((0.0, delta_y)));
    context.set_paint(Color::BLACK);
    let mut resources = Resources::new();
    let glyphs = run
        .glyphs
        .iter()
        .map(|glyph| Glyph {
            id: glyph.id,
            x: glyph.x,
            y: glyph.y,
        })
        .collect::<Vec<_>>();
    let _ = context
        .glyph_run(&mut resources, font)
        .font_size(run.font_size)
        .hint(run.hint)
        .atlas_cache(atlas_cache)
        .fill_glyphs(glyphs.into_iter());
    let mut pixmap = Pixmap::new(220, 140);
    context.render(pixmap.as_mut(), &mut resources);
    pixmap
}

#[test]
fn documented_limitation_hinted_glyphs_drift_without_the_atlas() {
    let runs = blitz_monospace_runs();
    if runs.is_empty() {
        eprintln!("no Blitz monospace run; skipping glyph drift evidence");
        return;
    }

    // The link line is the interesting run in the recorded fixture; fall back
    // to every run if the layout changes.
    let interesting: Vec<usize> = runs
        .iter()
        .enumerate()
        .filter(|(_, run)| run.transform.translation().y == 72.0)
        .map(|(index, _)| index)
        .collect();
    let interesting = if interesting.is_empty() {
        (0..runs.len()).collect()
    } else {
        interesting
    };

    let mut direct_drifts = Vec::new();
    for index in interesting {
        let run = &runs[index];
        let font = run.font_data.clone();
        eprintln!("run {index} transform y {}", run.transform.translation().y);
        let direct_before = render_glyph_run(&font, run, 0.0, false);
        let cached_before = render_glyph_run(&font, run, 0.0, true);
        for delta in [4u16, 8, 12, 16, 20, 24, 40, 80] {
            let before = &direct_before;
            let after = render_glyph_run(&font, run, -f64::from(delta), false);
            let (differing, compared) = shifted_channel_diff(before, &after, delta);
            if differing != 0 {
                direct_drifts.push((index, delta, differing));
                let worst = worst_channel_delta(before, &after, delta);
                assert!(
                    worst <= 1,
                    "run {index} delta {delta}: direct glyph drift larger than one level: {worst}"
                );
                assert!(
                    differing * 1000 < compared,
                    "run {index} delta {delta}: glyph drift too widespread: {differing} of {compared} channels"
                );
            }

            // The atlas path rasterises each glyph once at a stable slot phase
            // and samples it at integer positions, so it is translation-exact.
            let cached_after = render_glyph_run(&font, run, -f64::from(delta), true);
            let (cached_differing, _) = shifted_channel_diff(&cached_before, &cached_after, delta);
            assert_eq!(
                cached_differing, 0,
                "run {index} delta {delta}: atlas-cached glyph rows must be translation-exact"
            );
        }
    }
    eprintln!("direct hinted glyph drifts (run, delta px, channels): {direct_drifts:?}");
}

fn worst_channel_delta(before: &Pixmap, after: &Pixmap, delta_y: u16) -> u8 {
    let row_len = usize::from(before.width()) * 4;
    let shift = usize::from(delta_y);
    let rows = usize::from(before.height()) - shift;
    let mut worst = 0u8;
    for y in 0..rows {
        let a = row_bytes(before, (y + shift) as u16, before.width());
        let b = row_bytes(after, y as u16, before.width());
        for x in 0..row_len {
            worst = worst.max(a[x].abs_diff(b[x]));
        }
    }
    worst
}

#[test]
fn documented_limitation_fractional_paths_move_by_one_level() {
    // Path coverage itself, independent of glyphs, is not integer-translation
    // invariant: scene coordinates reach the fine rasteriser as f32, so one
    // antialiased sample can flip by one level when the same path is painted
    // at a different absolute coordinate. This is the source-level blocker for
    // exact retained-row glyph reuse; it is not specific to fonts.
    let render = |dy: f64, cx: f64, cy: f64, radius: f64| {
        let mut context = RenderContext::new(220, 140);
        context.set_transform(Affine::translate((0.0, dy)));
        context.set_paint(Color::BLACK);
        context.fill_path(&Circle::new((cx, cy), radius).to_path(0.05));
        render_full(&context, 220, 140)
    };
    for (cx, cy, radius) in [
        (113.3, 84.823, 9.19),
        (128.6, 84.166, 3.98),
        (61.25, 84.1, 6.3),
    ] {
        let before = render(0.0, cx, cy, radius);
        let after = render(-20.0, cx, cy, radius);
        let (differing, compared) = shifted_channel_diff(&before, &after, 20);
        let worst = worst_channel_delta(&before, &after, 20);
        assert!(
            worst <= 1,
            "circle ({cx}, {cy}, {radius}): path drift larger than one level: {worst}"
        );
        assert!(
            differing * 1000 < compared,
            "circle ({cx}, {cy}, {radius}): path drift too widespread: {differing} of {compared}"
        );
    }
}

#[test]
#[ignore = "blocked by glisk-2hp.19.13: default glyph coverage is not integer-translation invariant at f32 scene coordinates; see docs/evidence/glyph-scene-origin.md"]
fn default_glyph_rows_are_byte_identical_across_integer_scroll() {
    for (index, run) in blitz_monospace_runs().iter().enumerate() {
        let font = run.font_data.clone();
        for delta in [16u16, 20, 24, 40] {
            let before = render_glyph_run(&font, run, 0.0, false);
            let after = render_glyph_run(&font, run, -f64::from(delta), false);
            let (differing, _) = shifted_channel_diff(&before, &after, delta);
            assert_eq!(
                differing, 0,
                "run {index} delta {delta}: default glyph rows must be byte-identical"
            );
        }
    }
}
