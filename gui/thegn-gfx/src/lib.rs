//! thegn's GPU renderer (wgpu), shared by the desktop, web and mobile shells.
//!
//! The shape, outside in:
//!
//! - [`Scene`] — retained display lists keyed by [`ListId`] (a chrome zone or
//!   a pane): quads, glyphs, a clip and a generation counter. Pure CPU data.
//! - [`TextSystem`] — the shaping seam; [`CosmicText`] implements it over
//!   cosmic-text with bundled and native system fonts, rasterising into the
//!   [`GlyphAtlas`].
//! - [`GridRenderer`] — a terminal [`GridSource`] into one pane list, with a
//!   shape cache, run-length backgrounds and row-level damage.
//! - [`Renderer`] — uploads only what changed (`prepare`, planned by the
//!   GPU-free [`upload::UploadTracker`]) and encodes the frame in one pass
//!   (`render`) into a [`SurfaceTarget`] or an [`OffscreenTarget`].
//! - [`pacing`] — when to present and with which present mode;
//!   [`stats`] — a cheap rolling frame-stats recorder.
//!
//! Nothing in this crate depends on a windowing library: surfaces come from
//! any raw-window-handle window. The loop discipline (redraw only on damage)
//! lives in the shell; this crate's job is to make an unchanged list free.

pub mod anim;
pub mod atlas;
pub mod boxdraw;
#[cfg(feature = "cpu")]
pub mod cpu;
pub mod gpu;
pub mod grid;
pub mod pacing;
pub mod renderer;
pub mod sample;
pub mod scene;
pub mod shaders;
pub mod stats;
pub mod text;
pub mod upload;

pub use atlas::{
    ATLAS_MAX_SIZE, ATLAS_SIZE, AtlasPage, AtlasRegion, AtlasSlot, AtlasStats, GlyphAtlas,
    MAX_UPLOAD_STRIPS, RowSet,
};
pub use gpu::{
    AcquireFailure, GfxError, Gpu, GpuHealth, GpuOptions, OFFSCREEN_FORMAT, OffscreenTarget,
    RenderTarget, SoftwarePolicy, SurfaceFrame, SurfaceTarget, create_surface,
};
pub use grid::{
    Cell, CellExtra, CellRange, CellWidth, CursorShape, GridCursor, GridRenderer, GridSource,
    GridStats, HighlightKind, HighlightStyle, RowDamage, UnderlineStyle, cursor_text_color,
    selection_ranges,
};
pub use pacing::{FramePacer, LatencyMode, Pace, Urgency, Visibility};
pub use renderer::{DEFAULT_TEXT_CONTRAST, PrepareStats, RenderStats, Renderer};
pub use scene::{
    CellGlyph, CellLayer, CellQuad, Channel, DisplayList, GlyphInstance, GridGeometry, ListId,
    ListUniform, QuadInstance, Rect, Rgba, Scene,
};
pub use stats::{FrameRecorder, FrameSummary, FrameWork};
#[cfg(not(target_arch = "wasm32"))]
pub use text::SystemFonts;
pub use text::{
    CosmicText, DecorationMetrics, FontFamily, LineMetrics, SUBPIXEL_STEPS, ShapedText, TextStyle,
    TextSystem, split_subpixel,
};

/// Re-exported so shells name the same wgpu version.
pub use wgpu;
