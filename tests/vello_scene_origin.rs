//! Focused evidence for the opt-in signed scene-origin transport
//! (`glisk-2hp.19.11`).
//!
//! These tests exercise the vendored `vello_cpu` and `anyrender_vello_cpu`
//! APIs only. They do not route Glisk's pager, viewport, or canonical frames
//! through the new path.

use anyrender::PaintScene;
use anyrender_vello_cpu::{SceneCropError, VelloCpuScenePainter};
use vello_cpu::kurbo::{Affine, Circle, Rect, Shape};
use vello_cpu::peniko::{Color, Fill, Gradient};
use vello_cpu::{Pixmap, RasterizeError, RasterizerSettings, RenderContext, Resources};

const TARGET_WIDTH: u16 = 48;
const TARGET_HEIGHT: u16 = 24;

fn scene_size(scale: f64) -> (u16, u16) {
    ((48.0 * scale).round() as u16, (96.0 * scale).round() as u16)
}

fn draw_scene(context: &mut RenderContext, width: u16, height: u16, scale: f64) {
    let width = f64::from(width);
    let height = f64::from(height);

    // Fractional gradient endpoints exercise the same sampling path as a scaled
    // CSS gradient.
    let gradient = Gradient::new_linear(
        vello_cpu::kurbo::Point::new(0.3 * scale, 0.7 * scale),
        vello_cpu::kurbo::Point::new(width * 0.73, height * 0.91),
    )
    .with_stops([
        (0.0f32, Color::from_rgb8(0x10, 0x20, 0x30)),
        (0.37, Color::from_rgb8(0x30, 0x60, 0xa0)),
        (0.71, Color::from_rgb8(0xc0, 0x70, 0x20)),
        (1.0, Color::from_rgb8(0xe0, 0xb0, 0x40)),
    ]);
    context.set_paint(gradient);
    context.fill_rect(&Rect::new(0.0, 0.0, width, height));

    // Fractional solid geometry at three different physical scales.
    for index in 0..10 {
        let x = (index as f64 * 4.3 + 0.25) * scale;
        let y = (index as f64 * 9.1 + 0.5) * scale;
        context.set_paint(Color::from_rgba8(
            20 + index * 17,
            200 - index * 13,
            90 + index * 7,
            255,
        ));
        context.fill_rect(&Rect::new(x, y, x + 11.5 * scale, y + 3.25 * scale));

        context.set_paint(Color::from_rgba8(240, 240, 240, 255));
        context
            .fill_path(&Circle::new((x + 5.5 * scale, y + 1.75 * scale), 1.9 * scale).to_path(0.1));
    }
}

fn build_context(scale: f64) -> (RenderContext, u16, u16) {
    let (width, height) = scene_size(scale);
    let mut context = RenderContext::new(width, height);
    draw_scene(&mut context, width, height, scale);
    (context, width, height)
}

fn render_full(context: &RenderContext, width: u16, height: u16) -> Pixmap {
    let mut pixmap = Pixmap::new(width, height);
    context.render(pixmap.as_mut(), &mut Resources::new());
    pixmap
}

fn render_crop(context: &RenderContext, origin: (i32, i32)) -> Result<Pixmap, RasterizeError> {
    let mut pixmap = Pixmap::new(TARGET_WIDTH, TARGET_HEIGHT);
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

fn row_bytes(pixmap: &Pixmap, row: u16, width: u16) -> &[u8] {
    let stride = usize::from(pixmap.width()) * 4;
    let start = usize::from(row) * stride;
    &pixmap.data_as_u8_slice()[start..start + usize::from(width) * 4]
}

fn assert_crop_matches_oracle(oracle: &Pixmap, crop: &Pixmap, origin_y: i32, scene_height: u16) {
    assert_eq!((crop.width(), crop.height()), (TARGET_WIDTH, TARGET_HEIGHT));

    for target_row in 0..TARGET_HEIGHT {
        let scene_row = i64::from(target_row) + i64::from(origin_y);
        let target = row_bytes(crop, target_row, TARGET_WIDTH);
        if (0..i64::from(scene_height)).contains(&scene_row) {
            let expect = row_bytes(oracle, scene_row as u16, TARGET_WIDTH);
            assert_eq!(
                target, expect,
                "origin {origin_y}: target row {target_row} must equal scene row {scene_row}"
            );
        } else {
            assert!(
                target.iter().all(|byte| *byte == 0),
                "origin {origin_y}: target row {target_row} outside the scene must stay clear"
            );
        }
    }
}

#[test]
fn sub_tile_origins_keep_target_rows_fixed_at_every_scale() {
    for scale in [1.0, 1.5, 2.0] {
        let (context, _, scene_height) = build_context(scale);
        let oracle = render_full(&context, scene_size(scale).0, scene_size(scale).1);

        for origin_y in [0, 1, 2, 3, 4, 5, 7, -1, -2, -3, -4, -7, 13, -37] {
            let crop = render_crop(&context, (0, origin_y))
                .unwrap_or_else(|error| panic!("{scale}x origin {origin_y}: {error}"));
            assert_crop_matches_oracle(&oracle, &crop, origin_y, scene_height);
        }
    }
}

#[test]
fn same_document_row_is_identical_across_origins() {
    for scale in [1.0, 1.5, 2.0] {
        let (context, _, scene_height) = build_context(scale);
        let origins = [0, 1, 3, 4, 5, -1, -3, -7, 13];

        for left in origins {
            let left_crop = render_crop(&context, (0, left)).unwrap();
            for right in origins {
                let right_crop = render_crop(&context, (0, right)).unwrap();
                for left_row in 0..TARGET_HEIGHT {
                    let scene_row = i64::from(left_row) + i64::from(left);
                    if !(0..i64::from(scene_height)).contains(&scene_row) {
                        continue;
                    }
                    let right_row = scene_row - i64::from(right);
                    if !(0..i64::from(TARGET_HEIGHT)).contains(&right_row) {
                        continue;
                    }
                    assert_eq!(
                        row_bytes(&left_crop, left_row, TARGET_WIDTH),
                        row_bytes(&right_crop, right_row as u16, TARGET_WIDTH),
                        "{scale}x: scene row {scene_row} changed between origins {left} and {right}"
                    );
                }
            }
        }
    }
}

#[test]
fn sub_tile_origin_edges_and_fully_outside_targets_are_clear() {
    let (context, _, scene_height) = build_context(1.5);
    let oracle = render_full(&context, scene_size(1.5).0, scene_size(1.5).1);

    // Partially visible edges.
    for origin_y in [
        i32::from(scene_height) - 1,
        i32::from(scene_height),
        -i32::from(TARGET_HEIGHT),
        -i32::from(TARGET_HEIGHT) - 1,
    ] {
        let crop = render_crop(&context, (0, origin_y)).unwrap();
        assert_crop_matches_oracle(&oracle, &crop, origin_y, scene_height);
    }
}

#[test]
fn signed_origin_overflow_and_horizontal_crop_are_rejected() {
    let context = RenderContext::new(8, 8);
    let mut pixmap = Pixmap::new(8, 8);

    let overflow = context
        .try_render_with(
            pixmap.as_mut(),
            &mut Resources::new(),
            RasterizerSettings {
                scene_origin: (0, i32::MIN),
                ..RasterizerSettings::default()
            },
        )
        .unwrap_err();
    assert_eq!(overflow, RasterizeError::SceneOriginOverflow);

    let horizontal = context
        .try_render_with(
            pixmap.as_mut(),
            &mut Resources::new(),
            RasterizerSettings {
                scene_origin: (i32::MAX, 0),
                ..RasterizerSettings::default()
            },
        )
        .unwrap_err();
    assert_eq!(horizontal, RasterizeError::UnsupportedHorizontalSceneOrigin);
}

#[test]
fn default_render_is_byte_identical_after_the_patch() {
    for scale in [1.0, 1.5, 2.0] {
        let (context, width, height) = build_context(scale);
        let legacy = render_full(&context, width, height);

        let mut explicit = Pixmap::new(width, height);
        context
            .try_render_with(
                explicit.as_mut(),
                &mut Resources::new(),
                RasterizerSettings::default(),
            )
            .unwrap();

        assert_eq!(
            legacy.data_as_u8_slice(),
            explicit.data_as_u8_slice(),
            "{scale}x default render changed"
        );
    }
}

fn paint_anyrender(painter: &mut VelloCpuScenePainter, width: u16, height: u16, scale: f64) {
    let width = f64::from(width);
    let height = f64::from(height);

    for index in 0..8 {
        let x = (index as f64 * 5.3 + 0.25) * scale;
        let y = (index as f64 * 8.7 + 0.5) * scale;
        painter.fill(
            Fill::NonZero,
            Affine::translate((x, y)),
            Color::from_rgba8(30 + index * 20, 180 - index * 11, 80 + index * 9, 255),
            None,
            &Rect::new(0.0, 0.0, 13.5 * scale, 2.75 * scale),
        );
    }
    painter.fill(
        Fill::NonZero,
        Affine::IDENTITY,
        Color::from_rgba8(220, 220, 220, 120),
        None,
        &Rect::new(0.0, height * 0.5, width, height * 0.75),
    );
}

#[test]
fn anyrender_finish_default_output_is_unchanged() {
    let (width, height) = scene_size(1.5);

    let mut legacy = VelloCpuScenePainter::new(width, height);
    paint_anyrender(&mut legacy, width, height, 1.5);
    let legacy = legacy.finish();

    let mut sized = VelloCpuScenePainter::with_scene_size(width, height, width, height).unwrap();
    paint_anyrender(&mut sized, width, height, 1.5);
    let sized = sized.finish();

    assert_eq!(
        legacy.data_as_u8_slice(),
        sized.data_as_u8_slice(),
        "finish() must ignore the opt-in target size"
    );
}

#[test]
fn anyrender_signed_origin_maps_target_rows_and_bounds_the_target() {
    for scale in [1.0, 1.5, 2.0] {
        let (width, height) = scene_size(scale);

        let mut oracle_painter = VelloCpuScenePainter::new(width, height);
        paint_anyrender(&mut oracle_painter, width, height, scale);
        let oracle = oracle_painter.finish();

        for origin_y in [0, 1, 3, 4, 5, -1, -3, -7, 13] {
            let mut painter =
                VelloCpuScenePainter::with_scene_size(width, height, TARGET_WIDTH, TARGET_HEIGHT)
                    .unwrap();
            assert_eq!(painter.scene_size(), (width, height));
            assert_eq!(painter.target_size(), (TARGET_WIDTH, TARGET_HEIGHT));
            paint_anyrender(&mut painter, width, height, scale);

            let crop = painter.finish_with_scene_origin((0, origin_y)).unwrap();
            assert_eq!(
                crop.data_as_u8_slice().len(),
                usize::from(TARGET_WIDTH) * usize::from(TARGET_HEIGHT) * 4
            );
            assert_crop_matches_oracle(&oracle, &crop, origin_y, height);
        }
    }
}

#[test]
fn anyrender_rejects_empty_sizes_and_bad_origins() {
    assert_eq!(
        VelloCpuScenePainter::with_scene_size(0, 10, 10, 10)
            .err()
            .expect("empty scene must be rejected"),
        SceneCropError::EmptyScene
    );
    assert_eq!(
        VelloCpuScenePainter::with_scene_size(10, 10, 0, 10)
            .err()
            .expect("empty target must be rejected"),
        SceneCropError::EmptyTarget
    );

    let painter = VelloCpuScenePainter::with_scene_size(10, 10, 4, 4).unwrap();
    let error = painter
        .finish_with_scene_origin((0, i32::MIN))
        .err()
        .expect("out-of-range origin must be rejected");
    assert_eq!(
        error,
        SceneCropError::Origin(RasterizeError::SceneOriginOverflow)
    );
}

#[test]
fn scene_row_state_bound_is_one_entry_per_tile() {
    // The helper is the only extra scene-height-dependent allocation in the
    // transport. A bounded viewport target does not appear in this bound.
    let first = vello_cpu::estimated_scene_row_state_bytes(4);
    assert!(first > 0);
    assert_eq!(
        vello_cpu::estimated_scene_row_state_bytes(3),
        vello_cpu::estimated_scene_row_state_bytes(1)
    );
    assert_eq!(vello_cpu::estimated_scene_row_state_bytes(8), first * 2);
}
