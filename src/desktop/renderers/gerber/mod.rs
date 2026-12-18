//! Pure-Rust interactive RS-274X Gerber & Excellon Drill parser and vector canvas renderer.
//!
//! Claims `format_id == "gerber"` and `"excellon"` in `RendererRegistry::standard()` so
//! File Desk, File History, Delta Stage, and any registry-driven preview render CAM layers
//! visually with role-aware PCB coloring instead of falling back to raw text.

mod model;
mod parse_excellon;
mod parse_gerber;
mod view;

use std::sync::Arc;

use super::RendererRegistry;

use view::GerberCanvasRenderer;

/// Register `GerberCanvasRenderer` into the given `RendererRegistry`.
pub fn register(registry: &mut RendererRegistry) {
    registry.register(Arc::new(GerberCanvasRenderer::new()));
}
