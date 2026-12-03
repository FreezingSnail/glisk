//! Renderer-level evidence for integer-translation behavior.
//!
//! [`Viewport::paint_scroll_strip`] relies on identical document content
//! rasterizing to identical pixels when the framebuffer translation changes by
//! a whole number of physical pixels. These tests record what the current Vello
//! CPU backend guarantees for the primitives Glisk uses. They are diagnostics:
//! the ignored viewport tests in `tests/viewport.rs` remain the acceptance
//! oracles for `glisk-2hp.19.4`.

use vello_cpu::kurbo;
use vello_cpu::peniko::{Color, Gradient};
use vello_cpu::{Pixmap, RenderContext};

const WIDTH: u16 = 200;
const HEIGHT: u16 = 120;
const DELTA: u16 = 37;

/// Render one scene translated to `dy` in a frame-sized surface.
fn render(dy: i32, draw: impl FnOnce(&mut RenderContext)) -> Pixmap {
    let mut context = RenderContext::new(WIDTH, HEIGHT);
    context.set_transform(kurbo::Affine::translate((3.0, f64::from(dy))));
    draw(&mut context);
    let mut pixmap = Pixmap::new(WIDTH, HEIGHT);
    context.render(pixmap.as_mut(), &mut vello_cpu::Resources::new());
    pixmap
}

/// Compare row `y + DELTA` of the untranslated render with row `y` of the
/// render translated up by `DELTA`, returning channel-level differences.
fn row_drift(expect: &Pixmap, actual: &Pixmap) -> Vec<(u16, u16, [u8; 4], [u8; 4])> {
    let row_len = usize::from(WIDTH) * 4;
    let mut drift = Vec::new();
    for y in 0..(u32::from(HEIGHT) - u32::from(DELTA)) {
        let expected_row = (y as usize + usize::from(DELTA)) * row_len;
        let observed_row = y as usize * row_len;
        for x in 0..WIDTH {
            let e = expected_row + usize::from(x) * 4;
            let o = observed_row + usize::from(x) * 4;
            let before: [u8; 4] = expect.data_as_u8_slice()[e..e + 4].try_into().unwrap();
            let after: [u8; 4] = actual.data_as_u8_slice()[o..o + 4].try_into().unwrap();
            if before != after {
                drift.push((x, y as u16, before, after));
            }
        }
    }
    drift
}

fn solid_rect(context: &mut RenderContext) {
    context.set_paint(Color::from_rgb8(0x20, 0x80, 0xc0));
    context.fill_rect(&kurbo::Rect::new(0.0, 0.0, 194.0, 120.0));
}

fn blurred_rect(context: &mut RenderContext) {
    context.set_paint(Color::from_rgba8(0, 0, 0, 140));
    context.fill_blurred_rounded_rect(
        &kurbo::Rect::new(10.0, 20.0, 190.0, 120.0),
        9.0,
        18.0,
        false,
    );
}

fn integer_gradient(context: &mut RenderContext) {
    let gradient =
        Gradient::new_linear(kurbo::Point::new(0.0, 0.0), kurbo::Point::new(180.0, 120.0))
            .with_stops([
                (0.0f32, Color::from_rgb8(0x10, 0x20, 0x30)),
                (0.5, Color::from_rgb8(0x30, 0x60, 0xa0)),
                (1.0, Color::from_rgb8(0xe0, 0xb0, 0x40)),
            ]);
    context.set_paint(gradient);
    context.fill_rect(&kurbo::Rect::new(0.0, 0.0, 194.0, 120.0));
}

/// A gradient with the fractional endpoints and 3-stop ramp used by the
/// graphics viewport fixture's `linear-gradient(160deg, ...)`.
fn fractional_gradient(context: &mut RenderContext) {
    let gradient = Gradient::new_linear(
        kurbo::Point::new(69.369_527_200_674_26, -21.156_532_363_366_48),
        kurbo::Point::new(130.630_472_799_325_73, 147.156_532_363_366_47),
    )
    .with_stops([
        (0.0f32, Color::from_rgb8(0x10, 0x20, 0x30)),
        (0.45, Color::from_rgb8(0x30, 0x60, 0xa0)),
        (1.0, Color::from_rgb8(0xe0, 0xb0, 0x40)),
    ]);
    context.set_paint(gradient);
    context.fill_rect(&kurbo::Rect::new(0.0, 0.0, 194.0, 120.0));
}

#[test]
fn solid_fills_are_integer_translation_invariant() {
    let before = render(3, solid_rect);
    let after = render(3 - i32::from(DELTA), solid_rect);
    assert!(row_drift(&before, &after).is_empty());
}

#[test]
fn blurred_rounded_rects_are_integer_translation_invariant() {
    let before = render(3, blurred_rect);
    let after = render(3 - i32::from(DELTA), blurred_rect);
    let drift = row_drift(&before, &after);
    assert!(drift.is_empty(), "blurred rect drift: {drift:?}");
}

#[test]
fn whole_pixel_gradients_are_integer_translation_invariant() {
    let before = render(3, integer_gradient);
    let after = render(3 - i32::from(DELTA), integer_gradient);
    assert!(row_drift(&before, &after).is_empty());
}

#[test]
fn fractional_gradients_drift_by_one_level_with_scroll_position() {
    // Evidence for the limitation recorded on glisk-2hp.19.4. A gradient whose
    // endpoints are fractional, like most rotated CSS gradients, can move a
    // sparse set of already-antialiased samples by one 8-bit level under an
    // exactly-integral framebuffer translation. Re-expressing the same gradient
    // to sample in device space, or enabling RenderMode::OptimizeQuality, does
    // not remove it: the difference is inside Vello's f32 gradient-parameter
    // and lookup-table path. Exact reconstruct-from-retained-pixels therefore
    // needs renderer support for translation-equivariant paint sampling, or a
    // canonical backing store that rasterizes each document row exactly once.
    //
    // This test only bounds the drift so it stays valid on platforms where the
    // backend happens to agree exactly at these coordinates.
    let before = render(3, fractional_gradient);
    let after = render(3 - i32::from(DELTA), fractional_gradient);
    let drift = row_drift(&before, &after);
    let mut worst = 0u8;
    for (_, _, before, after) in &drift {
        for channel in 0..4 {
            worst = worst.max(before[channel].abs_diff(after[channel]));
        }
    }
    assert!(worst <= 1, "gradient drift larger than one level: {worst}");
    let compared = usize::from(WIDTH) * (usize::from(HEIGHT) - usize::from(DELTA));
    assert!(
        drift.len() * 1000 < compared,
        "gradient drift too widespread: {} pixels",
        drift.len()
    );
}
