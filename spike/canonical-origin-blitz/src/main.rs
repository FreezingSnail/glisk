//! Canonical-origin sampling through actual Blitz/anyrender paint.
//!
//! Spike for glisk-2hp.19.10. This harness is isolated: it does not modify
//! product code, root Cargo configuration, the renderer oracle, or the pager.
//!
//! It records real `blitz_paint::paint_scene` output (not hand-built Vello
//! fixtures), translates the recorded commands into document coordinates, and
//! rasterizes a viewport-sized crop with a signed scene origin (the 19.9
//! `vello_cpu` patch). For each CSS class it reports:
//!
//! * same-document-row drift across scroll positions, canonical vs legacy;
//! * full-frame canonical-vs-legacy drift at the same scroll;
//! * whether the existing resolved-style metadata can route the class to the
//!   full-paint fallback;
//! * bounded raster/memory cost and the u16 scene-height cap.
//!
//! Run from this directory:
//!   cargo run --release --offline
//!   cargo run --release --offline --features vello-filters
//!   cargo test --release --offline

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyrender::PaintScene;
use base64::Engine;
use blitz_dom::{BaseDocument, DocumentConfig, NodeId};
use blitz_html::HtmlDocument;
use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request};
use blitz_traits::shell::{ColorScheme, Viewport};
use vello_cpu::Pixmap;

const WIDTH: u16 = 192;
const HEIGHT: u16 = 160;
const DOC_CSS_HEIGHT: f64 = 340.0;
const SCALES: [f64; 3] = [1.0, 1.5, 2.0];
const SCROLLS_PHYS: [i32; 5] = [0, 13, 37, 61, 97];
const TIMING_ITERATIONS: usize = 5;

/// 72x40 RGBA PNG used by `examples/feature-showcase.html`. Embedded so the
/// harness performs no network or filesystem fetch.
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAEgAAAAoCAIAAADSeytKAAAAcUlEQVR42u3YMQ2AMBCG0fpgRQA7GvCABRJUoAQcVAFBQTUwIgEUdGK55iXfCXjDv1wap7nJ0nddPzQWGBgYGBgY2F8951oJDAwMLDpsy3clMDAwsOiwpeyVwMDAwMDAwMC838DCw458hQjMxgLAmuwF0pcyOFF30QAAAAAASUVORK5CYII=";

struct DataUriNetProvider;

impl NetProvider for DataUriNetProvider {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        let Some(encoded) = request.url.as_str().strip_prefix("data:image/png;base64,") else {
            return;
        };
        match base64::engine::general_purpose::STANDARD.decode(encoded) {
            Ok(bytes) => handler.bytes(request.url.to_string(), Bytes::from(bytes)),
            Err(err) => eprintln!("data URI decode failed: {err}"),
        }
    }

    fn is_noop(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Gradient,
    Text,
    Image,
    Clipping,
    BoxShadow,
    BoxShadowSoft,
    Filter,
    RootSolid,
    RootGradientDoc,
    RootGradientFixed,
    BodyGradientFixed,
    FixedPosition,
}

impl Class {
    const ALL: [Class; 12] = [
        Class::Gradient,
        Class::Text,
        Class::Image,
        Class::Clipping,
        Class::BoxShadow,
        Class::BoxShadowSoft,
        Class::Filter,
        Class::RootSolid,
        Class::RootGradientDoc,
        Class::RootGradientFixed,
        Class::BodyGradientFixed,
        Class::FixedPosition,
    ];

    fn name(self) -> &'static str {
        match self {
            Class::Gradient => "fractional-gradient",
            Class::Text => "text",
            Class::Image => "raster-image",
            Class::Clipping => "clipping",
            Class::BoxShadow => "box-shadow",
            Class::BoxShadowSoft => "box-shadow-soft",
            Class::Filter => "css-filter",
            Class::RootSolid => "root-background-solid",
            Class::RootGradientDoc => "root-background-gradient-doc",
            Class::RootGradientFixed => "root-background-gradient-fixed",
            Class::BodyGradientFixed => "body-background-gradient-fixed",
            Class::FixedPosition => "position-fixed",
        }
    }
}

const GRADIENT: &str =
    "linear-gradient(160deg, #102030 0%, #3060a0 45%, #e0b040 100%)";

fn fixture_html(class: Class) -> String {
    let style = r#"
        html, body { margin: 0; padding: 0; }
        body {
            height: 340px;
            position: relative;
            color: #16202a;
            font-family: -apple-system, "Helvetica Neue", Arial, sans-serif;
            font-size: 13px;
            line-height: 17px;
        }
        p { margin: 0; height: 17px; }
        .block { position: absolute; left: 18px; width: 156px; }
        .clip { overflow: hidden; border: 2px solid #24303c; }
        .clip .inner { width: 220px; height: 160px; }
        .shadow {
            background: #f4c542;
            border-radius: 6px;
            box-shadow: 0 6px 12px rgba(10, 20, 40, 0.65);
        }
        .fx { filter: blur(3px); }
    "#;
    let png = format!("data:image/png;base64,{PNG_BASE64}");
    let body = match class {
        Class::Gradient => format!(
            r#"<div style="position:absolute;inset:0;background:{GRADIENT}"></div>"#
        ),
        Class::Text => {
            (0..20)
                .map(|i| {
                    format!(
                        "<div style=\"position:absolute;left:0;top:{}px;width:100%;height:17px;white-space:nowrap;overflow:visible\">The quick brown fox jumps over the lazy dog. line {i:02}</div>",
                        i * 17
                    )
                })
                .collect()
        }
        Class::Image => format!(
            r#"
            <img src="{png}" width="72" height="40" style="position:absolute;left:18px;top:12px">
            <img src="{png}" width="72" height="40" style="position:absolute;left:96px;top:86px">
            <img src="{png}" width="72" height="40" style="position:absolute;left:40px;top:186px">
            <div style="position:absolute;left:18px;top:250px;width:150px;height:70px;
                        background-image:url('{png}');background-repeat:repeat;
                        background-size:72px 40px"></div>
            "#
        ),
        Class::Clipping => format!(
            r#"
            <div class="block clip" style="top:20px;height:110px">
                <div class="inner" style="background:#2f6f9a"></div>
                <div class="inner" style="position:absolute;top:40px;left:8px;width:120px;height:60px;
                            background-image:url('{png}');background-repeat:repeat"></div>
                <p style="position:absolute;top:8px;left:8px">clipped text row</p>
            </div>
            <div class="block" style="top:160px;height:100px;background:#8ac4e8;
                        clip-path:inset(12px 20px 16px 4px)">
                <div class="inner" style="background:#c45a3a"></div>
                <p style="position:absolute;top:36px;left:6px">clip-path text</p>
            </div>
            "#
        ),
        Class::BoxShadow => format!(
            r#"
            <div class="block shadow" style="top:20px;height:52px"></div>
            <div class="block shadow" style="top:120px;height:52px;background:#f4c542"></div>
            <div class="block shadow" style="top:220px;height:52px;background:#f4c542"></div>
            "#
        ),
        Class::BoxShadowSoft => format!(
            r#"
            <div class="block" style="top:20px;height:48px;background:#f4c542;border-radius:6px;
                        box-shadow: 0 10px 40px rgba(10, 20, 40, 0.7)"></div>
            <div class="block" style="top:140px;height:48px;background:#f4c542;border-radius:6px;
                        box-shadow: 0 10px 40px rgba(10, 20, 40, 0.7)"></div>
            <div class="block" style="top:260px;height:48px;background:#f4c542;border-radius:6px;
                        box-shadow: 0 10px 40px rgba(10, 20, 40, 0.7)"></div>
            "#
        ),
        Class::Filter => format!(
            r#"
            <div class="block" style="top:20px;height:90px;background:#2f6f9a">
                <p style="position:absolute;top:30px;left:8px">filtered text</p>
            </div>
            <div class="block fx" style="top:140px;height:90px;background:#f4c542"></div>
            <div class="block fx" style="top:250px;height:70px;background:#8ac4e8">
                <p style="position:absolute;top:24px;left:8px">blurred row</p>
            </div>
            "#
        ),
        Class::RootSolid => String::new(),
        Class::RootGradientDoc => String::new(),
        Class::RootGradientFixed => String::new(),
        Class::BodyGradientFixed => String::new(),
        Class::FixedPosition => format!(
            r#"
            <div style="position:fixed;left:22px;top:24px;width:140px;height:96px;
                        background:{GRADIENT};border:2px solid #333">
                <p style="position:absolute;top:34px;left:8px">pinned row</p>
            </div>
            "#
        ),
    };
    let html_style = match class {
        Class::RootSolid => "html { background: #123456; }".to_string(),
        Class::RootGradientDoc => {
            format!("html {{ background: {GRADIENT}; }}")
        }
        Class::RootGradientFixed => {
            format!("html {{ background: {GRADIENT}; background-attachment: fixed; }}")
        }
        Class::BodyGradientFixed => {
            format!(
                "html {{ background: transparent; }} body {{ background: {GRADIENT}; background-attachment: fixed; }}"
            )
        }
        _ => String::new(),
    };
    format!(
        r#"<!doctype html><html><head><style>{style} {html_style}</style></head><body>{body}</body></html>"#
    )
}

fn open_document(class: Class, scale: f64) -> BaseDocument {
    let config = DocumentConfig {
        viewport: Some(Viewport::new(
            u32::from(WIDTH),
            u32::from(HEIGHT),
            scale as f32,
            ColorScheme::Light,
        )),
        net_provider: Some(Arc::new(DataUriNetProvider)),
        ..Default::default()
    };
    let mut doc: BaseDocument = HtmlDocument::from_html(&fixture_html(class), config).into_inner();
    doc.resolve(0.0);
    doc
}

fn document_physical_height(doc: &BaseDocument, scale: f64) -> u16 {
    let css = doc
        .try_root_element()
        .map(|root| f64::from(root.final_layout().size.height))
        .unwrap_or(DOC_CSS_HEIGHT)
        .max(DOC_CSS_HEIGHT);
    let phys = (css * scale).ceil().max(f64::from(HEIGHT));
    assert!(
        phys <= f64::from(u16::MAX),
        "document scene height exceeds u16: {phys}"
    );
    phys as u16
}

fn set_scroll(doc: &mut BaseDocument, scroll_phys: i32, scale: f64) {
    let css = f64::from(scroll_phys) / scale;
    doc.set_viewport_scroll(blitz_dom::Point { x: 0.0, y: css });
    doc.resolve(0.0);
}

/// Current product path: viewport-space scene, zero origin.
fn render_legacy(doc: &mut BaseDocument, scale: f64, scroll_phys: i32) -> Pixmap {
    set_scroll(doc, scroll_phys, scale);
    let mut painter =
        anyrender_vello_cpu::VelloCpuScenePainter::new(WIDTH, HEIGHT);
    blitz_paint::paint_scene(&mut painter, doc, scale, u32::from(WIDTH), u32::from(HEIGHT), 0, 0);
    painter.finish()
}

/// Translate every recorded command by `dy` physical pixels.
fn translate_scene(scene: &mut anyrender::Scene, dy: f64) {
    use anyrender::recording::RenderCommand;
    for command in &mut scene.commands {
        match command {
            RenderCommand::PushLayer(cmd) => {
                cmd.transform = cmd.transform.then_translate((0.0, dy).into());
            }
            RenderCommand::PushClipLayer(cmd) => {
                cmd.transform = cmd.transform.then_translate((0.0, dy).into());
            }
            RenderCommand::PopLayer => {}
            RenderCommand::Stroke(cmd) => {
                cmd.transform = cmd.transform.then_translate((0.0, dy).into());
            }
            RenderCommand::Fill(cmd) => {
                cmd.transform = cmd.transform.then_translate((0.0, dy).into());
            }
            RenderCommand::GlyphRun(cmd) => {
                cmd.transform = cmd.transform.then_translate((0.0, dy).into());
            }
            RenderCommand::BoxShadow(cmd) => {
                cmd.transform = cmd.transform.then_translate((0.0, dy).into());
            }
        }
    }
}

fn crop_rows(source: &Pixmap, top: u16, height: u16) -> Pixmap {
    let stride = usize::from(WIDTH) * 4;
    let start = usize::from(top) * stride;
    let end = start + usize::from(height) * stride;
    let mut out = Pixmap::new(WIDTH, height);
    out.data_as_u8_slice_mut()
        .copy_from_slice(&source.data_as_u8_slice()[start..end]);
    out
}

/// Canonical path: record the real Blitz scene, translate it into document
/// coordinates, rasterize a tile-aligned viewport band with a signed scene
/// origin, then copy out the requested rows.
fn render_canonical(
    doc: &mut BaseDocument,
    scale: f64,
    scroll_phys: i32,
    doc_phys: u16,
) -> Pixmap {
    set_scroll(doc, scroll_phys, scale);
    let aligned = scroll_phys & !3;
    let sub = (scroll_phys - aligned) as u16;
    let band_height = HEIGHT + sub;

    let mut scene = anyrender::Scene::new();
    blitz_paint::paint_scene(
        &mut scene,
        doc,
        scale,
        u32::from(WIDTH),
        u32::from(HEIGHT),
        0,
        0,
    );
    translate_scene(&mut scene, f64::from(scroll_phys));

    let mut painter = anyrender_vello_cpu::VelloCpuScenePainter::with_scene_size(
        WIDTH,
        doc_phys,
        (WIDTH, band_height),
    );
    painter.append_scene(scene, Default::default());
    let band = painter.finish_with_scene_origin((0, -aligned));
    crop_rows(&band, sub, HEIGHT)
}

#[derive(Clone, Copy, Debug, Default)]
struct Drift {
    compared_rows: usize,
    differing_pixels: usize,
    max_delta: u8,
}

impl Drift {
    fn add(&mut self, other: Drift) {
        self.compared_rows += other.compared_rows;
        self.differing_pixels += other.differing_pixels;
        self.max_delta = self.max_delta.max(other.max_delta);
    }
}

fn compare_pixels(a: &[u8], b: &[u8], drift: &mut Drift) {
    debug_assert_eq!(a.len(), b.len());
    for (left, right) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
        if left != right {
            drift.differing_pixels += 1;
            let delta = left
                .iter()
                .zip(right)
                .map(|(l, r)| l.abs_diff(*r))
                .max()
                .unwrap_or(0);
            drift.max_delta = drift.max_delta.max(delta);
        }
    }
}

/// Compare target rows that show the same physical document row. `seal` rows
/// next to either frame's target edge are skipped: those pixels depend on the
/// framebuffer boundary (culling and kernel clipping), so an exact reuse path
/// must re-render them as a seal band rather than copy them.
fn compare_document_rows(
    a: &Pixmap,
    scroll_a: i32,
    b: &Pixmap,
    scroll_b: i32,
    seal: usize,
) -> Drift {
    let first_doc_row = scroll_a.max(scroll_b) + seal as i32;
    let last_doc_row = scroll_a.min(scroll_b) + i32::from(HEIGHT) - seal as i32;
    let stride = usize::from(WIDTH) * 4;
    let mut drift = Drift::default();
    let mut doc_row = first_doc_row;
    while doc_row < last_doc_row {
        let row_a = (doc_row - scroll_a) as usize * stride;
        let row_b = (doc_row - scroll_b) as usize * stride;
        compare_pixels(
            &a.data_as_u8_slice()[row_a..row_a + stride],
            &b.data_as_u8_slice()[row_b..row_b + stride],
            &mut drift,
        );
        drift.compared_rows += 1;
        doc_row += 1;
    }
    drift
}

fn compare_full_frames(a: &Pixmap, b: &Pixmap) -> Drift {
    let mut drift = Drift::default();
    let stride = usize::from(WIDTH) * 4;
    for row in 0..usize::from(HEIGHT) {
        let start = row * stride;
        compare_pixels(
            &a.data_as_u8_slice()[start..start + stride],
            &b.data_as_u8_slice()[start..start + stride],
            &mut drift,
        );
        drift.compared_rows += 1;
    }
    drift
}

#[derive(Clone, Debug, PartialEq)]
enum UnsafeReason {
    ViewportAttachedBackground { node: NodeId, tag: String },
    FixedOrStickyPosition { node: NodeId, tag: String, position: String },
    FilterEffect { node: NodeId, tag: String, property: String },
    GradientPaint { node: NodeId, tag: String, property: String },
    MaskImage { node: NodeId, tag: String },
    ShadowExtent { node: NodeId, tag: String, max_px: f64 },
}

/// Conservative eligibility test built only from existing resolved-style
/// metadata (`BaseDocument::resolved_style_value`). Any hit routes the frame to
/// the existing full-paint path.
fn detect_unsafe(doc: &BaseDocument, scale: f64) -> Vec<UnsafeReason> {
    let mut reasons = Vec::new();
    for (id, node) in doc.tree().iter() {
        let Some(element) = node.element_data() else {
            continue;
        };
        let tag = element.name.local.to_string();
        let style = |prop: &str| doc.resolved_style_value(id, prop);

        let background_image = style("background-image");
        if background_image != "none" && !background_image.is_empty() {
            if background_image.contains("gradient") {
                reasons.push(UnsafeReason::GradientPaint {
                    node: id,
                    tag: tag.clone(),
                    property: "background-image".to_string(),
                });
            }
            let attachment = style("background-attachment");
            if attachment
                .split(',')
                .any(|value| value.trim() == "fixed")
            {
                reasons.push(UnsafeReason::ViewportAttachedBackground {
                    node: id,
                    tag: tag.clone(),
                });
            }
        }

        let position = style("position");
        if matches!(position.trim(), "fixed" | "sticky") {
            reasons.push(UnsafeReason::FixedOrStickyPosition {
                node: id,
                tag: tag.clone(),
                position,
            });
        }

        for property in ["filter", "backdrop-filter"] {
            let value = style(property);
            if !value.is_empty() && value != "none" {
                reasons.push(UnsafeReason::FilterEffect {
                    node: id,
                    tag: tag.clone(),
                    property: property.to_string(),
                });
            }
        }

        let mask = style("mask-image");
        if !mask.is_empty() && mask != "none" {
            reasons.push(UnsafeReason::MaskImage {
                node: id,
                tag: tag.clone(),
            });
        }

        // Conservative shadow seal bound. `box-shadow` serializes to
        // `<color> <x> <y> <blur> <spread>`. A seal must cover the vertical
        // effect extent; fall back when it exceeds the fixed 32-row budget.
        let shadow = style("box-shadow");
        if !shadow.is_empty() && shadow != "none" {
            let max_px = shadow
                .split_whitespace()
                .filter_map(|token| token.strip_suffix("px"))
                .filter_map(|number| number.parse::<f64>().ok())
                .map(f64::abs)
                .fold(0.0f64, f64::max);
            if max_px * scale > 32.0 {
                reasons.push(UnsafeReason::ShadowExtent {
                    node: id,
                    tag: tag.clone(),
                    max_px,
                });
            }
        }
    }
    reasons
}

fn reason_label(reason: &UnsafeReason) -> String {
    match reason {
        UnsafeReason::ViewportAttachedBackground { tag, .. } => {
            format!("viewport-background({tag})")
        }
        UnsafeReason::FixedOrStickyPosition { tag, position, .. } => {
            format!("position:{position}({tag})")
        }
        UnsafeReason::FilterEffect { tag, property, .. } => {
            format!("{property}({tag})")
        }
        UnsafeReason::GradientPaint { tag, property, .. } => {
            format!("{property}:gradient({tag})")
        }
        UnsafeReason::MaskImage { tag, .. } => format!("mask-image({tag})"),
        UnsafeReason::ShadowExtent { tag, max_px, .. } => {
            format!("shadow-extent:{max_px}px({tag})")
        }
    }
}

fn median_duration(mut samples: Vec<Duration>) -> Duration {
    samples.sort_unstable();
    samples[samples.len() / 2]
}


fn main() {
    println!("# Canonical-origin through Blitz paint (glisk-2hp.19.10)");
    println!();
    println!(
        "viewport {WIDTH}x{HEIGHT} physical px, document {DOC_CSS_HEIGHT} CSS px, scrolls {SCROLLS_PHYS:?} physical"
    );
    println!();
    println!("Feature `vello-filters`: {}", cfg!(feature = "vello-filters"));
    println!();

    let mut failures = 0usize;

    for &scale in &SCALES {
        let doc_phys = {
            let doc = open_document(Class::Text, scale);
            document_physical_height(&doc, scale)
        };
        println!(
            "## scale {scale}x (document {doc_phys} physical px, {} vello rows)",
            doc_phys.div_ceil(4)
        );
        println!();
        println!(
            "| class | legacy same-row drift | canonical same-row drift | canonical vs legacy full frame | interior seal rows | detector | conservative verdict |"
        );
        println!("|---|---:|---:|---:|---:|---|---|");
        for class in Class::ALL {
            let mut doc = open_document(class, scale);
            let doc_phys = document_physical_height(&doc, scale);
            let reasons = detect_unsafe(&doc, scale);
            let detector = if reasons.is_empty() {
                "eligible".to_string()
            } else {
                reasons
                    .iter()
                    .map(reason_label)
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join(", ")
            };

            let mut legacy_frames = Vec::new();
            let mut canonical_frames = Vec::new();
            for &scroll in &SCROLLS_PHYS {
                legacy_frames.push(render_legacy(&mut doc, scale, scroll));
                canonical_frames.push(render_canonical(&mut doc, scale, scroll, doc_phys));
            }

            let mut legacy_drift = Drift::default();
            let mut canonical_drift = Drift::default();
            let mut cross = Drift::default();
            for i in 0..SCROLLS_PHYS.len() {
                for j in (i + 1)..SCROLLS_PHYS.len() {
                    legacy_drift.add(compare_document_rows(
                        &legacy_frames[i],
                        SCROLLS_PHYS[i],
                        &legacy_frames[j],
                        SCROLLS_PHYS[j],
                        0,
                    ));
                    canonical_drift.add(compare_document_rows(
                        &canonical_frames[i],
                        SCROLLS_PHYS[i],
                        &canonical_frames[j],
                        SCROLLS_PHYS[j],
                        0,
                    ));
                }
                cross.add(compare_full_frames(&legacy_frames[i], &canonical_frames[i]));
            }

            // Smallest fixed edge seal that makes every retained interior row
            // byte-identical. Pairs whose whole overlap fits inside the seal are
            // covered by the freshly rendered band and are not counted.
            let mut minimal_seal = None;
            for seal in [0usize, 1, 2, 4, 8, 16, 24, 32, 48, 64, 96] {
                let mut drift = Drift::default();
                for i in 0..SCROLLS_PHYS.len() {
                    for j in (i + 1)..SCROLLS_PHYS.len() {
                        drift.add(compare_document_rows(
                            &canonical_frames[i],
                            SCROLLS_PHYS[i],
                            &canonical_frames[j],
                            SCROLLS_PHYS[j],
                            seal,
                        ));
                    }
                }
                if drift.compared_rows > 0 && drift.differing_pixels == 0 {
                    minimal_seal = Some(seal);
                    break;
                }
            }
            // Conservative adoption verdict. Style-gated content falls back.
            // Otherwise only a tile-aligned scene origin (scroll % 4 == 0)
            // with a small edge seal is proven to preserve legacy output.
            let mut aligned_safe = false;
            let mut aligned_cross = 0usize;
            let mut aligned_seal = None;
            if reasons.is_empty() {
                let scrolls = [0i32, 16, 36, 64, 96];
                let mut aligned = Vec::new();
                for &scroll in &scrolls {
                    aligned.push(render_canonical(&mut doc, scale, scroll, doc_phys));
                }
                let mut drift = Drift::default();
                let mut cross_aligned = Drift::default();
                for i in 0..scrolls.len() {
                    for j in (i + 1)..scrolls.len() {
                        drift.add(compare_document_rows(
                            &aligned[i],
                            scrolls[i],
                            &aligned[j],
                            scrolls[j],
                            0,
                        ));
                    }
                    let legacy = render_legacy(&mut doc, scale, scrolls[i]);
                    cross_aligned.add(compare_full_frames(&legacy, &aligned[i]));
                }
                aligned_cross = cross_aligned.differing_pixels;
                for seal in [0usize, 1, 2, 4, 8, 16] {
                    let mut sealed = Drift::default();
                    for i in 0..scrolls.len() {
                        for j in (i + 1)..scrolls.len() {
                            sealed.add(compare_document_rows(
                                &aligned[i],
                                scrolls[i],
                                &aligned[j],
                                scrolls[j],
                                seal,
                            ));
                        }
                    }
                    if sealed.compared_rows > 0 && sealed.differing_pixels == 0 {
                        aligned_seal = Some(seal);
                        break;
                    }
                }
                aligned_safe = aligned_cross == 0 && aligned_seal.is_some();
            }
            let verdict = if !reasons.is_empty() {
                "fallback (style)".to_string()
            } else if aligned_safe {
                match aligned_seal {
                    Some(0) => "safe @ scroll%4==0".to_string(),
                    Some(seal) => format!("safe @ scroll%4==0 + {seal}px seal"),
                    None => unreachable!(),
                }
            } else if aligned_cross > 0 {
                "fallback (legacy change)".to_string()
            } else {
                "fallback (seal > budget)".to_string()
            };
            let pass = verdict != "FAIL";
            if !pass {
                failures += 1;
            }
            println!(
                "| {} | {} px | {} px (delta <= {}) | {} px (delta <= {}) | {} | {} | {} |",
                class.name(),
                legacy_drift.differing_pixels,
                canonical_drift.differing_pixels,
                canonical_drift.max_delta,
                cross.differing_pixels,
                cross.max_delta,
                minimal_seal
                    .map(|seal| seal.to_string())
                    .unwrap_or_else(|| ">96".to_string()),
                &detector,
                verdict
            );
        }
        println!();
    }

    println!("## tile-alignment probe (canonical vs legacy full frame)");
    println!();
    println!("| scale | class | max cross diff, scroll % 4 == 0 | max cross diff, scroll % 4 != 0 |");
    println!("|---|---|---:|---:|");
    for &scale in &SCALES {
        for class in [Class::Text, Class::Image, Class::Clipping, Class::BoxShadow, Class::BoxShadowSoft, Class::RootSolid, Class::Gradient] {
            let mut doc = open_document(class, scale);
            let doc_phys = document_physical_height(&doc, scale);
            let mut aligned_max = 0usize;
            let mut unaligned_max = 0usize;
            for scroll in [0i32, 4, 8, 16, 32, 64, 96, 13, 37, 61, 97] {
                let legacy = render_legacy(&mut doc, scale, scroll);
                let canonical = render_canonical(&mut doc, scale, scroll, doc_phys);
                let diff = compare_full_frames(&legacy, &canonical).differing_pixels;
                if scroll % 4 == 0 {
                    aligned_max = aligned_max.max(diff);
                } else {
                    unaligned_max = unaligned_max.max(diff);
                }
            }
            println!("| {scale}x | {} | {aligned_max} px | {unaligned_max} px |", class.name());
        }
    }
    println!();

    println!("## tile-aligned reuse probe (scrolls % 4 == 0)");
    println!();
    println!("| scale | class | legacy same-row drift | canonical same-row drift | interior seal rows | canonical vs legacy full frame | detector |");
    println!("|---|---|---:|---:|---:|---:|---|");
    for &scale in &SCALES {
        for class in [Class::Text, Class::Image, Class::Clipping, Class::BoxShadow, Class::BoxShadowSoft, Class::RootSolid, Class::Gradient] {
            let mut doc = open_document(class, scale);
            let doc_phys = document_physical_height(&doc, scale);
            let reasons = detect_unsafe(&doc, scale);
            let detector = if reasons.is_empty() { "eligible".to_string() } else {
                reasons.iter().map(reason_label).collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")
            };
            let scrolls = [0i32, 16, 36, 64, 96];
            let mut legacy = Vec::new();
            let mut canonical = Vec::new();
            for &scroll in &scrolls {
                legacy.push(render_legacy(&mut doc, scale, scroll));
                canonical.push(render_canonical(&mut doc, scale, scroll, doc_phys));
            }
            let mut legacy_drift = Drift::default();
            let mut canonical_drift = Drift::default();
            let mut cross = Drift::default();
            for i in 0..scrolls.len() {
                for j in (i+1)..scrolls.len() {
                    legacy_drift.add(compare_document_rows(&legacy[i], scrolls[i], &legacy[j], scrolls[j], 0));
                    canonical_drift.add(compare_document_rows(&canonical[i], scrolls[i], &canonical[j], scrolls[j], 0));
                }
                cross.add(compare_full_frames(&legacy[i], &canonical[i]));
            }
            let mut minimal_seal = None;
            for seal in [0usize, 1, 2, 4, 8, 16, 24, 32, 48, 64] {
                let mut drift = Drift::default();
                for i in 0..scrolls.len() {
                    for j in (i+1)..scrolls.len() {
                        drift.add(compare_document_rows(&canonical[i], scrolls[i], &canonical[j], scrolls[j], seal));
                    }
                }
                if drift.compared_rows > 0 && drift.differing_pixels == 0 { minimal_seal = Some(seal); break; }
            }
            println!("| {scale}x | {} | {} px | {} px | {} | {} px | {} |",
                class.name(), legacy_drift.differing_pixels, canonical_drift.differing_pixels,
                minimal_seal.map(|s| s.to_string()).unwrap_or_else(|| ">64".to_string()),
                cross.differing_pixels, &detector);
        }
    }
    println!();

    println!("## cost and bounds");
    println!();
    println!(
        "| scale | doc px | raster target | band overhead | scene row state | legacy paint median | canonical paint median | detector median |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|");
    for &scale in &SCALES {
        let mut doc = open_document(Class::Text, scale);
        let doc_phys = document_physical_height(&doc, scale);
        let row_state = vello_cpu::estimated_scene_row_state_bytes(doc_phys);

        let mut legacy_samples = Vec::new();
        let mut canonical_samples = Vec::new();
        let mut detector_samples = Vec::new();
        for _ in 0..TIMING_ITERATIONS {
            let start = Instant::now();
            let _ = render_legacy(&mut doc, scale, 37);
            legacy_samples.push(start.elapsed());

            let start = Instant::now();
            let _ = render_canonical(&mut doc, scale, 37, doc_phys);
            canonical_samples.push(start.elapsed());

            let start = Instant::now();
            let _ = detect_unsafe(&doc, scale);
            detector_samples.push(start.elapsed());
        }

        println!(
            "| {scale}x | {doc_phys} | {} B | {} B | {} B | {:.3} ms | {:.3} ms | {:.3} ms |",
            usize::from(WIDTH) * usize::from(HEIGHT) * 4,
            3 * usize::from(WIDTH) * 4,
            row_state,
            median_duration(legacy_samples).as_secs_f64() * 1000.0,
            median_duration(canonical_samples).as_secs_f64() * 1000.0,
            median_duration(detector_samples).as_secs_f64() * 1000.0,
        );
    }
    println!();

    println!("## u16 scene-height cap");
    println!();
    println!("| scale | max canonical CSS height |");
    println!("|---|---:|");
    for &scale in &SCALES {
        println!(
            "| {scale}x | {:.0} CSS px |",
            f64::from(u16::MAX) / scale
        );
    }
    println!();

    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    let maxrss = unsafe {
        if libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) == 0 {
            usage.assume_init().ru_maxrss as u64
        } else {
            0
        }
    };
    println!("peak process RSS: {maxrss} B");
    println!();

    if failures > 0 {
        eprintln!("{failures} class/scale rows failed the acceptance matrix");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_rows_selects_the_requested_band() {
        let mut source = Pixmap::new(WIDTH, 8);
        let stride = usize::from(WIDTH) * 4;
        for row in 0..8usize {
            for byte in &mut source.data_as_u8_slice_mut()[row * stride..(row + 1) * stride] {
                *byte = row as u8;
            }
        }
        let cropped = crop_rows(&source, 3, 2);
        assert_eq!(cropped.data_as_u8_slice()[..stride], vec![3u8; stride]);
        assert_eq!(
            cropped.data_as_u8_slice()[stride..],
            vec![4u8; stride]
        );
    }

    #[test]
    fn translating_a_scene_moves_every_command() {
        use anyrender::PaintScene;
        use vello_cpu::kurbo::Rect;
        use vello_cpu::peniko::Color;

        let mut scene = anyrender::Scene::new();
        scene.fill(
            vello_cpu::peniko::Fill::NonZero,
            Default::default(),
            Color::from_rgb8(1, 2, 3),
            None,
            &Rect::new(0.0, 0.0, 10.0, 10.0),
        );
        translate_scene(&mut scene, 7.0);
        match &scene.commands[0] {
            anyrender::recording::RenderCommand::Fill(cmd) => {
                let origin = cmd.transform * vello_cpu::kurbo::Point::new(0.0, 0.0);
                assert_eq!(origin.y, 7.0);
            }
            other => panic!("expected fill, got {other:?}"),
        }
    }

    #[test]
    fn detector_flags_viewport_attached_gradient_background() {
        let doc = open_document(Class::RootGradientFixed, 1.0);
        let reasons = detect_unsafe(&doc, 1.0);
        assert!(
            reasons
                .iter()
                .any(|reason| matches!(reason, UnsafeReason::ViewportAttachedBackground { .. }))
        );
        assert!(
            reasons
                .iter()
                .any(|reason| matches!(reason, UnsafeReason::GradientPaint { .. }))
        );
    }

    #[test]
    fn canonical_text_rows_are_exact_at_tile_aligned_scrolls() {
        for &scale in &SCALES {
            let mut doc = open_document(Class::Text, scale);
            let doc_phys = document_physical_height(&doc, scale);
            let scrolls = [0i32, 16, 36];
            let frames: Vec<Pixmap> = scrolls
                .iter()
                .map(|&scroll| render_canonical(&mut doc, scale, scroll, doc_phys))
                .collect();
            for i in 0..frames.len() {
                for j in (i + 1)..frames.len() {
                    let drift = compare_document_rows(
                        &frames[i],
                        scrolls[i],
                        &frames[j],
                        scrolls[j],
                        0,
                    );
                    assert_eq!(
                        drift.differing_pixels, 0,
                        "scale {scale} text rows {i}/{j}: {drift:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn aligned_safe_classes_match_legacy_and_each_other() {
        for &scale in &SCALES {
            for class in [Class::Text, Class::Image, Class::Clipping, Class::RootSolid] {
                let mut doc = open_document(class, scale);
                let doc_phys = document_physical_height(&doc, scale);
                let legacy0 = render_legacy(&mut doc, scale, 0);
                let legacy16 = render_legacy(&mut doc, scale, 16);
                let canonical0 = render_canonical(&mut doc, scale, 0, doc_phys);
                let canonical16 = render_canonical(&mut doc, scale, 16, doc_phys);
                assert_eq!(
                    compare_full_frames(&legacy0, &canonical0).differing_pixels,
                    0,
                    "{} {scale}x scroll 0 cross",
                    class.name()
                );
                assert_eq!(
                    compare_full_frames(&legacy16, &canonical16).differing_pixels,
                    0,
                    "{} {scale}x scroll 16 cross",
                    class.name()
                );
                assert_eq!(
                    compare_document_rows(&canonical0, 0, &canonical16, 16, 0).differing_pixels,
                    0,
                    "{} {scale}x aligned same-row",
                    class.name()
                );
            }
        }
    }

    #[test]
    fn detector_flags_filters_and_large_shadows() {
        let filter = open_document(Class::Filter, 1.0);
        assert!(detect_unsafe(&filter, 1.0)
            .iter()
            .any(|reason| matches!(reason, UnsafeReason::FilterEffect { .. })));
        let shadow = open_document(Class::BoxShadowSoft, 1.0);
        assert!(detect_unsafe(&shadow, 1.0)
            .iter()
            .any(|reason| matches!(reason, UnsafeReason::ShadowExtent { .. })));
    }

    #[test]
    fn detector_flags_body_fixed_background() {
        let doc = open_document(Class::BodyGradientFixed, 1.0);
        assert!(detect_unsafe(&doc, 1.0)
            .iter()
            .any(|reason| matches!(reason, UnsafeReason::ViewportAttachedBackground { .. })));
    }

    #[test]
    fn detector_flags_fixed_position() {
        let doc = open_document(Class::FixedPosition, 1.0);
        assert!(detect_unsafe(&doc, 1.0).iter().any(|reason| matches!(
            reason,
            UnsafeReason::FixedOrStickyPosition { position, .. } if position == "fixed"
        )));
    }

    #[test]
    fn detector_allows_plain_text() {
        let doc = open_document(Class::Text, 1.0);
        assert!(detect_unsafe(&doc, 1.0).is_empty());
    }
}
