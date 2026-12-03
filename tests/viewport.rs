//! Viewport painting, scroll clamping, and resize anchoring.
//!
//! The module is compiled through its source path because wiring into
//! `src/main.rs` belongs to the integration bead. These tests use explicit
//! geometry, so no terminal is required.

#[path = "../src/viewport.rs"]
mod viewport;

use std::time::Duration;

use blitz_dom::{BaseDocument, DocumentConfig, LocalName, Namespace, QualName, local_name};
use blitz_html::HtmlDocument;
use blitz_traits::shell::{ColorScheme, Viewport as BlitzViewport};
use viewport::{
    GeometryProblem, PaintError, PaintOutcome, ResizeOutcome, SkipReason, StripFallback,
    StripOutcome, Viewport, ViewportLimits,
};

const PARAGRAPHS: usize = 24;

fn fixture_html() -> String {
    let mut html = String::from(
        "<!doctype html><html><head><style>
         html, body { margin: 0; padding: 0; background: #ffffff; color: #101010; }
         body { font: 16px monospace; }
         p, h1, h2 { margin: 0 0 8px 0; }
         a { color: #0033aa; }
         summary { display: block; }
         </style></head><body>
         <h1 id=\"top\">Decision report</h1>
         <p><a id=\"link\" href=\"#last\">Jump to the end</a></p>",
    );
    for index in 0..PARAGRAPHS {
        html.push_str(&format!(
            "<p id=\"p{index}\">Paragraph {index} carries enough words to wrap at a \
             narrow terminal width and change height when the viewport is resized.</p>"
        ));
        if index == 11 {
            html.push_str(
                "<h2 id=\"middle-heading\">Middle evidence</h2>\
                 <details id=\"evidence\"><summary>Open evidence</summary>\
                 <p id=\"evidence-body\">Evidence body text.</p></details>",
            );
        }
    }
    html.push_str("<p id=\"last\">Last paragraph.</p></body></html>");
    html
}

fn strip_fixture_html() -> String {
    fixture_html().replace(
        "<p><a id=\"link\" href=\"#last\">Jump to the end</a></p>",
        "<p>Jump to the end</p>",
    )
}

fn long_text_html(paragraphs: usize) -> String {
    let mut html = String::from(
        "<!doctype html><html><head><style>\
         html, body { margin: 0; padding: 0; background: #ffffff; }\
         body { font: 16px monospace; }\
         p { margin: 0 0 6px 0; }\
         </style></head><body>",
    );
    for index in 0..paragraphs {
        html.push_str(&format!(
            "<p id=\"line{index}\">Line {index} of a long report that scrolls in small steps.</p>"
        ));
    }
    html.push_str("</body></html>");
    html
}

fn document(width: u32, height: u32) -> BaseDocument {
    let config = DocumentConfig {
        viewport: Some(BlitzViewport::new(width, height, 1.0, ColorScheme::Dark)),
        ..Default::default()
    };
    let mut document = HtmlDocument::from_html(&fixture_html(), config).into_inner();
    document.resolve(0.0);
    document
}

fn viewport(width: u32, height: u32) -> Viewport {
    Viewport::new(document(width, height), width, height, 1.0)
}

fn document_from(html: &str, width: u32, height: u32) -> BaseDocument {
    let config = DocumentConfig {
        viewport: Some(BlitzViewport::new(width, height, 1.0, ColorScheme::Dark)),
        ..Default::default()
    };
    let mut document = HtmlDocument::from_html(html, config).into_inner();
    document.resolve(0.0);
    document
}

fn node_top(viewport: &Viewport, id: &str) -> f64 {
    let node = viewport
        .document()
        .get_element_by_id(id)
        .unwrap_or_else(|| panic!("fixture must contain #{id}"));
    f64::from(
        viewport
            .document()
            .get_node(node)
            .expect("node")
            .absolute_position(0.0, 0.0)
            .y,
    )
}

fn painted(viewport: &mut Viewport) -> viewport::Frame {
    match viewport.paint().expect("paint succeeds") {
        PaintOutcome::Frame(frame) => frame,
        PaintOutcome::Skipped(reason) => panic!("paint skipped: {reason}"),
    }
}

fn png_size(png: &[u8]) -> (u32, u32) {
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(&png[12..16], b"IHDR");
    (
        u32::from_be_bytes(png[16..20].try_into().unwrap()),
        u32::from_be_bytes(png[20..24].try_into().unwrap()),
    )
}

fn approx(actual: f64, expected: f64, tolerance: f64) -> bool {
    (actual - expected).abs() <= tolerance
}

/// Decode a PNG frame into premultiplied RGBA8 pixels.
fn rgba(png: &[u8]) -> (u32, u32, Vec<u8>) {
    let pixmap = vello_cpu::Pixmap::from_png(std::io::Cursor::new(png)).expect("decode PNG");
    (
        u32::from(pixmap.width()),
        u32::from(pixmap.height()),
        pixmap.data_as_u8_slice().to_vec(),
    )
}

#[test]
fn css_animations_change_the_rendered_frame_as_the_clock_advances() {
    let html = include_str!("../examples/animated-cache.html");
    let config = DocumentConfig {
        viewport: Some(BlitzViewport::new(420, 360, 1.0, ColorScheme::Dark)),
        ..Default::default()
    };
    let mut document = HtmlDocument::from_html(html, config).into_inner();
    document.resolve(0.0);
    let mut viewport = Viewport::new(document, 420, 360, 1.0);
    let initial = painted(&mut viewport).png;
    assert!(viewport.is_animating());

    viewport.advance_animation(Duration::from_millis(750));
    let later = painted(&mut viewport).png;
    assert_ne!(later, initial, "keyframes should move the diagram markers");
}

#[test]
fn scrolling_clamps_at_both_ends() {
    let mut viewport = viewport(200, 120);
    assert!(viewport.scroll_by(50.0));
    assert!(viewport.scroll_home());
    assert!(!viewport.scroll_by(-50.0));
    assert_eq!(viewport.scroll_y(), 0.0);

    let max = viewport.max_scroll();
    assert!(max > 0.0, "fixture must be taller than the viewport");

    assert!(viewport.scroll_end());
    assert!(approx(viewport.scroll_y(), max, 0.01));
    assert!(!viewport.scroll_by(100.0));
    assert!(approx(viewport.scroll_y(), max, 0.01));
}

#[test]
fn paging_reaches_beginning_and_end_without_blank_overscroll() {
    let mut viewport = viewport(200, 120);
    let max = viewport.max_scroll();

    assert!(viewport.scroll_page(1.0));
    let first_page = viewport.scroll_y();
    assert!(first_page > 0.0 && first_page < max);

    assert!(viewport.scroll_page(-1.0));
    assert!(approx(viewport.scroll_y(), 0.0, 0.01));

    assert!(viewport.scroll_page(1_000.0));
    assert!(approx(viewport.scroll_y(), max, 0.01));
    assert!(!viewport.scroll_page(1_000.0));
    assert!(approx(viewport.scroll_y(), max, 0.01));
}

#[test]
fn resize_keeps_the_top_block_and_its_offset() {
    let mut viewport = viewport(220, 130);
    assert!(viewport.scroll_by(250.0));
    let before = viewport.visible_block().expect("visible block");

    let ResizeOutcome::Applied(info) = viewport.resize(160, 130, 1.0) else {
        panic!("valid resize was skipped");
    };
    assert!(info.anchored);

    let after = viewport
        .visible_block()
        .expect("visible block after resize");
    assert_eq!(after.node, before.node);
    assert!(
        approx(after.offset, before.offset, 0.6),
        "offset changed: before {} after {}",
        before.offset,
        after.offset
    );
}

#[test]
fn resize_at_top_stays_at_top() {
    let mut viewport = viewport(220, 130);
    viewport.scroll_home();

    let ResizeOutcome::Applied(info) = viewport.resize(150, 130, 1.0) else {
        panic!("valid resize was skipped");
    };
    assert!(approx(info.scroll_y, 0.0, 0.01));
    assert!(approx(viewport.scroll_y(), 0.0, 0.01));
}

#[test]
fn resize_at_bottom_stays_at_bottom() {
    let mut viewport = viewport(220, 130);
    viewport.scroll_end();

    let ResizeOutcome::Applied(info) = viewport.resize(150, 130, 1.0) else {
        panic!("valid resize was skipped");
    };
    assert!(info.max_scroll > 0.0);
    assert!(approx(info.scroll_y, info.max_scroll, 0.01));
    assert!(approx(viewport.scroll_y(), viewport.max_scroll(), 0.01));
}

#[test]
fn resize_preserves_focus_and_open_disclosures_on_the_live_dom() {
    let mut viewport = viewport(220, 130);
    let link = viewport.document().get_element_by_id("link").expect("link");
    assert!(viewport.document_mut().set_focus_to(link));
    let details = viewport
        .document()
        .get_element_by_id("evidence")
        .expect("details");
    viewport.document_mut().toggle_details_open(details);
    viewport.document_mut().resolve(0.0);
    let focus_before = viewport.document().get_focussed_node_id();
    assert_eq!(focus_before, Some(link));

    let before_ptr = viewport.document() as *const BaseDocument;
    let ResizeOutcome::Applied(_) = viewport.resize(170, 140, 1.0) else {
        panic!("valid resize was skipped");
    };

    assert_eq!(before_ptr, viewport.document() as *const BaseDocument);
    assert_eq!(viewport.document().get_focussed_node_id(), focus_before);
    let open = viewport
        .document()
        .get_node(details)
        .is_some_and(|node| node.data.has_attr(local_name!("open")));
    assert!(open, "disclosure state was lost across resize");
}

#[test]
fn missing_block_falls_back_to_the_preceding_heading() {
    let mut viewport = viewport(220, 130);
    assert!(viewport.scroll_by(320.0));
    let anchor = viewport.capture_anchor().expect("anchor");
    let block = anchor.block.expect("block anchor");
    let heading = anchor.heading.expect("preceding heading");

    viewport.document_mut().mutate().remove_node(block);
    viewport.document_mut().resolve(0.0);

    let ResizeOutcome::Applied(info) = viewport.resize_with_anchor(160, 130, 1.0, Some(anchor))
    else {
        panic!("valid resize was skipped");
    };
    assert!(info.used_heading_fallback);
    assert!(info.anchored);

    let heading_top = f64::from(
        viewport
            .document()
            .get_node(heading)
            .expect("heading survives")
            .absolute_position(0.0, 0.0)
            .y,
    );
    assert!(
        approx(viewport.scroll_y(), heading_top, 0.5),
        "scroll {} did not land on heading top {heading_top}",
        viewport.scroll_y()
    );
}

#[test]
fn author_anchor_keeps_a_surviving_block_id_across_a_reload() {
    let mut first = viewport(220, 130);
    let old_top = node_top(&first, "p12");
    assert!(first.scroll_to(old_top));
    let anchor = first.capture_author_anchor().expect("author anchor");
    assert_eq!(anchor.block_id.as_deref(), Some("p12"));
    assert!(approx(anchor.block_offset, 0.0, 0.6));

    let changed = fixture_html().replace(
        "<p id=\"p11\">",
        "<p id=\"inserted\">Inserted words above the anchor.</p><p id=\"p11\">",
    );
    let mut second = Viewport::new(document_from(&changed, 220, 130), 220, 130, 1.0);
    let info = second.restore_author_anchor(&anchor);
    assert!(info.anchored && !info.used_heading_fallback);
    let new_top = node_top(&second, "p12");
    assert!(
        new_top > old_top,
        "fixture must move the anchored block down"
    );
    assert!(
        approx(second.scroll_y(), new_top, 0.6),
        "scroll {} did not follow #p12 to {new_top}",
        second.scroll_y()
    );
}

#[test]
fn author_anchor_falls_back_to_a_preceding_heading_id() {
    let mut first = viewport(220, 130);
    let target = node_top(&first, "p12");
    assert!(first.scroll_to(target));
    let anchor = first.capture_author_anchor().expect("author anchor");

    let changed = fixture_html().replace("<p id=\"p12\">", "<p>");
    let mut second = Viewport::new(document_from(&changed, 220, 130), 220, 130, 1.0);
    let info = second.restore_author_anchor(&anchor);
    assert!(info.anchored && info.used_heading_fallback);
    assert!(
        approx(second.scroll_y(), node_top(&second, "middle-heading"), 0.6),
        "scroll {} did not fall back to the heading",
        second.scroll_y()
    );
}

#[test]
fn author_anchor_clamps_when_every_id_is_lost() {
    let mut first = viewport(220, 130);
    let target = node_top(&first, "p12");
    assert!(first.scroll_to(target));
    let anchor = first.capture_author_anchor().expect("author anchor");
    assert!(anchor.block_id.is_some());
    assert!(anchor.heading_id.is_some());

    let changed = fixture_html()
        .replace("<p id=\"p12\">", "<p>")
        .replace("<h2 id=\"middle-heading\">", "<h2>");
    let mut second = Viewport::new(document_from(&changed, 220, 130), 220, 130, 1.0);
    let info = second.restore_author_anchor(&anchor);
    assert!(!info.anchored);
    assert!(!info.used_heading_fallback);
    assert!(approx(second.scroll_y(), anchor.scroll_y, 0.01));
}

#[test]
fn author_anchor_keeps_the_bottom_of_a_grown_revision() {
    let mut first = viewport(220, 130);
    assert!(first.scroll_end());
    let anchor = first.capture_author_anchor().expect("author anchor");
    assert!(anchor.at_bottom);

    let changed = fixture_html().replace(
        "</body>",
        "<p>Additional trailing words after the old end.</p></body>",
    );
    let mut second = Viewport::new(document_from(&changed, 220, 130), 220, 130, 1.0);
    let info = second.restore_author_anchor(&anchor);
    assert!(info.anchored);
    assert!(approx(second.scroll_y(), second.max_scroll(), 0.01));
}

#[test]
fn transient_tiny_window_keeps_the_reading_position() {
    let mut viewport = viewport(220, 130);
    assert!(viewport.scroll_by(260.0));
    let before = viewport.visible_block().expect("visible block");

    let ResizeOutcome::Skipped(GeometryProblem::TooSmall { .. }) = viewport.resize(1, 1, 1.0)
    else {
        panic!("tiny geometry was accepted");
    };
    assert!(matches!(
        viewport.paint().unwrap(),
        PaintOutcome::Skipped(SkipReason::Geometry(GeometryProblem::TooSmall { .. }))
    ));

    let ResizeOutcome::Applied(info) = viewport.resize(160, 130, 1.0) else {
        panic!("valid geometry did not recover the viewport");
    };
    assert!(info.anchored);
    let after = viewport
        .visible_block()
        .expect("visible block after recovery");
    assert_eq!(after.node, before.node);
    assert!(approx(after.offset, before.offset, 0.6));
}

#[test]
fn raster_size_and_limits_stay_constant_as_the_dom_grows() {
    let mut viewport = viewport(200, 120);
    let first = painted(&mut viewport);
    assert_eq!((first.width, first.height), (200, 120));
    assert_eq!(first.pixels, 200 * 120);
    assert_eq!(first.scale, 1.0);
    assert_eq!(first.scroll_y, 0.0);
    assert_eq!(png_size(&first.png), (200, 120));
    assert_eq!(
        viewport.geometry().expect("geometry").css_size(),
        (200.0, 120.0)
    );
    assert_eq!(viewport.geometry().expect("geometry").scale(), 1.0);
    let limits = viewport.limits();

    let body = viewport
        .document()
        .find_body_node()
        .map(|node| node.id)
        .expect("body");
    let mutator_document = viewport.document_mut();
    let mut mutator = mutator_document.mutate();
    for _ in 0..120 {
        let paragraph = mutator.create_element(
            QualName::new(
                None,
                Namespace::from("http://www.w3.org/1999/xhtml"),
                LocalName::from("p"),
            ),
            Vec::new(),
        );
        let text = mutator.create_text_node(
            "Growth paragraph with enough text to occupy rows in the longer document.",
        );
        mutator.append_children(paragraph, &[text]);
        mutator.append_children(body, &[paragraph]);
    }
    drop(mutator);

    let second = painted(&mut viewport);
    assert_eq!((second.width, second.height), (200, 120));
    assert_eq!(second.pixels, first.pixels);
    assert_eq!(png_size(&second.png), (200, 120));
    assert_eq!(viewport.limits(), limits);
    assert_eq!(
        viewport.geometry().expect("geometry").physical_size(),
        (200, 120)
    );
    assert!(viewport.max_scroll() > 0.0);
}

#[test]
fn tiny_invalid_and_oversized_geometry_skip_painting_until_valid() {
    let mut viewport = viewport(200, 120);
    assert!(matches!(viewport.paint().unwrap(), PaintOutcome::Frame(_)));

    let ResizeOutcome::Skipped(GeometryProblem::TooSmall { .. }) = viewport.resize(1, 1, 1.0)
    else {
        panic!("tiny geometry was accepted");
    };
    match viewport.paint().unwrap() {
        PaintOutcome::Skipped(SkipReason::Geometry(GeometryProblem::TooSmall { .. })) => {}
        other => panic!("expected tiny skip, got {other:?}"),
    }

    let ResizeOutcome::Skipped(GeometryProblem::Empty { .. }) = viewport.resize(0, 120, 1.0) else {
        panic!("empty geometry was accepted");
    };

    let ResizeOutcome::Skipped(GeometryProblem::DimensionTooLarge { .. }) =
        viewport.resize(70_000, 10, 1.0)
    else {
        panic!("oversized dimension was accepted");
    };

    let ResizeOutcome::Skipped(GeometryProblem::RasterBudget { .. }) =
        viewport.resize(5_000, 5_000, 1.0)
    else {
        panic!("oversized raster was accepted");
    };

    let ResizeOutcome::Skipped(GeometryProblem::InvalidScale { .. }) =
        viewport.resize(200, 120, f64::NAN)
    else {
        panic!("non-finite scale was accepted");
    };

    let ResizeOutcome::Skipped(GeometryProblem::InvalidScale { .. }) =
        viewport.resize(200, 120, 1.0e300)
    else {
        panic!("scale above the f32 surface range was accepted");
    };

    let ResizeOutcome::Applied(_) = viewport.resize(180, 110, 1.0) else {
        panic!("valid geometry did not recover the viewport");
    };
    let frame = painted(&mut viewport);
    assert_eq!((frame.width, frame.height), (180, 110));
}

#[test]
fn tightened_raster_limit_is_enforced_at_paint_time() {
    let mut viewport = viewport(200, 120).with_limits(ViewportLimits {
        max_raster_pixels: 1_000,
        ..ViewportLimits::default()
    });
    match viewport.paint().unwrap() {
        PaintOutcome::Skipped(SkipReason::Geometry(GeometryProblem::RasterBudget { .. })) => {}
        other => panic!("expected raster budget skip, got {other:?}"),
    }
}

#[test]
fn encoded_frame_budget_is_enforced_before_returning_a_frame() {
    let mut viewport = viewport(200, 120).with_limits(ViewportLimits {
        max_png_bytes: 1,
        ..ViewportLimits::default()
    });
    match viewport.paint() {
        Err(PaintError::PngBudget { limit, observed }) => {
            assert_eq!(limit, 1);
            assert!(observed > limit);
        }
        other => panic!("expected PNG budget error, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Scroll strips: bounded incremental painting with a full-frame pixel oracle.
// ---------------------------------------------------------------------------
//
// The canonical scene-origin crop makes the strip bit-exact for any physical
// origin (see `scroll_strip_reconstructs_solid_content_at_sub_tile_deltas`).
// Reconstruction from shifted previous pixels still needs the renderer to be
// translation invariant, which the current Vello CPU paint path is not: text,
// gradients, and effects can change by one 8-bit level at a different absolute
// y. Eligibility therefore falls back for those classes; sampled graphics stay
// exact on 4-row tile-aligned deltas.

const GRAPHICS_HTML: &str = r##"<!doctype html><html><head><style>
  html, body { margin: 0; padding: 0; background: #ffffff; }
  .hero {
    height: 120px;
    background: linear-gradient(160deg, #102030 0%, #3060a0 45%, #e0b040 100%);
    border: 3px solid #204060;
    box-shadow: 0 6px 18px rgba(0, 0, 0, 0.55);
  }
  .clip {
    height: 52px;
    overflow: hidden;
    border: 2px dashed #a00040;
    background: #f4f4f8;
  }
  .clip .tall { height: 180px; background: repeating-linear-gradient(90deg, #204080 0 12px, #f0f0f0 12px 24px); }
  .swatch { height: 40px; margin: 6px 0; background: #20a060; border-radius: 9px; }
  svg { display: block; }
</style></head><body>
  <div class="hero"></div>
  <div class="clip"><div class="tall"></div></div>
  <svg width="160" height="70" xmlns="http://www.w3.org/2000/svg">
    <rect x="0" y="0" width="160" height="70" fill="#fff8e0"/>
    <circle cx="40" cy="35" r="26" fill="#c04080"/>
    <rect x="80" y="10" width="60" height="50" fill="#204080"/>
  </svg>
  <div class="swatch"></div>
  <div class="swatch"></div>
  <div class="swatch"></div>
  <div class="swatch"></div>
  <div class="swatch"></div>
  <div class="swatch"></div>
</body></html>"##;

fn scaled_document(html: &str, width: u32, height: u32, scale: f64) -> BaseDocument {
    let config = DocumentConfig {
        viewport: Some(BlitzViewport::new(
            width,
            height,
            scale as f32,
            ColorScheme::Dark,
        )),
        ..Default::default()
    };
    let mut document = HtmlDocument::from_html(html, config).into_inner();
    document.resolve(0.0);
    document
}

fn scaled_viewport(html: &str, width: u32, height: u32, scale: f64) -> Viewport {
    Viewport::new(
        scaled_document(html, width, height, scale),
        width,
        height,
        scale,
    )
}

fn scroll_rows(viewport: &mut Viewport, css_rows: f64) {
    assert!(viewport.scroll_by(css_rows), "scroll must move");
}

fn strip(viewport: &mut Viewport, previous: &viewport::Frame) -> viewport::StripFrame {
    match viewport
        .paint_scroll_strip(previous)
        .expect("strip paint succeeds")
    {
        StripOutcome::Strip(strip) => strip,
        StripOutcome::Fallback(reason) => panic!("strip fell back unexpectedly: {reason}"),
    }
}

fn fallback(viewport: &mut Viewport, previous: &viewport::Frame) -> StripFallback {
    match viewport
        .paint_scroll_strip(previous)
        .expect("strip attempt succeeds")
    {
        StripOutcome::Strip(strip) => panic!(
            "expected fallback, got a {}x{} strip at destination ({}, {})",
            strip.width, strip.height, strip.dest_x, strip.dest_y
        ),
        StripOutcome::Fallback(reason) => reason,
    }
}

/// Rebuild a full frame from the retained pixels of `previous` plus `strip`.
fn reconstruct(previous: &viewport::Frame, strip: &viewport::StripFrame) -> Vec<u8> {
    let (width, height, previous_pixels) = rgba(&previous.png);
    assert_eq!((width, height), (previous.width, previous.height));
    let (strip_width, strip_height, strip_pixels) = rgba(&strip.png);
    assert_eq!((strip_width, strip_height), (strip.width, strip.height));

    let row_len = width as usize * 4;
    let strip_first = strip.dest_y as i32;
    let strip_last = strip_first + strip.height as i32;
    let mut out = Vec::with_capacity(row_len * height as usize);
    for y in 0..height as i32 {
        if (strip_first..strip_last).contains(&y) {
            let start = (y - strip_first) as usize * row_len;
            out.extend_from_slice(&strip_pixels[start..start + row_len]);
        } else {
            let source = y + strip.delta_y;
            assert!(
                (0..height as i32).contains(&source),
                "retained row {source} outside the previous frame"
            );
            let start = source as usize * row_len;
            out.extend_from_slice(&previous_pixels[start..start + row_len]);
        }
    }
    out
}

fn first_pixel_difference(actual: &[u8], expected: &[u8], width: u32) -> Option<(u32, u32)> {
    let index = actual
        .iter()
        .zip(expected)
        .position(|(left, right)| left != right)?;
    let pixel = index / 4;
    Some((
        (pixel % width as usize) as u32,
        (pixel / width as usize) as u32,
    ))
}

/// Check the strip's own pixels against the matching rectangle of a fresh full
/// render at the same scroll position.
fn assert_strip_matches_oracle(viewport: &mut Viewport, strip: &viewport::StripFrame) {
    let oracle = painted(viewport);
    let (width, _, oracle_pixels) = rgba(&oracle.png);
    let (strip_width, strip_height, strip_pixels) = rgba(&strip.png);
    assert_eq!((strip_width, strip_height), (strip.width, strip.height));
    let row_len = width as usize * 4;
    for y in 0..strip.height as usize {
        let oracle_row = (strip.dest_y as usize + y) * row_len;
        let strip_row = y * row_len;
        if let Some(x) = strip_pixels[strip_row..strip_row + row_len]
            .iter()
            .zip(&oracle_pixels[oracle_row..oracle_row + row_len])
            .position(|(left, right)| left != right)
        {
            panic!(
                "strip pixel ({}, {}) at destination row {} differs from the full render",
                x / 4,
                y,
                strip.dest_y
            );
        }
    }
}

/// Assert the strip rebuilds the exact full-frame oracle at the new scroll.
fn assert_strip_parity(
    viewport: &mut Viewport,
    previous: &viewport::Frame,
) -> viewport::StripFrame {
    let strip = strip(viewport, previous);
    assert_eq!(strip.width, previous.width, "strip spans the raster width");
    assert_eq!(
        strip.pixels,
        u64::from(strip.width) * u64::from(strip.height)
    );
    assert_eq!(strip.dest_x, 0);
    assert_eq!(strip.scale, previous.scale);
    assert_eq!(strip.revision, viewport.revision());
    assert_eq!(strip.scroll_y, viewport.scroll_y());
    let rebuilt = reconstruct(previous, &strip);
    let fresh = painted(viewport);
    let (width, height, oracle) = rgba(&fresh.png);
    assert_eq!((width, height), (previous.width, previous.height));
    assert_eq!(rebuilt.len(), oracle.len());
    if let Some((x, y)) = first_pixel_difference(&rebuilt, &oracle, width) {
        let offset = (y as usize * width as usize + x as usize) * 4;
        panic!(
            "strip plus retained pixels differ from the full render at ({x}, {y}): rebuilt {:?} oracle {:?} (scroll {})",
            &rebuilt[offset..offset + 4],
            &oracle[offset..offset + 4],
            fresh.scroll_y
        );
    }
    strip
}

#[test]
fn scroll_strip_falls_back_for_gradient_graphics_at_one_x() {
    let mut viewport = scaled_viewport(GRAPHICS_HTML, 200, 120, 1.0);
    let mut previous = painted(&mut viewport);

    scroll_rows(&mut viewport, 37.0);
    assert!(matches!(
        fallback(&mut viewport, &previous),
        StripFallback::UnprovenContent {
            property: "gradient background",
            ..
        }
    ));
    previous = painted(&mut viewport);
    scroll_rows(&mut viewport, -21.0);
    assert!(matches!(
        fallback(&mut viewport, &previous),
        StripFallback::UnprovenContent {
            property: "gradient background",
            ..
        }
    ));
}

#[test]
fn scroll_strip_falls_back_for_gradient_graphics_at_two_x() {
    let mut viewport = scaled_viewport(GRAPHICS_HTML, 400, 240, 2.0);
    let previous = painted(&mut viewport);

    scroll_rows(&mut viewport, 9.0);
    assert!(matches!(
        fallback(&mut viewport, &previous),
        StripFallback::UnprovenContent {
            property: "gradient background",
            ..
        }
    ));
}

#[test]
fn scroll_strip_falls_back_for_gradient_graphics_at_a_fractional_scale() {
    let mut viewport = scaled_viewport(GRAPHICS_HTML, 300, 180, 1.5);
    let previous = painted(&mut viewport);

    scroll_rows(&mut viewport, 16.0);
    assert!(matches!(
        fallback(&mut viewport, &previous),
        StripFallback::UnprovenContent {
            property: "gradient background",
            ..
        }
    ));
}

/// Graphics fixture with only the content classes proven exact by the
/// canonical scene-origin crop: solid and clipped backgrounds, borders,
/// rounded corners, and inline SVG. Deliberately text-free: glyph coverage is
/// not translation invariant, so text documents keep the full-frame oracle.
const ELIGIBLE_HTML: &str = r##"<!doctype html><html><head><style>
  html, body { margin: 0; padding: 0; background: #ffffff; color: #101010; }
  .card {
    height: 44px;
    background: #eef3f8;
    border: 2px solid #204060;
    border-radius: 8px;
  }
  .clip {
    height: 40px;
    overflow: hidden;
    border: 2px dashed #a00040;
    background: #f4f4f8;
  }
  .clip .tall { height: 120px; background: #204080; }
  svg { display: block; }
</style></head><body>
  <div class="card"></div>
  <div class="clip"><div class="tall"></div></div>
  <svg width="160" height="70" xmlns="http://www.w3.org/2000/svg">
    <rect x="0" y="0" width="160" height="70" fill="#fff8e0"/>
    <circle cx="40" cy="35" r="26" fill="#c04080"/>
    <rect x="80" y="10" width="60" height="50" fill="#204080"/>
  </svg>
  <div class="card"></div>
  <div class="card"></div>
  <div class="card"></div>
  <div class="card"></div>
  <div class="card"></div>
  <div class="card"></div>
  <div class="card"></div>
  <div class="card"></div>
</body></html>"##;

#[test]
fn scroll_strip_covers_backgrounds_clipping_and_svg_content() {
    // The strip itself is compared with the full-render oracle while sweepng
    // boundaries across the gradient hero, clipped content, and the SVG. Text
    // exercises the same code path; its retained pixels are the documented
    // renderer limitation.
    let mut viewport = scaled_viewport(ELIGIBLE_HTML, 240, 240, 1.0);
    for css_rows in [60.0, 24.0, 16.0, 32.0, -28.0, -12.0, -44.0] {
        let previous = painted(&mut viewport);
        scroll_rows(&mut viewport, css_rows);
        let strip = strip(&mut viewport, &previous);
        assert_strip_matches_oracle(&mut viewport, &strip);
    }
}

#[test]
fn strip_pixels_match_the_full_render_at_two_x_with_graphics() {
    let mut viewport = scaled_viewport(ELIGIBLE_HTML, 400, 480, 2.0);
    for css_rows in [10.0, -6.0, 12.0, -10.0] {
        let previous = painted(&mut viewport);
        scroll_rows(&mut viewport, css_rows);
        let strip = strip(&mut viewport, &previous);
        assert_strip_matches_oracle(&mut viewport, &strip);
    }
}

#[test]
fn scroll_strip_falls_back_for_unproven_style_classes() {
    for (name, css, property) in [
        (
            "filter",
            ".fx { height: 28px; background: #ddd; filter: blur(2px); }",
            "filter",
        ),
        (
            "backdrop-filter",
            ".fx { height: 28px; background: #ddd; backdrop-filter: blur(2px); }",
            "backdrop-filter",
        ),
        (
            "shadow",
            ".fx { height: 28px; background: #ddd; box-shadow: 0 2px 6px rgba(0, 0, 0, 0.3); }",
            "box-shadow",
        ),
        (
            "large-shadow",
            ".fx { height: 28px; background: #ddd; box-shadow: 0 10px 48px rgba(0, 0, 0, 0.5); }",
            "box-shadow",
        ),
        (
            "mask",
            ".fx { height: 28px; background: #ddd; mask-image: linear-gradient(#000, transparent); }",
            "mask-image",
        ),
        (
            "paint-overflow",
            ".fx { height: 18px; overflow: visible; background: #ddd; }",
            "paint overflow",
        ),
    ] {
        let html = format!(
            "<!doctype html><html><head><style>\
             html, body {{ margin: 0; padding: 0; background: #fff; color: #111; }}\
             body {{ font: 16px monospace; }}\
             p {{ margin: 0 0 8px 0; }}\
             {css}\
             </style></head><body>\
             <p>Before the effect box.</p>\
             <div class=\"fx\">Wrapping text that can paint outside a fixed height.</div>\
             <p>After the effect box.</p>\
             <p>Trailing paragraph one.</p><p>Trailing paragraph two.</p>\
             <p>Trailing paragraph three.</p><p>Trailing paragraph four.</p>\
             <p>Trailing paragraph five.</p><p>Trailing paragraph six.</p>\
             <p>Trailing paragraph seven.</p><p>Trailing paragraph eight.</p>\
             </body></html>"
        );
        let mut viewport = scaled_viewport(&html, 220, 130, 1.0);
        let previous = painted(&mut viewport);
        scroll_rows(&mut viewport, 46.0);
        match (name, fallback(&mut viewport, &previous)) {
            (
                _,
                StripFallback::UnprovenContent {
                    property: found, ..
                },
            ) => {
                assert_eq!(found, property, "fixture {name}");
            }
            (name, reason) => panic!("fixture {name} fell back to {reason:?}"),
        }
    }
}

#[test]
fn scroll_strip_falls_back_for_viewport_attached_backgrounds() {
    for (name, css) in [
        (
            "root-gradient",
            "html { background: linear-gradient(#ffffff, #bfd7ee); }",
        ),
        (
            "body-gradient",
            "body { background: linear-gradient(#ffffff, #bfd7ee); }",
        ),
        (
            "root-image",
            "html { background: #fff url(hero.png) no-repeat; }",
        ),
    ] {
        let html = format!(
            "<!doctype html><html><head><style>\
             html, body {{ margin: 0; padding: 0; background-color: #fff; color: #111; }}\
             body {{ font: 16px monospace; }}\
             p {{ margin: 0 0 8px 0; }}\
             {css}\
             </style></head><body>\
             <p>Viewport background fixture.</p>\
             <p>Paragraph one so the document scrolls.</p>\
             <p>Paragraph two.</p><p>Paragraph three.</p>\
             <p>Paragraph four.</p><p>Paragraph five.</p>\
             <p>Paragraph six.</p><p>Paragraph seven.</p>\
             <p>Paragraph eight.</p></body></html>"
        );
        let mut viewport = scaled_viewport(&html, 220, 130, 1.0);
        let previous = painted(&mut viewport);
        scroll_rows(&mut viewport, 46.0);
        match (name, fallback(&mut viewport, &previous)) {
            (_, StripFallback::UnprovenContent { property, .. }) => {
                assert!(
                    property == "viewport background" || property == "gradient background",
                    "fixture {name} fell back on {property}"
                );
            }
            (name, reason) => panic!("fixture {name} fell back to {reason:?}"),
        }
    }
}

#[test]
fn scroll_strip_reconstructs_eligible_content_exactly_at_every_scale() {
    // Tile-aligned deltas for block text, clipping, and SVG, in both
    // directions. The scene origin crops rows without moving sampling, so
    // retained pixels must be byte-identical to a fresh full render.
    for (scale, width, height, steps) in [
        (1.0, 220u32, 140u32, [36.0, 4.0, -8.0]),
        (1.5, 300, 180, [16.0, 8.0, -8.0]),
        (2.0, 400, 240, [10.0, 2.0, -4.0]),
    ] {
        let mut viewport = scaled_viewport(ELIGIBLE_HTML, width, height, scale);
        let mut previous = painted(&mut viewport);
        for step in steps {
            scroll_rows(&mut viewport, step);
            let strip = assert_strip_parity(&mut viewport, &previous);
            let expected_rows = (step.abs() * scale).round() as u32;
            assert_eq!(strip.height, expected_rows, "{scale}x step {step}");
            assert_eq!(
                strip.dest_y,
                if step > 0.0 {
                    height - expected_rows
                } else {
                    0
                },
                "{scale}x step {step}"
            );
            assert_eq!(strip.delta_y, (step * scale).round() as i32);
            previous = painted(&mut viewport);
        }
    }
}

#[test]
fn scroll_strip_reconstructs_solid_content_at_sub_tile_deltas() {
    // Axis-aligned solid fills and borders do not depend on tile phase, so the
    // canonical crop is exact for unaligned origins at every scale in both
    // directions. This is the sub-tile eligible fixture.
    let mut html = String::from(
        "<!doctype html><html><head><style>\
         html, body { margin: 0; padding: 0; background: #ffffff; }\
         .row { height: 24px; background: #1d4e89; border-bottom: 1px solid #cccccc; }\
         .row.alt { background: #f2f2f2; }\
         </style></head><body>",
    );
    for index in 0..140 {
        html.push_str(if index % 2 == 0 {
            "<div class=\"row\"></div>"
        } else {
            "<div class=\"row alt\"></div>"
        });
    }
    html.push_str("</body></html>");

    for (scale, width, height, steps) in [
        (1.0, 240u32, 150u32, [37.0, 3.0, 5.0, -2.0, -7.0]),
        (1.5, 300, 180, [16.0, 2.0, 4.0, -2.0, -4.0]),
        (2.0, 400, 240, [9.0, 1.5, 2.5, -2.0, -3.0]),
    ] {
        let mut viewport = scaled_viewport(&html, width, height, scale);
        let mut previous = painted(&mut viewport);
        for step in steps {
            scroll_rows(&mut viewport, step);
            let strip = assert_strip_parity(&mut viewport, &previous);
            let expected_rows = (step.abs() * scale).round() as u32;
            assert_eq!(strip.height, expected_rows, "{scale}x step {step}");
            assert!(strip.pixels < previous.pixels);
            previous = painted(&mut viewport);
        }
    }
}

#[test]
fn scroll_strip_falls_back_for_painted_text() {
    // Glyph coverage can move by one 8-bit level when the same text is painted
    // at a different absolute position, even when the tile phase and inline
    // structure are unchanged. Retained rows therefore keep the full-frame
    // oracle for every document with painted text.
    for (name, html, step) in [
        ("inline", fixture_html(), 36.0),
        ("block", strip_fixture_html(), 37.0),
        ("plain", long_text_html(12), 4.0),
    ] {
        let mut viewport = scaled_viewport(&html, 200, 120, 1.0);
        let previous = painted(&mut viewport);
        scroll_rows(&mut viewport, step);
        match (name, fallback(&mut viewport, &previous)) {
            (_, StripFallback::UnprovenContent { property, .. }) => {
                assert_eq!(property, "text", "fixture {name}");
            }
            (name, reason) => panic!("fixture {name} fell back to {reason:?}"),
        }
    }
}
#[test]
fn scroll_strip_reconstructs_a_long_graphics_report() {
    let mut html = String::from(
        "<!doctype html><html><head><style>\
         html, body { margin: 0; padding: 0; background: #ffffff; }\
         .row { height: 24px; background: #1d4e89; border-bottom: 1px solid #ccc; }\
         .row.alt { background: #f2f2f2; }\
         </style></head><body>",
    );
    for index in 0..120 {
        html.push_str(if index % 2 == 0 {
            "<div class=\"row\"></div>"
        } else {
            "<div class=\"row alt\"></div>"
        });
    }
    html.push_str("</body></html>");
    let mut viewport = scaled_viewport(&html, 260, 160, 1.0);
    let mut previous = painted(&mut viewport);

    let mut measured = Vec::new();
    for step in [3.0, 4.0, 5.0] {
        scroll_rows(&mut viewport, step);
        let strip = assert_strip_parity(&mut viewport, &previous);
        assert_eq!(strip.width, 260);
        assert_eq!(strip.height, step as u32);
        assert_eq!(strip.pixels, u64::from(260 * step as u32));
        assert!(strip.pixels < previous.pixels);
        measured.push(strip.height);
        previous = painted(&mut viewport);
    }
    assert_eq!(measured, vec![3, 4, 5]);

    for step in [-4.0, -2.0] {
        scroll_rows(&mut viewport, step);
        let strip = assert_strip_parity(&mut viewport, &previous);
        assert_eq!(strip.height, (-step) as u32);
        previous = painted(&mut viewport);
    }
}

#[test]
fn long_text_report_keeps_the_full_frame_oracle() {
    let mut viewport = scaled_viewport(&long_text_html(400), 260, 160, 1.0);
    for step in [4.0, 8.0, -4.0, -8.0] {
        let previous = painted(&mut viewport);
        scroll_rows(&mut viewport, step);
        assert!(matches!(
            fallback(&mut viewport, &previous),
            StripFallback::UnprovenContent {
                property: "text",
                ..
            }
        ));
        let fresh = painted(&mut viewport);
        assert_eq!(fresh.width, 260);
        assert_eq!(fresh.height, 160);
        assert_eq!(fresh.pixels, 260 * 160);
    }
}

#[test]
fn glyph_antialiasing_drifts_with_scroll_position() {
    // Evidence for the limitation recorded on glisk-2hp.19.4: an integer scroll
    // can move a small number of glyph coverage samples by one 8-bit level,
    // which is why exact reconstruction from retained pixels is not guaranteed.
    // The assertion only bounds the drift, so the test stays valid on platforms
    // where the renderer happens to agree exactly.
    let mut viewport = scaled_viewport(&fixture_html(), 400, 240, 2.0);
    let first = painted(&mut viewport);
    scroll_rows(&mut viewport, 9.0);
    let second = painted(&mut viewport);

    let (width, height, before) = rgba(&first.png);
    let (_, _, after) = rgba(&second.png);
    let row_len = width as usize * 4;
    let mut differing = 0usize;
    let mut worst = 0i32;
    for y in 0..(height as usize - 18) {
        for x in 0..row_len {
            let delta =
                i32::from(before[(y + 18) * row_len + x]) - i32::from(after[y * row_len + x]);
            if delta != 0 {
                differing += 1;
                worst = worst.max(delta.abs());
            }
        }
    }
    assert!(worst <= 1, "glyph drift larger than one level: {worst}");
    assert!(
        differing * 1000 < row_len * (height as usize - 18),
        "glyph drift too widespread: {differing} channels"
    );
}

#[test]
fn scroll_strip_keeps_full_frames_for_text_at_every_scale() {
    for (scale, width, height, step) in [
        (1.0, 200, 120, 36.0),
        (1.5, 300, 180, 16.0),
        (2.0, 400, 240, 10.0),
    ] {
        let mut viewport = scaled_viewport(&strip_fixture_html(), width, height, scale);
        let previous = painted(&mut viewport);
        scroll_rows(&mut viewport, step);
        assert!(matches!(
            fallback(&mut viewport, &previous),
            StripFallback::UnprovenContent {
                property: "text",
                ..
            }
        ));
        // The oracle itself stays byte-identical to a full paint.
        let oracle = painted(&mut viewport);
        assert_eq!(oracle.width, width);
        assert_eq!(oracle.height, height);
    }
}

#[test]
fn own_id_reads_only_the_elements_own_id() {
    let viewport = viewport(200, 120);
    let document = viewport.document();
    let link = document.get_element_by_id("link").expect("link");
    assert_eq!(
        viewport::own_id(document.get_node(link).expect("node")),
        Some("link")
    );
    let body = document.find_body_node().map(|node| node.id).expect("body");
    assert_eq!(
        viewport::own_id(document.get_node(body).expect("node")),
        None
    );
}

#[test]
fn revision_changes_on_every_invalidation() {
    let mut viewport = viewport(200, 120);
    let start = viewport.revision();
    let first = painted(&mut viewport);
    assert_eq!(first.revision, start);
    assert_eq!(first.document_id, viewport.document().id());

    viewport.document_mut();
    let mutated = viewport.revision();
    assert!(mutated > start);

    viewport.advance_animation(Duration::from_millis(16));
    assert!(viewport.revision() > mutated);

    let before_resize = viewport.revision();
    let ResizeOutcome::Applied(_) = viewport.resize(190, 120, 1.0) else {
        panic!("valid resize was skipped");
    };
    assert!(viewport.revision() > before_resize);
}

#[test]
fn scroll_strip_falls_back_when_the_scroll_did_not_move_a_whole_pixel() {
    let mut viewport = scaled_viewport(&strip_fixture_html(), 200, 120, 1.0);
    let previous = painted(&mut viewport);

    assert_eq!(fallback(&mut viewport, &previous), StripFallback::ZeroShift);

    scroll_rows(&mut viewport, 0.4);
    assert_eq!(
        fallback(&mut viewport, &previous),
        StripFallback::NonIntegralShift { delta: 0.4 }
    );

    let mut scaled = scaled_viewport(&strip_fixture_html(), 300, 180, 1.5);
    let previous = painted(&mut scaled);
    scroll_rows(&mut scaled, 1.0);
    assert_eq!(
        fallback(&mut scaled, &previous),
        StripFallback::NonIntegralShift { delta: 1.5 }
    );
}

#[test]
fn scroll_strip_falls_back_for_viewport_sized_shifts() {
    let mut viewport = scaled_viewport(&strip_fixture_html(), 200, 120, 1.0);
    let previous = painted(&mut viewport);

    scroll_rows(&mut viewport, 120.0);
    assert_eq!(
        fallback(&mut viewport, &previous),
        StripFallback::ShiftTooLarge {
            delta: 120,
            height: 120
        }
    );

    scroll_rows(&mut viewport, 200.0);
    assert_eq!(
        fallback(&mut viewport, &previous),
        StripFallback::ShiftTooLarge {
            delta: 320,
            height: 120
        }
    );
}

#[test]
fn scroll_strip_respects_clamping_at_both_ends() {
    let mut viewport = scaled_viewport(ELIGIBLE_HTML, 200, 140, 1.0);
    let max = viewport.max_scroll();
    assert!(viewport.scroll_to(max - 8.0));
    let mut previous = painted(&mut viewport);
    assert!(viewport.scroll_end());
    let strip = strip(&mut viewport, &previous);
    assert_eq!(strip.delta_y, 8);
    assert_eq!(strip.height, 8);
    assert_strip_matches_oracle(&mut viewport, &strip);
    previous = painted(&mut viewport);

    // No movement at the clamp is a zero shift.
    assert!(!viewport.scroll_by(40.0));
    assert_eq!(fallback(&mut viewport, &previous), StripFallback::ZeroShift);

    // Jumping home from the end is larger than a viewport.
    assert!(viewport.scroll_home());
    let reason = fallback(&mut viewport, &previous);
    assert!(
        matches!(reason, StripFallback::ShiftTooLarge { .. }),
        "{reason:?}"
    );
}

#[test]
fn scroll_strip_falls_back_after_geometry_changes() {
    let mut viewport = viewport(200, 120);
    let previous = painted(&mut viewport);

    let ResizeOutcome::Applied(_) = viewport.resize(180, 120, 1.0) else {
        panic!("valid resize was skipped");
    };
    assert_eq!(
        fallback(&mut viewport, &previous),
        StripFallback::GeometryChanged
    );

    scroll_rows(&mut viewport, 6.0);
    assert_eq!(
        fallback(&mut viewport, &previous),
        StripFallback::GeometryChanged
    );
}

#[test]
fn scroll_strip_falls_back_after_document_mutations() {
    let mut viewport = viewport(200, 120);
    let previous = painted(&mut viewport);

    let body = viewport
        .document()
        .find_body_node()
        .map(|node| node.id)
        .expect("body");
    let document = viewport.document_mut();
    let mut mutator = document.mutate();
    let paragraph = mutator.create_element(
        QualName::new(
            None,
            Namespace::from("http://www.w3.org/1999/xhtml"),
            LocalName::from("p"),
        ),
        Vec::new(),
    );
    let text = mutator.create_text_node("Inserted after the previous frame.");
    mutator.append_children(paragraph, &[text]);
    mutator.append_children(body, &[paragraph]);
    drop(mutator);

    scroll_rows(&mut viewport, 8.0);
    assert_eq!(
        fallback(&mut viewport, &previous),
        StripFallback::ContentChanged
    );
}

#[test]
fn scroll_strip_falls_back_while_animations_and_effects_run() {
    let html = include_str!("../examples/animated-cache.html");
    let mut viewport = scaled_viewport(html, 420, 360, 1.0);
    let previous = painted(&mut viewport);
    assert!(viewport.is_animating());

    scroll_rows(&mut viewport, 20.0);
    assert_eq!(fallback(&mut viewport, &previous), StripFallback::Animating);
}

#[test]
fn scroll_strip_rejects_viewport_pinned_and_fixed_attachment_content() {
    for (name, extra_css) in [
        (
            "fixed",
            ".pin { position: fixed; top: 0; left: 0; width: 60px; background: #f00; }",
        ),
        (
            "sticky",
            ".pin { position: sticky; top: 0; background: #0f0; }",
        ),
        (
            "attachment",
            ".pin { background: #00f url() fixed; height: 24px; }",
        ),
    ] {
        let html = format!(
            "<!doctype html><html><head><style>\
             html, body {{ margin: 0; padding: 0; background: #fff; }}\
             body {{ font: 16px monospace; }}\
             {extra_css}\
             </style></head><body>\
             <div class=\"pin\">pinned</div>\
             <p>Paragraphs after the pinned box.</p>\
             <p>More text so the document scrolls.</p>\
             <p>Even more text so the document really scrolls.</p>\
             <p>Trailing text.</p>\
             </body></html>"
        );
        let mut viewport = scaled_viewport(&html, 200, 120, 1.0);
        let previous = painted(&mut viewport);
        scroll_rows(&mut viewport, 6.0);
        match (name, fallback(&mut viewport, &previous)) {
            ("attachment", StripFallback::ViewportPinned { property, .. }) => {
                assert_eq!(property, "background-attachment")
            }
            (_, StripFallback::ViewportPinned { property, .. }) => {
                assert_eq!(property, "position", "fixture {name}")
            }
            (name, reason) => panic!("fixture {name} fell back to {reason:?}"),
        }
    }
}

#[test]
fn scroll_strip_falls_back_when_no_previous_pixels_can_be_reused() {
    // A document that fits the viewport cannot scroll at all: there is never a
    // legal strip, and the caller keeps the full frame.
    let mut compact = scaled_viewport(
        "<!doctype html><html><body><p>Short page.</p></body></html>",
        200,
        120,
        1.0,
    );
    let previous = painted(&mut compact);
    assert_eq!(compact.max_scroll(), 0.0);
    assert_eq!(fallback(&mut compact, &previous), StripFallback::ZeroShift);

    // A frame recorded by a different document is not reused: the viewport
    // identity is part of the frame's stamp.
    let mut first = scaled_viewport(&strip_fixture_html(), 200, 120, 1.0);
    let previous = painted(&mut first);
    let replacement = strip_fixture_html().replace("Decision report", "Replaced report");
    let mut second = Viewport::new(document_from(&replacement, 200, 120), 200, 120, 1.0);
    scroll_rows(&mut second, 7.0);
    assert_eq!(
        fallback(&mut second, &previous),
        StripFallback::ContentChanged
    );
}

/// Straight (un-premultiplied) RGBA decoded from a PNG.
fn straight_rgba(png: &[u8]) -> (u32, u32, Vec<u8>) {
    use vello_cpu::peniko::ImageAlphaType;
    let pixmap = vello_cpu::Pixmap::from_png(std::io::Cursor::new(png)).expect("decode PNG");
    let width = u32::from(pixmap.width());
    let height = u32::from(pixmap.height());
    (width, height, pixmap.take_rgba8(ImageAlphaType::Alpha))
}

fn painted_surface(viewport: &mut Viewport) -> viewport::SurfaceFrame {
    match viewport.paint_surface().expect("surface paint succeeds") {
        viewport::SurfaceOutcome::Surface(frame) => frame,
        viewport::SurfaceOutcome::Skipped(reason) => panic!("surface skipped: {reason}"),
    }
}

#[test]
fn surface_paint_is_pixel_identical_to_the_png_oracle() {
    let mut viewport = viewport(220, 130);
    let png_frame = painted(&mut viewport);
    let surface = painted_surface(&mut viewport);

    assert_eq!((surface.width, surface.height), (220, 130));
    assert_eq!(surface.channels, 3, "opaque fixture must use RGB");
    let (width, height, oracle) = straight_rgba(&png_frame.png);
    assert_eq!((width, height), (220, 130));
    let mut expanded = Vec::with_capacity(surface.data.len() / 3 * 4);
    for pixel in surface.data.chunks_exact(3) {
        expanded.extend_from_slice(pixel);
        expanded.push(0xff);
    }
    assert_eq!(
        expanded, oracle,
        "surface pixels differ from the PNG oracle"
    );

    let encoded = surface.png().expect("surface PNG");
    let (_, _, round_trip) = straight_rgba(&encoded);
    assert_eq!(round_trip, oracle, "surface PNG round trip changed pixels");
}

#[test]
fn transparent_surface_paint_matches_the_png_oracle() {
    let html = "<!doctype html><html><head><style>
        html, body { margin: 0; padding: 0; background: transparent; }
        p { color: #ffffff; font: 16px monospace; }
        </style></head><body><p>transparent fixture</p></body></html>";
    let mut viewport = Viewport::new(document_from(html, 160, 80), 160, 80, 1.0);
    let png_frame = painted(&mut viewport);
    let surface = painted_surface(&mut viewport);

    assert_eq!(surface.channels, 4, "transparent fixture must use RGBA");
    let (_, _, oracle) = straight_rgba(&png_frame.png);
    assert_eq!(
        surface.data, oracle,
        "RGBA surface differs from the PNG oracle"
    );
}
