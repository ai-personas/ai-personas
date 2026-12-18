//! Pure-Rust interactive SPICE circuit topology parser, schematic layout engine,
//! and vector schematic canvas.
//!
//! Parses SPICE netlists (continuation `+` lines, `*` / `;` comments, `.subckt`,
//! `.model`, `.tran`/`.ac`/`.dc`/`.op`/`.param`/`.meas`, and elements `R C L D Q M J
//! V I E F G H K X S W`), builds a node-connectivity graph with ground and supply
//! rail classification, computes a clean left-to-right signal-flow schematic layout,
//! and renders electrical symbols interactively with `egui::Painter`.

mod layout;
mod model;
mod parse;
mod symbols;
mod view;

use super::RendererRegistry;
use std::sync::Arc;

use view::SpiceCircuitRenderer;

/// Register `SpiceCircuitRenderer` into the given `RendererRegistry`.
pub fn register(registry: &mut RendererRegistry) {
    registry.register(Arc::new(SpiceCircuitRenderer::new()));
}
