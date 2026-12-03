//! Explicit-geometry viewport painting, scrolling, and resize anchoring.
//!
//! The viewport owns one live [`BaseDocument`]. It paints only the visible
//! rectangle at a bounded physical size, clamps vertical scroll to the
//! document range, and anchors a resize to the top visible content block so
//! the reading position survives reflow. Focus, open disclosures, and every
//! other DOM state stay on the same live document because nothing here
//! rebuilds it.
//!
//! Geometry is passed in explicitly (physical pixels, scale, and the derived
//! CSS viewport). Wiring code maps the terminal owner's `Geometry` into this
//! API; tests can exercise painting and scrolling without a terminal.
//!
//! Integration note: this module is not wired into `src/main.rs` yet. See
//! `docs/viewport.md` for the exact calls the wiring bead adds.
//!
//! # Incremental scroll strips
//!
//! [`Viewport::paint_scroll_strip`] records the full-viewport vector scene at
//! the new scroll position and replays it into a strip-sized raster, so the
//! strip's pixels are bit-identical to that rectangle of a fresh full frame.
//! Reconstructing a whole frame from *shifted previous pixels* plus the strip
//! additionally requires the rasterizer to be invariant under an integer
//! translation of the framebuffer. The Vello CPU backend used here is not for
//! arbitrary content: glyph coverage, gradients, and effects can change by one
//! 8-bit level when the same drawing command is rasterized at a different
//! absolute y (measured on macOS at 1x/1.5x/2x). `tests/renderer_translation.rs`
//! isolates the primitive behavior.
//!
//! The drift is inside Vello's paint sampling, not in this module's crop or
//! transform: a bare `vello_cpu` rect filled with the fixture's fractional
//! `linear-gradient(160deg, ...)` and translated by an integer likewise differs
//! by one level (`tests/renderer_translation.rs`). Re-expressing the gradient to
//! sample directly in device space and switching to `RenderMode::OptimizeQuality`
//! both leave a residual.
//!
//! The strip path therefore uses the vendored opt-in signed scene origin
//! (`VelloCpuScenePainter::with_scene_size` plus `finish_with_scene_origin`):
//! the full-viewport scene is recorded once at the new scroll position and the
//! strip is a bounded crop that samples scene rows directly. Sampling stays in
//! scene coordinates for every origin, including sub-tile and fractional-scale
//! origins, so the strip is the same pixels as the matching rows of
//! [`Viewport::paint`].
//!
//! The canonical crop only makes the *strip* exact. Reusing retained pixels
//! additionally requires every visible document row to keep its pixels when the
//! document scrolls. Resolved-style eligibility rejects content measured unsafe
//! in `glisk-2hp.19.10`: filters and backdrop filters, gradients, box shadows,
//! non-solid root/body viewport backgrounds, viewport-attached/fixed/sticky
//! content, fixed-height text that can paint overflow, and every painted text
//! node (glyph coverage moves by one level with absolute position), pending
//! resources, and animation. Clipping, images, SVG, curves, transforms, and
//! partial alpha are limited to tile-aligned scroll pairs; off-grid retained rows
//! fall back with [`StripFallback::UnprovenSampling`]. Only flat axis-aligned
//! solid fills and borders stay eligible at arbitrary origins. Ineligible
//! documents keep the full-frame oracle.
//!
//! A canonical document-coordinate tile store was prototyped as the remaining
//! principled option: render each fixed-height tile at `tile_top` and composite
//! the viewport from cached tile rows. It can make strip reconstruction exact
//! relative to a tile-composited frame with bounded tile memory, but it is not a
//! drop-in fit here. Rendering a tile at its own origin culls content above the
//! tile, so a box-shadow or filter that bleeds across a boundary is lost (a
//! simple 64px-tile fixture lost 6,237 pixels below the boundary). Padding every
//! tile with enough context to cover arbitrary CSS effects is unbounded, grows
//! the raster past the strip, and shifts the absolute origin, which produced 402
//! one-level differences from the current direct frame in the 1x graphics
//! fixture. Adopting it would also redefine the full-frame oracle globally and
//! require an effect-aware padding/eligibility policy, so it belongs to a larger
//! architectural decision rather than this strip bead.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Duration;

use anyrender::PaintScene;
use anyrender_vello_cpu::VelloCpuScenePainter;
use blitz_dom::{BaseDocument, NodeId};
use blitz_traits::shell::{ColorScheme, Viewport as BlitzViewport};
use vello_cpu::{Pixels, peniko::ImageAlphaType};

/// Smallest physical raster edge accepted for painting.
pub const MIN_RASTER_EDGE: u32 = 2;
/// Provisional v0 raster cap from `FEASIBILITY.md`.
pub const MAX_RASTER_PIXELS: u32 = 8_388_608;
/// Provisional v0 encoded PNG cap from `FEASIBILITY.md`.
pub const MAX_PNG_BYTES: usize = 4 * 1024 * 1024;

/// Physical, CSS, and scale budgets for one viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewportLimits {
    pub max_raster_pixels: u32,
    pub max_png_bytes: usize,
}

impl Default for ViewportLimits {
    fn default() -> Self {
        Self {
            max_raster_pixels: MAX_RASTER_PIXELS,
            max_png_bytes: MAX_PNG_BYTES,
        }
    }
}

/// Rejection reason for a physical raster before any allocation.
#[derive(Clone, Debug, PartialEq)]
pub enum GeometryProblem {
    /// A raster edge is zero.
    Empty { width: u32, height: u32 },
    /// A raster edge is below [`MIN_RASTER_EDGE`].
    TooSmall {
        width: u32,
        height: u32,
        minimum: u32,
    },
    /// A raster edge cannot be represented by the painter's `u16` surface.
    DimensionTooLarge { width: u32, height: u32 },
    /// Physical pixels exceed the configured cap.
    RasterBudget {
        width: u32,
        height: u32,
        pixels: u64,
        limit: u32,
    },
    /// Scale is not finite and positive.
    InvalidScale { scale: f64 },
    /// Derived CSS viewport is not finite and positive.
    InvalidCss { css_width: f64, css_height: f64 },
}

impl std::fmt::Display for GeometryProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty { width, height } => {
                write!(f, "empty raster {width}x{height}")
            }
            Self::TooSmall {
                width,
                height,
                minimum,
            } => write!(
                f,
                "raster {width}x{height} is below the {minimum}px minimum edge"
            ),
            Self::DimensionTooLarge { width, height } => {
                write!(f, "raster {width}x{height} exceeds the u16 surface limit")
            }
            Self::RasterBudget {
                width,
                height,
                pixels,
                limit,
            } => write!(
                f,
                "raster {width}x{height} ({pixels} pixels) exceeds {limit} pixels"
            ),
            Self::InvalidScale { scale } => write!(f, "invalid device scale {scale}"),
            Self::InvalidCss {
                css_width,
                css_height,
            } => write!(f, "invalid CSS viewport {css_width}x{css_height}"),
        }
    }
}

impl std::error::Error for GeometryProblem {}

/// Validated explicit geometry: physical raster, derived CSS viewport, scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewGeometry {
    physical_width: u32,
    physical_height: u32,
    css_width: f64,
    css_height: f64,
    scale: f64,
}

impl ViewGeometry {
    /// Validate every dimension before a frame allocation.
    pub fn new(
        physical_width: u32,
        physical_height: u32,
        scale: f64,
        limits: &ViewportLimits,
    ) -> Result<Self, GeometryProblem> {
        if physical_width == 0 || physical_height == 0 {
            return Err(GeometryProblem::Empty {
                width: physical_width,
                height: physical_height,
            });
        }
        if physical_width < MIN_RASTER_EDGE || physical_height < MIN_RASTER_EDGE {
            return Err(GeometryProblem::TooSmall {
                width: physical_width,
                height: physical_height,
                minimum: MIN_RASTER_EDGE,
            });
        }
        if physical_width > u32::from(u16::MAX) || physical_height > u32::from(u16::MAX) {
            return Err(GeometryProblem::DimensionTooLarge {
                width: physical_width,
                height: physical_height,
            });
        }
        let pixels = u64::from(physical_width) * u64::from(physical_height);
        if pixels > u64::from(limits.max_raster_pixels) {
            return Err(GeometryProblem::RasterBudget {
                width: physical_width,
                height: physical_height,
                pixels,
                limit: limits.max_raster_pixels,
            });
        }
        if !scale.is_finite() || scale <= 0.0 {
            return Err(GeometryProblem::InvalidScale { scale });
        }
        let blitz_scale = scale as f32;
        if !blitz_scale.is_finite() || blitz_scale <= 0.0 {
            return Err(GeometryProblem::InvalidScale { scale });
        }
        let css_width = f64::from(physical_width) / scale;
        let css_height = f64::from(physical_height) / scale;
        if !css_width.is_finite()
            || !css_height.is_finite()
            || css_width <= 0.0
            || css_height <= 0.0
        {
            return Err(GeometryProblem::InvalidCss {
                css_width,
                css_height,
            });
        }
        Ok(Self {
            physical_width,
            physical_height,
            css_width,
            css_height,
            scale,
        })
    }

    pub fn physical_size(self) -> (u32, u32) {
        (self.physical_width, self.physical_height)
    }

    pub fn css_size(self) -> (f64, f64) {
        (self.css_width, self.css_height)
    }

    pub fn scale(self) -> f64 {
        self.scale
    }

    fn blitz(self) -> BlitzViewport {
        BlitzViewport::new(
            self.physical_width,
            self.physical_height,
            self.scale as f32,
            ColorScheme::Dark,
        )
    }
}

/// One encoded viewport frame.
#[derive(Clone, Debug)]
pub struct Frame {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Physical pixels in the raster before encoding.
    pub pixels: u64,
    pub scale: f64,
    /// CSS scroll offset painted into this frame.
    pub scroll_y: f64,
    /// Document revision this frame was painted from. A strip request against a
    /// frame from another revision must fall back to a full paint.
    pub revision: u64,
    /// Identity of the document the frame was painted from.
    pub document_id: usize,
    /// Opaque stamp of the resolved layout and loaded image data. Two frames of
    /// the same revision with different stamps saw different content.
    pub content_stamp: u64,
}

/// One full-viewport frame as straight RGB or RGBA planes.
///
/// This is the exact-pixel transport input: the same pixels that
/// [`Frame::png`] encodes, without paying PNG encode in the common path. The
/// caller chooses zlib RGB/RGBA or encodes the PNG fallback.
#[derive(Clone, Debug)]
pub struct SurfaceFrame {
    /// Straight, un-premultiplied 3 or 4 channel pixels, row-major.
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// 3 for opaque RGB8, 4 for straight RGBA8.
    pub channels: u8,
    /// Physical pixels in the raster.
    pub pixels: u64,
    pub scale: f64,
    /// CSS scroll offset painted into this frame.
    pub scroll_y: f64,
    pub revision: u64,
    pub document_id: usize,
    pub content_stamp: u64,
}

impl SurfaceFrame {
    /// Encode the same pixels as a PNG for diagnostics and the fallback path.
    pub fn png(&self) -> Result<Vec<u8>, PaintError> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, self.width, self.height);
            encoder.set_color(if self.channels == 3 {
                png::ColorType::Rgb
            } else {
                png::ColorType::Rgba
            });
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder
                .write_header()
                .map_err(|err| PaintError::Encode(format!("{err:?}")))?;
            writer
                .write_image_data(&self.data)
                .map_err(|err| PaintError::Encode(format!("{err:?}")))?;
        }
        Ok(out)
    }
}

/// Paint result: one straight-pixel surface or an explicit skip.
#[derive(Debug)]
pub enum SurfaceOutcome {
    Surface(SurfaceFrame),
    Skipped(SkipReason),
}

/// The newly exposed rows produced by [`Viewport::paint_scroll_strip`].
#[derive(Clone, Debug)]
pub struct StripFrame {
    /// Encoded strip, exactly the destination rectangle of new content.
    pub png: Vec<u8>,
    /// Physical strip width (equal to the viewport raster width).
    pub width: u32,
    /// Physical strip height.
    pub height: u32,
    /// Physical pixel count of the strip raster.
    pub pixels: u64,
    /// Physical destination x of the strip, always 0.
    pub dest_x: u32,
    /// Physical destination y of the strip (top when scrolling up, bottom when
    /// scrolling down).
    pub dest_y: u32,
    /// Signed physical shift of retained content: positive when content moved
    /// toward the top (the caller scrolled down). Retained rows are copied from
    /// `src_y = dest_y + delta_y`.
    pub delta_y: i32,
    pub scale: f64,
    /// CSS scroll offset painted into the strip.
    pub scroll_y: f64,
    pub revision: u64,
}

/// Why the strip path declined to produce a strip. The caller must paint a full
/// frame instead; the viewport state is unchanged.
#[derive(Clone, Debug, PartialEq)]
pub enum StripFallback {
    /// Geometry or document state prevents painting at all.
    Skipped(SkipReason),
    /// The supplied frame was painted at another size or scale.
    GeometryChanged,
    /// The document was mutated, resized, animated, or relaid out since the
    /// supplied frame.
    ContentChanged,
    /// CSS animations, transitions, canvases, or scroll animations are active.
    Animating,
    /// Critical resources (stylesheets) are still loading.
    PendingResources,
    /// Resolved style pins content to the viewport, so retained pixels would not
    /// describe the new frame.
    ViewportPinned {
        node: NodeId,
        property: &'static str,
    },
    /// Resolved style uses content whose retained pixels are not proven safe.
    ///
    /// The full frame stays the oracle: gradients, filters, shadows, and
    /// unproven paint overflow all keep the document on [`Viewport::paint`].
    UnprovenContent {
        node: NodeId,
        property: &'static str,
    },
    /// The document paints text, clipping, images, curves, or other sampled
    /// content and the scroll moved off the renderer's 4-row tile grid.
    ///
    /// A legacy full frame can change glyph and edge coverage by one level when
    /// the tile phase changes. The canonical scene crop fixes the strip, but
    /// retained rows were rasterized at the previous phase, so only tile-aligned
    /// scroll pairs are proven exact.
    UnprovenSampling { previous_y: f64, target_y: f64 },
    /// The physical shift is not a whole number of pixels.
    NonIntegralShift { delta: f64 },
    /// The scroll position did not move by a whole physical pixel.
    ZeroShift,
    /// The shift is at least one full viewport height.
    ShiftTooLarge { delta: i64, height: u32 },
}

impl std::fmt::Display for StripFallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Skipped(reason) => reason.fmt(f),
            Self::GeometryChanged => f.write_str("frame geometry or scale changed"),
            Self::ContentChanged => f.write_str("document content changed since the frame"),
            Self::Animating => f.write_str("animations are active"),
            Self::PendingResources => f.write_str("critical resources are pending"),
            Self::ViewportPinned { node, property } => write!(
                f,
                "node {node:?} is pinned to the viewport by resolved {property}"
            ),
            Self::UnprovenContent { node, property } => write!(
                f,
                "node {node:?} has {property} content whose retained pixels are not proven safe"
            ),
            Self::UnprovenSampling {
                previous_y,
                target_y,
            } => write!(
                f,
                "physical scroll {previous_y} -> {target_y} is off the 4-row sampling grid"
            ),
            Self::NonIntegralShift { delta } => {
                write!(f, "physical shift {delta} is not a whole pixel")
            }
            Self::ZeroShift => f.write_str("scroll position did not shift a whole pixel"),
            Self::ShiftTooLarge { delta, height } => {
                write!(f, "physical shift {delta} spans the {height}px viewport")
            }
        }
    }
}

impl std::error::Error for StripFallback {}

/// Result of [`Viewport::paint_scroll_strip`].
#[derive(Debug)]
pub enum StripOutcome {
    Strip(StripFrame),
    Fallback(StripFallback),
}

/// Why a paint was skipped instead of allocating a raster.
#[derive(Clone, Debug, PartialEq)]
pub enum SkipReason {
    /// No valid geometry is currently available.
    NoGeometry,
    /// The last geometry was rejected; painting waits for a valid one.
    Geometry(GeometryProblem),
    /// The document has no root element to paint.
    EmptyDocument,
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoGeometry => f.write_str("no viewport geometry"),
            Self::Geometry(problem) => problem.fmt(f),
            Self::EmptyDocument => f.write_str("document has no root element"),
        }
    }
}

/// Paint result: either one bounded PNG frame or an explicit skip.
#[derive(Debug)]
pub enum PaintOutcome {
    Frame(Frame),
    Skipped(SkipReason),
}

/// Failure after a valid raster was allocated.
#[derive(Debug)]
pub enum PaintError {
    /// The encoded PNG exceeded the configured frame budget.
    PngBudget { limit: usize, observed: usize },
    /// The PNG encoder failed.
    Encode(String),
    /// The opt-in scene-origin crop rejected the bounded target.
    SceneOrigin(String),
}

impl std::fmt::Display for PaintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PngBudget { limit, observed } => write!(
                f,
                "encoded frame is {observed} bytes, above the {limit}-byte cap"
            ),
            Self::Encode(detail) => write!(f, "PNG encode failed: {detail}"),
            Self::SceneOrigin(detail) => write!(f, "scene-origin crop failed: {detail}"),
        }
    }
}

impl std::error::Error for PaintError {}

/// A block visible at the top of the viewport.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VisibleBlock {
    pub node: NodeId,
    /// Document-relative CSS top of the block.
    pub top: f64,
    /// `scroll_y - top`; negative when the block starts below the viewport top.
    pub offset: f64,
}

/// Stable resize anchor captured before reflow.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anchor {
    /// Top visible content block, if the document has one.
    pub block: Option<NodeId>,
    /// Nearest surviving preceding heading, used if `block` disappears.
    pub heading: Option<NodeId>,
    /// Signed CSS offset from the block top to the viewport top.
    pub offset: f64,
    /// The viewport was at the bottom; keep it at the bottom after reflow.
    pub at_bottom: bool,
}

/// Reading position expressed with author-supplied HTML ids.
///
/// Reloading the file replaces the document, so DOM-local [`NodeId`]s from the
/// previous revision must never be reused. This anchor records the nearest
/// surviving `id` on the visible block or its containing section, a preceding
/// heading id as a fallback, and the previous scroll offset for the final
/// deterministic clamp.
#[derive(Clone, Debug, PartialEq)]
pub struct AuthorAnchor {
    /// Nearest author `id` on the visible block or one of its ancestors.
    pub block_id: Option<String>,
    /// Signed offset from that id's document top to the viewport top.
    pub block_offset: f64,
    /// Nearest preceding heading block's author id, if any.
    pub heading_id: Option<String>,
    /// Scroll offset before the reload, used when no id survives.
    pub scroll_y: f64,
    /// The reader was at the end; keep the new document at its end.
    pub at_bottom: bool,
}

/// Result of restoring an [`AuthorAnchor`] on a fresh revision.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AuthorRestoreInfo {
    pub scroll_y: f64,
    pub anchored: bool,
    pub used_heading_fallback: bool,
}

/// Nearest author-supplied id on `node` or one of its ancestors.
pub fn author_id(document: &BaseDocument, node: NodeId) -> Option<String> {
    document.node_chain(node).into_iter().find_map(|id| {
        let node = document.get_node(id)?;
        let value = node.attr(blitz_dom::local_name!("id"))?;
        (!value.is_empty()).then(|| value.to_string())
    })
}

/// The element's own non-empty `id` attribute, without walking ancestors.
pub fn own_id(node: &blitz_dom::Node) -> Option<&str> {
    node.attr(blitz_dom::local_name!("id"))
        .filter(|value| !value.is_empty())
}

/// Result of applying a valid resize.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResizeInfo {
    pub scroll_y: f64,
    pub max_scroll: f64,
    pub anchored: bool,
    /// The block disappeared and the preceding heading was used.
    pub used_heading_fallback: bool,
}

/// Resize outcome: applied, or skipped while geometry is invalid.
#[derive(Clone, Debug, PartialEq)]
pub enum ResizeOutcome {
    Applied(ResizeInfo),
    Skipped(GeometryProblem),
}

#[derive(Clone, Copy, Debug)]
struct Block {
    node: NodeId,
    top: f64,
    height: f64,
    heading: bool,
}

/// One live document plus viewport state.
pub struct Viewport {
    document: BaseDocument,
    animation_time: Duration,
    geometry: Option<ViewGeometry>,
    problem: Option<GeometryProblem>,
    pending_anchor: Option<Anchor>,
    scroll_y: f64,
    limits: ViewportLimits,
    /// Monotonic stamp for anything that can change what a frame would paint
    /// without a scroll: mutations, resizes, animation clock advances.
    revision: u64,
}

impl Viewport {
    /// Attach a live document and apply `width`x`height` at `scale`.
    ///
    /// Invalid or tiny geometry leaves the viewport without a raster: every
    /// paint is skipped until a later [`Viewport::resize`] supplies valid
    /// geometry. The document is never rebuilt.
    pub fn new(document: BaseDocument, width: u32, height: u32, scale: f64) -> Self {
        let mut viewport = Self {
            scroll_y: document.viewport_scroll().y,
            document,
            animation_time: Duration::ZERO,
            geometry: None,
            problem: None,
            pending_anchor: None,
            limits: ViewportLimits::default(),
            revision: 0,
        };
        match ViewGeometry::new(width, height, scale, &viewport.limits) {
            Ok(geometry) => {
                viewport.geometry = Some(geometry);
                viewport.apply_geometry(geometry);
                viewport.set_scroll(viewport.scroll_y);
            }
            Err(problem) => viewport.problem = Some(problem),
        }
        viewport
    }

    /// Override raster and encoded-frame budgets.
    pub fn with_limits(mut self, limits: ViewportLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn document(&self) -> &BaseDocument {
        &self.document
    }

    /// Mutable access for the pager's DOM actions (focus, disclosures, links).
    /// Reflow state is retained; call [`Viewport::resize`] after a mutation
    /// that changes layout, or let the next paint resolve it.
    ///
    /// Every mutation bumps the frame revision, which is what makes incremental
    /// scroll strips fall back to a full paint after a DOM change.
    pub fn document_mut(&mut self) -> &mut BaseDocument {
        self.revision = self.revision.wrapping_add(1);
        &mut self.document
    }

    pub fn advance_animation(&mut self, elapsed: Duration) {
        self.animation_time += elapsed;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Monotonic revision of the document and viewport state.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn resolve(&mut self) {
        self.document.resolve(self.animation_time.as_secs_f64());
    }

    pub fn is_animating(&self) -> bool {
        self.document.is_animating()
    }

    pub fn limits(&self) -> ViewportLimits {
        self.limits
    }

    pub fn geometry(&self) -> Option<ViewGeometry> {
        self.geometry
    }

    /// Current CSS vertical scroll offset.
    pub fn scroll_y(&self) -> f64 {
        self.scroll_y
    }

    /// Maximum CSS vertical scroll offset for the current layout.
    pub fn max_scroll(&mut self) -> f64 {
        match self.geometry {
            Some(geometry) => {
                self.resolve();
                self.max_scroll_for(geometry)
            }
            None => 0.0,
        }
    }

    /// Scroll by a CSS-pixel delta, clamped to the document range.
    pub fn scroll_by(&mut self, delta_css: f64) -> bool {
        if !delta_css.is_finite() {
            return false;
        }
        let target = self.scroll_y + delta_css;
        self.scroll_to(target)
    }

    /// Scroll by whole or fractional CSS viewport heights.
    pub fn scroll_page(&mut self, pages: f64) -> bool {
        let Some(geometry) = self.geometry else {
            return false;
        };
        if !pages.is_finite() {
            return false;
        }
        self.scroll_by(geometry.css_height * pages)
    }

    pub fn scroll_home(&mut self) -> bool {
        self.scroll_to(0.0)
    }

    pub fn scroll_end(&mut self) -> bool {
        let target = self.max_scroll();
        self.scroll_to(target)
    }

    /// Scroll so the viewport top sits at `target_css`, clamped.
    pub fn scroll_to(&mut self, target_css: f64) -> bool {
        if !target_css.is_finite() {
            return false;
        }
        let Some(geometry) = self.geometry else {
            return false;
        };
        self.resolve();
        self.set_scroll(target_css.clamp(0.0, self.max_scroll_for(geometry)))
    }

    /// Resize and anchor to the currently visible block.
    pub fn resize(&mut self, width: u32, height: u32, scale: f64) -> ResizeOutcome {
        let anchor = self.pending_anchor.take().or_else(|| self.capture_anchor());
        self.resize_with_anchor(width, height, scale, anchor)
    }

    /// Resize with an already captured anchor.
    ///
    /// A caller that mutates the DOM between capture and reflow (for example
    /// removing content) passes the captured value here so the fallback policy
    /// can run. Invalid geometry stores the anchor until a valid resize.
    pub fn resize_with_anchor(
        &mut self,
        width: u32,
        height: u32,
        scale: f64,
        anchor: Option<Anchor>,
    ) -> ResizeOutcome {
        let geometry = match ViewGeometry::new(width, height, scale, &self.limits) {
            Ok(geometry) => geometry,
            Err(problem) => {
                self.revision = self.revision.wrapping_add(1);
                self.pending_anchor = anchor;
                self.geometry = None;
                self.problem = Some(problem.clone());
                return ResizeOutcome::Skipped(problem);
            }
        };
        self.revision = self.revision.wrapping_add(1);
        self.geometry = Some(geometry);
        self.problem = None;
        self.pending_anchor = None;
        self.apply_geometry(geometry);
        let info = self.apply_anchor(anchor, geometry);
        ResizeOutcome::Applied(info)
    }

    /// Capture the top visible content block and its offset for a later reflow.
    pub fn capture_anchor(&mut self) -> Option<Anchor> {
        let geometry = self.geometry?;
        self.resolve();
        let blocks = collect_blocks(&self.document);
        let selected = self.select_visible_block(&blocks)?;
        let index = blocks
            .iter()
            .position(|block| block.node == selected.node)?;
        let heading = blocks[..index]
            .iter()
            .rev()
            .find(|block| block.heading)
            .map(|block| block.node);
        let max_scroll = self.max_scroll_for(geometry);
        Some(Anchor {
            block: Some(selected.node),
            heading,
            offset: self.scroll_y - selected.top,
            at_bottom: max_scroll > 0.0 && self.scroll_y >= max_scroll - 0.5,
        })
    }

    /// Capture the reading position using author ids for a document reload.
    pub fn capture_author_anchor(&mut self) -> Option<AuthorAnchor> {
        let geometry = self.geometry?;
        self.resolve();
        let blocks = collect_blocks(&self.document);
        let selected = self.select_visible_block(&blocks)?;
        let index = blocks
            .iter()
            .position(|block| block.node == selected.node)?;
        let block_id = author_id(&self.document, selected.node);
        let block_offset = block_id
            .as_deref()
            .and_then(|id| self.document.get_element_by_id(id))
            .and_then(|node| document_top(&self.document, node))
            .map_or(selected.offset, |top| self.scroll_y - top);
        let heading_id = blocks[..index]
            .iter()
            .rev()
            .find(|block| block.heading)
            .and_then(|block| author_id(&self.document, block.node));
        let max_scroll = self.max_scroll_for(geometry);
        Some(AuthorAnchor {
            block_id,
            block_offset,
            heading_id,
            scroll_y: self.scroll_y,
            at_bottom: max_scroll > 0.0 && self.scroll_y >= max_scroll - 0.5,
        })
    }

    /// Restore an author-id anchor on this (fresh) document.
    ///
    /// The visible block id wins, then the preceding heading id, then the
    /// previous numeric offset. An at-bottom anchor always wins and returns to
    /// the new document's end.
    pub fn restore_author_anchor(&mut self, anchor: &AuthorAnchor) -> AuthorRestoreInfo {
        let Some(geometry) = self.geometry else {
            return AuthorRestoreInfo {
                scroll_y: self.scroll_y,
                anchored: false,
                used_heading_fallback: false,
            };
        };
        self.resolve();
        let max_scroll = self.max_scroll_for(geometry);
        let mut target = self.scroll_y;
        let mut anchored = false;
        let mut used_heading_fallback = false;

        if anchor.at_bottom {
            target = max_scroll;
            anchored = true;
        } else {
            if let Some(id) = anchor.block_id.as_deref()
                && let Some(node) = self.document.get_element_by_id(id)
                && let Some(top) = document_top(&self.document, node)
            {
                target = top + anchor.block_offset;
                anchored = true;
            }
            if !anchored
                && let Some(id) = anchor.heading_id.as_deref()
                && let Some(node) = self.document.get_element_by_id(id)
                && let Some(top) = document_top(&self.document, node)
            {
                target = top;
                anchored = true;
                used_heading_fallback = true;
            }
            if !anchored {
                target = anchor.scroll_y;
            }
        }

        let target = if target.is_finite() {
            target.clamp(0.0, max_scroll)
        } else {
            0.0
        };
        self.set_scroll(target);
        AuthorRestoreInfo {
            scroll_y: self.scroll_y,
            anchored,
            used_heading_fallback,
        }
    }

    /// The top visible content block for the current layout.
    pub fn visible_block(&mut self) -> Option<VisibleBlock> {
        self.geometry?;
        self.resolve();
        let blocks = collect_blocks(&self.document);
        self.select_visible_block(&blocks)
    }

    /// Paint the current viewport into one bounded PNG.
    pub fn paint(&mut self) -> Result<PaintOutcome, PaintError> {
        let Some(geometry) = self.geometry else {
            return Ok(PaintOutcome::Skipped(
                self.problem
                    .clone()
                    .map(SkipReason::Geometry)
                    .unwrap_or(SkipReason::NoGeometry),
            ));
        };
        // Re-validate the stored geometry against the current limits: a caller
        // may tighten limits after construction, and allocation must still be
        // bounded by the policy in force now.
        let (width, height) = geometry.physical_size();
        let geometry = match ViewGeometry::new(width, height, geometry.scale, &self.limits) {
            Ok(geometry) => geometry,
            Err(problem) => {
                return Ok(PaintOutcome::Skipped(SkipReason::Geometry(problem)));
            }
        };
        if self.document.try_root_element().is_none() {
            return Ok(PaintOutcome::Skipped(SkipReason::EmptyDocument));
        }

        self.resolve();
        self.set_scroll(self.scroll_y.clamp(0.0, self.max_scroll_for(geometry)));

        let mut painter = VelloCpuScenePainter::new(width as u16, height as u16);
        blitz_paint::paint_scene(
            &mut painter,
            &mut self.document,
            geometry.scale,
            width,
            height,
            0,
            0,
        );
        let pixmap = painter.finish();
        let png = pixmap
            .into_png()
            .map_err(|err| PaintError::Encode(format!("{err:?}")))?;
        if png.len() > self.limits.max_png_bytes {
            return Err(PaintError::PngBudget {
                limit: self.limits.max_png_bytes,
                observed: png.len(),
            });
        }
        Ok(PaintOutcome::Frame(Frame {
            png,
            width,
            height,
            pixels: u64::from(width) * u64::from(height),
            scale: geometry.scale,
            scroll_y: self.scroll_y,
            revision: self.revision,
            document_id: self.document.id(),
            content_stamp: self.content_stamp(),
        }))
    }

    /// Paint the current viewport as straight RGB/RGBA without encoding PNG.
    ///
    /// The raster, scroll clamping, and resolved scene are identical to
    /// [`Viewport::paint`]; only the final pixel extraction differs. Opaque
    /// frames return three channels, transparent frames four.
    pub fn paint_surface(&mut self) -> Result<SurfaceOutcome, PaintError> {
        let Some(geometry) = self.geometry else {
            return Ok(SurfaceOutcome::Skipped(
                self.problem
                    .clone()
                    .map(SkipReason::Geometry)
                    .unwrap_or(SkipReason::NoGeometry),
            ));
        };
        let (width, height) = geometry.physical_size();
        let geometry = match ViewGeometry::new(width, height, geometry.scale, &self.limits) {
            Ok(geometry) => geometry,
            Err(problem) => {
                return Ok(SurfaceOutcome::Skipped(SkipReason::Geometry(problem)));
            }
        };
        if self.document.try_root_element().is_none() {
            return Ok(SurfaceOutcome::Skipped(SkipReason::EmptyDocument));
        }

        self.resolve();
        self.set_scroll(self.scroll_y.clamp(0.0, self.max_scroll_for(geometry)));

        let mut painter = VelloCpuScenePainter::new(width as u16, height as u16);
        blitz_paint::paint_scene(
            &mut painter,
            &mut self.document,
            geometry.scale,
            width,
            height,
            0,
            0,
        );
        let (data, channels) = match painter.finish().try_take_rgb8(ImageAlphaType::Alpha) {
            Pixels::Rgb8(data) => (data, 3),
            Pixels::Rgba8(data) => (data, 4),
        };
        Ok(SurfaceOutcome::Surface(SurfaceFrame {
            data,
            width,
            height,
            channels,
            pixels: u64::from(width) * u64::from(height),
            scale: geometry.scale,
            scroll_y: self.scroll_y,
            revision: self.revision,
            document_id: self.document.id(),
            content_stamp: self.content_stamp(),
        }))
    }

    /// Paint only the rows a scroll of at most one viewport exposes.
    ///
    /// `previous` is the full [`Frame`] painted before the current scroll
    /// position was established. When the request is eligible the result is a
    /// strip-sized PNG and its physical destination rectangle; the caller copies
    /// the retained rows of `previous` and pastes the strip. When it is not, the
    /// caller must paint a full frame with [`Viewport::paint`].
    ///
    /// The scene is recorded once at full viewport size and cropped with the
    /// vendored signed scene origin, so strip rows are byte-identical to the
    /// same rows of a fresh full frame for any physical origin. Retained pixels
    /// are the hard part: [`StripFallback`] keeps the full-frame oracle for
    /// content whose pixels were measured to move with the scroll position.
    ///
    /// The strip is recorded as a full-viewport vector scene at the new scroll
    /// position and replayed into a strip-sized raster, so fixed/sticky rules,
    /// backgrounds, clipping, and effects keep their full-viewport semantics.
    /// Eligibility rejects anything whose retained pixels would be wrong.
    pub fn paint_scroll_strip(&mut self, previous: &Frame) -> Result<StripOutcome, PaintError> {
        let Some(geometry) = self.geometry else {
            return Ok(StripOutcome::Fallback(StripFallback::Skipped(
                self.problem
                    .clone()
                    .map(SkipReason::Geometry)
                    .unwrap_or(SkipReason::NoGeometry),
            )));
        };
        let (width, height) = geometry.physical_size();
        let geometry = match ViewGeometry::new(width, height, geometry.scale, &self.limits) {
            Ok(geometry) => geometry,
            Err(problem) => {
                return Ok(StripOutcome::Fallback(StripFallback::Skipped(
                    SkipReason::Geometry(problem),
                )));
            }
        };
        if self.document.try_root_element().is_none() {
            return Ok(StripOutcome::Fallback(StripFallback::Skipped(
                SkipReason::EmptyDocument,
            )));
        }
        if previous.width != width || previous.height != height || previous.scale != geometry.scale
        {
            return Ok(StripOutcome::Fallback(StripFallback::GeometryChanged));
        }

        self.resolve();
        self.set_scroll(self.scroll_y.clamp(0.0, self.max_scroll_for(geometry)));

        if previous.revision != self.revision
            || previous.document_id != self.document.id()
            || previous.content_stamp != self.content_stamp()
        {
            return Ok(StripOutcome::Fallback(StripFallback::ContentChanged));
        }
        if self.document.has_pending_critical_resources() {
            return Ok(StripOutcome::Fallback(StripFallback::PendingResources));
        }
        if self.is_animating() {
            return Ok(StripOutcome::Fallback(StripFallback::Animating));
        }
        let delta = (self.scroll_y - previous.scroll_y) * geometry.scale;
        if !delta.is_finite() || (delta - delta.round()).abs() > 1e-6 {
            return Ok(StripOutcome::Fallback(StripFallback::NonIntegralShift {
                delta,
            }));
        }
        let delta = delta.round() as i64;
        if delta == 0 {
            return Ok(StripOutcome::Fallback(StripFallback::ZeroShift));
        }
        if delta.unsigned_abs() >= u64::from(height) {
            return Ok(StripOutcome::Fallback(StripFallback::ShiftTooLarge {
                delta,
                height,
            }));
        }

        if let Some(unsafe_content) = self.unsafe_reuse_content() {
            return Ok(StripOutcome::Fallback(unsafe_content));
        }

        let previous_y = previous.scroll_y * geometry.scale;
        let target_y = self.scroll_y * geometry.scale;
        if self.requires_tile_alignment() && delta.rem_euclid(4) != 0 {
            return Ok(StripOutcome::Fallback(StripFallback::UnprovenSampling {
                previous_y,
                target_y,
            }));
        }

        // Bounded raster: the strip is exactly the newly exposed rows, so the
        // allocation never exceeds the full frame it replaces.
        let strip_height = delta.unsigned_abs() as u32;
        let strip_top = if delta > 0 { height - strip_height } else { 0 };

        let mut scene = anyrender::Scene::new();
        blitz_paint::paint_scene(
            &mut scene,
            &mut self.document,
            geometry.scale,
            width,
            height,
            0,
            0,
        );
        // The recorded scene is in full-viewport physical pixels at the new
        // scroll position. Crop the newly exposed rows with a signed scene
        // origin instead of translating the commands: paint sampling stays in
        // scene coordinates, so the strip equals those rows of a fresh full
        // frame for every origin, including sub-tile and fractional scales.
        let mut painter = VelloCpuScenePainter::with_scene_size(
            width as u16,
            height as u16,
            width as u16,
            strip_height as u16,
        )
        .map_err(|err| PaintError::SceneOrigin(format!("{err:?}")))?;
        // The scene is already in physical device space, so replay with an
        // identity transform. The `Default` value is `kurbo::Affine::IDENTITY`;
        // the concrete type comes from `append_scene`.
        painter.append_scene(scene, Default::default());
        let png = painter
            .finish_with_scene_origin((0, strip_top as i32))
            .map_err(|err| PaintError::SceneOrigin(format!("{err:?}")))?
            .into_png()
            .map_err(|err| PaintError::Encode(format!("{err:?}")))?;
        if png.len() > self.limits.max_png_bytes {
            return Err(PaintError::PngBudget {
                limit: self.limits.max_png_bytes,
                observed: png.len(),
            });
        }
        Ok(StripOutcome::Strip(StripFrame {
            png,
            width,
            height: strip_height,
            pixels: u64::from(width) * u64::from(strip_height),
            dest_x: 0,
            dest_y: strip_top,
            delta_y: delta as i32,
            scale: geometry.scale,
            scroll_y: self.scroll_y,
            revision: self.revision,
        }))
    }

    /// Opaque stamp over resolved layout, nested scroll offsets, and image data.
    ///
    /// The revision catches mutations made through this API; the stamp
    /// additionally catches layout or image changes that arrive during
    /// `resolve` (async image/font loads, scroll-driven reflow).
    fn content_stamp(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        let tree = self.document.tree();
        tree.len().hash(&mut hasher);
        for (id, node) in tree.iter() {
            id.as_u64().hash(&mut hasher);
            node.flags.is_in_document().hash(&mut hasher);
            // Only element-like nodes participate in layout; text and comment
            // nodes have no `layout_data`.
            if node.element_data().is_some() {
                let layout = node.final_layout();
                layout.size.width.to_bits().hash(&mut hasher);
                layout.size.height.to_bits().hash(&mut hasher);
                let position = node.absolute_position(0.0, 0.0);
                position.x.to_bits().hash(&mut hasher);
                position.y.to_bits().hash(&mut hasher);
                let scroll = node.scroll_offset();
                scroll.x.to_bits().hash(&mut hasher);
                scroll.y.to_bits().hash(&mut hasher);
            }
            if let Some(image) = node.element_data().and_then(|el| el.raster_image_data()) {
                image.width.hash(&mut hasher);
                image.height.hash(&mut hasher);
                image.data.id().hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    /// Resolved styles whose retained pixels are not proven safe to reuse.
    ///
    /// Querying the resolved style (not the stylesheet text) means `@media`,
    /// cascade winners, and `!important` are already applied. Style changes
    /// require [`Viewport::document_mut`], which bumps the revision, so the
    /// cache cannot go stale within a revision.
    ///
    /// Every rule here is a conservative full-frame fallback from the
    /// `glisk-2hp.19.10` matrix. The checks are content-based, not scroll-based,
    /// so a document is either eligible for its whole session or never.
    fn unsafe_reuse_content(&mut self) -> Option<StripFallback> {
        let nodes: Vec<(NodeId, bool, bool)> = self
            .document
            .tree()
            .iter()
            .filter(|(_, node)| {
                node.flags.is_in_document()
                    && node.element_data().is_some()
                    && node.primary_styles().is_some()
            })
            .map(|(id, node)| {
                let tag = node
                    .element_data()
                    .map(|element| element.name.local.as_ref())
                    .unwrap_or_default();
                (
                    id,
                    matches!(tag, "html" | "body"),
                    !node
                        .primary_styles()
                        .is_some_and(|styles| styles.get_position().height.is_auto()),
                )
            })
            .collect();
        for (id, viewport_root, fixed_height) in nodes {
            let position = self.document.resolved_style_value(id, "position");
            if position == "fixed" || position == "sticky" {
                return Some(StripFallback::ViewportPinned {
                    node: id,
                    property: "position",
                });
            }
            let attachment = self
                .document
                .resolved_style_value(id, "background-attachment");
            if attachment.contains("fixed") {
                return Some(StripFallback::ViewportPinned {
                    node: id,
                    property: "background-attachment",
                });
            }
            for property in ["filter", "backdrop-filter"] {
                let value = self.document.resolved_style_value(id, property);
                if is_present(&value) {
                    return Some(StripFallback::UnprovenContent { node: id, property });
                }
            }
            let mask = self.document.resolved_style_value(id, "mask-image");
            if is_present(&mask) {
                return Some(StripFallback::UnprovenContent {
                    node: id,
                    property: "mask-image",
                });
            }
            let background = self.document.resolved_style_value(id, "background-image");
            // The root/body background paints viewport-attached; anything other
            // than a solid color is target-row content. Gradients are unproven
            // anywhere because their sampling is not expressed in device space.
            if viewport_root && is_present(&background) {
                return Some(StripFallback::UnprovenContent {
                    node: id,
                    property: "viewport background",
                });
            }
            if background.contains("gradient") {
                return Some(StripFallback::UnprovenContent {
                    node: id,
                    property: "gradient background",
                });
            }
            let shadow = self.document.resolved_style_value(id, "box-shadow");
            if is_present(&shadow) {
                return Some(StripFallback::UnprovenContent {
                    node: id,
                    property: "box-shadow",
                });
            }
            // A fixed-height box with visible overflow can paint a wrapped line
            // outside its box. Blitz culls by the box/scrollable overflow, so the
            // same document row can change when the box crosses the edge.
            if fixed_height && self.paints_text(id) {
                let overflow = self.document.resolved_style_value(id, "overflow");
                if overflow.is_empty() || overflow.contains("visible") {
                    return Some(StripFallback::UnprovenContent {
                        node: id,
                        property: "paint overflow",
                    });
                }
            }
        }
        // Glyph coverage can move by one level when the same text is painted at a
        // different absolute position. The canonical crop cannot fix retained
        // rows that were rasterized by the previous full frame, so any painted
        // text keeps the full-frame oracle. Style gates above win so callers get
        // the most specific reason.
        if let Some(id) = self.painted_text_node() {
            return Some(StripFallback::UnprovenContent {
                node: id,
                property: "text",
            });
        }
        None
    }

    /// First non-whitespace text node that is actually rendered.
    fn painted_text_node(&self) -> Option<NodeId> {
        for (id, node) in self.document.tree().iter() {
            if !node.flags.is_in_document()
                || !node
                    .text_data()
                    .is_some_and(|text| !text.content.trim().is_empty())
            {
                continue;
            }
            let tag = node
                .parent
                .and_then(|parent| self.document.get_node(parent))
                .and_then(|parent| parent.element_data())
                .map(|element| element.name.local.as_ref())
                .unwrap_or_default();
            if !matches!(
                tag,
                "style" | "script" | "title" | "head" | "noscript" | "template"
            ) {
                return Some(id);
            }
        }
        None
    }

    fn paints_text(&self, id: NodeId) -> bool {
        let Some(node) = self.document.get_node(id) else {
            return false;
        };
        node.children.iter().any(|child| {
            self.document.get_node(*child).is_some_and(|node| {
                node.text_data()
                    .is_some_and(|text| !text.content.trim().is_empty())
                    || self.paints_text(*child)
            })
        })
    }

    /// Whether retained rows are only proven exact on the 4-row tile grid.
    ///
    /// `glisk-2hp.19.10` measured exact same-row pixels at tile-aligned scrolls
    /// for text, images, clipping, and solid backgrounds, and one-level drift
    /// off the grid. A document that paints only flat axis-aligned solid fills
    /// and borders is translation invariant and stays eligible at any origin.
    fn requires_tile_alignment(&self) -> bool {
        for (_, node) in self.document.tree().iter() {
            if !node.flags.is_in_document() {
                continue;
            }
            let Some(element) = node.element_data() else {
                continue;
            };
            // Undisplayed/styleless nodes cannot paint; querying their resolved
            // style would build a style context outside layout and panic.
            if node.primary_styles().is_none() {
                continue;
            }
            if matches!(
                element.name.local.as_ref(),
                "svg"
                    | "img"
                    | "canvas"
                    | "video"
                    | "iframe"
                    | "object"
                    | "embed"
                    | "picture"
                    | "foreignObject"
            ) {
                return true;
            }
            let id = node.id;
            if is_present(&self.document.resolved_style_value(id, "background-image")) {
                return true;
            }
            let overflow = self.document.resolved_style_value(id, "overflow");
            if !overflow.is_empty() && !overflow.contains("visible") {
                return true;
            }
            if is_present(&self.document.resolved_style_value(id, "transform")) {
                return true;
            }
            let opacity = self.document.resolved_style_value(id, "opacity");
            if !opacity.is_empty() && opacity != "1" {
                return true;
            }
            let radius = self.document.resolved_style_value(id, "border-radius");
            if has_nonzero_length(&radius) {
                return true;
            }
        }
        false
    }

    fn apply_geometry(&mut self, geometry: ViewGeometry) {
        self.document.set_viewport(geometry.blitz());
        self.resolve();
    }

    fn apply_anchor(&mut self, anchor: Option<Anchor>, geometry: ViewGeometry) -> ResizeInfo {
        let max_scroll = self.max_scroll_for(geometry);
        let mut target = self.scroll_y;
        let mut anchored = false;
        let mut used_heading_fallback = false;

        if let Some(anchor) = anchor {
            if anchor.at_bottom {
                target = max_scroll;
                anchored = true;
            } else if let Some(block) = anchor.block
                && let Some(top) = document_top(&self.document, block)
            {
                target = top + anchor.offset;
                anchored = true;
            } else if let Some(heading) = anchor.heading
                && let Some(top) = document_top(&self.document, heading)
            {
                target = top;
                anchored = true;
                used_heading_fallback = true;
            }
        }

        let target = if target.is_finite() {
            target.clamp(0.0, max_scroll)
        } else {
            0.0
        };
        self.set_scroll(target);
        ResizeInfo {
            scroll_y: self.scroll_y,
            max_scroll,
            anchored,
            used_heading_fallback,
        }
    }

    fn select_visible_block(&self, blocks: &[Block]) -> Option<VisibleBlock> {
        let scroll = self.scroll_y;
        let selected = blocks
            .iter()
            .find(|block| block.top + block.height > scroll + f64::EPSILON)
            .or_else(|| blocks.last())?;
        Some(VisibleBlock {
            node: selected.node,
            top: selected.top,
            offset: scroll - selected.top,
        })
    }

    fn max_scroll_for(&self, geometry: ViewGeometry) -> f64 {
        let Some(root) = self.document.try_root_element() else {
            return 0.0;
        };
        let layout = root.final_layout();
        let content_height = f64::from(
            layout
                .size
                .height
                .max(layout.scrollable_overflow_rect.bottom),
        );
        if !content_height.is_finite() {
            return 0.0;
        }
        (content_height - geometry.css_height).max(0.0)
    }

    fn set_scroll(&mut self, scroll: f64) -> bool {
        let scroll = if scroll.is_finite() {
            scroll.max(0.0)
        } else {
            0.0
        };
        let changed = (scroll - self.scroll_y).abs() > f64::EPSILON;
        self.scroll_y = scroll;
        self.document
            .set_viewport_scroll(blitz_dom::Point { x: 0.0, y: scroll });
        changed
    }
}

/// A resolved value that paints something beyond the element's own box.
fn is_present(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty() && value != "none"
}

/// Whether a resolved length list contains any non-zero `px` value.
fn has_nonzero_length(value: &str) -> bool {
    value
        .split_whitespace()
        .filter_map(|token| token.strip_suffix("px"))
        .filter_map(|number| number.parse::<f64>().ok())
        .any(|number| number.abs() > 0.0)
}

fn document_top(document: &BaseDocument, node: NodeId) -> Option<f64> {
    let node = document.get_node(node)?;
    if !node.flags.is_in_document() || node.parent.is_none() {
        return None;
    }
    Some(f64::from(node.absolute_position(0.0, 0.0).y))
}

fn collect_blocks(document: &BaseDocument) -> Vec<Block> {
    let Some(root) = document.try_root_element() else {
        return Vec::new();
    };
    let mut blocks = Vec::new();
    visit(document, root.id, &mut blocks);
    blocks
}

/// Post-order walk: a block is a leaf candidate, so a wrapper never competes
/// with the paragraph or heading it contains. Returns whether this subtree
/// contains a candidate.
fn visit(document: &BaseDocument, id: NodeId, blocks: &mut Vec<Block>) -> bool {
    let Some(node) = document.get_node(id) else {
        return false;
    };
    let children = node.children.clone();
    let mut child_block = false;
    for child in children {
        child_block |= visit(document, child, blocks);
    }

    let Some(tag) = node
        .element_data()
        .map(|element| element.name.local.as_ref())
    else {
        return false;
    };
    let candidate = is_block_tag(tag);
    if candidate && !child_block {
        let top = f64::from(node.absolute_position(0.0, 0.0).y);
        let height = f64::from(node.final_layout().size.height);
        if top.is_finite() && height.is_finite() {
            blocks.push(Block {
                node: id,
                top,
                height,
                heading: is_heading(tag),
            });
        }
    }
    candidate || child_block
}

fn is_heading(tag: &str) -> bool {
    matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

fn is_block_tag(tag: &str) -> bool {
    matches!(
        tag,
        "body"
            | "main"
            | "article"
            | "section"
            | "aside"
            | "header"
            | "footer"
            | "nav"
            | "div"
            | "p"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "li"
            | "dt"
            | "dd"
            | "ul"
            | "ol"
            | "pre"
            | "blockquote"
            | "figure"
            | "figcaption"
            | "table"
            | "caption"
            | "td"
            | "th"
            | "summary"
            | "details"
    )
}
