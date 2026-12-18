//! Dedicated Unified & Git Diff / Patch parser and virtualized renderer.
//!
//! Exposes `DiffView` directly (including `DiffView::from_aligned_lines` for
//! `file_history/view.rs`) and registers `DiffRenderer` (`builtin.diff`, score 92).

mod layout;
mod parse;
mod view;

use super::RendererRegistry;
use std::sync::Arc;

pub use parse::is_unified_diff;
pub use view::DiffView;
use view::DiffRenderer;

const MAX_DISPLAY_LINE_BYTES: usize = 4096;

/// Register `DiffRenderer` (`builtin.diff`).
pub fn register(reg: &mut RendererRegistry) {
    reg.register(Arc::new(DiffRenderer::new()));
}
