//! Syntect-powered syntax-highlighted code viewer and rich Markdown document renderer.
//!
//! Exposes `CodeView` directly so desktop surfaces (`artifacts.rs`,
//! `delivery_desk/preview.rs`, `html_view.rs`, `sqlite_view.rs`, `logic_trace`,
//! `notebook`) can embed cached, virtualized syntax-highlighted source plates
//! without duplicating state or lexing work.

mod code_view;
mod markdown_view;
pub(crate) mod syntax;

use super::RendererRegistry;
use crate::desktop::theme;
use eframe::egui::Color32;
use std::sync::Arc;

use code_view::CodeRenderer;
use markdown_view::MarkdownDocRenderer;
pub(crate) use markdown_view::upgrade_markdown_find_highlights;

/// Register both `MarkdownDocRenderer` (priority 90) and `CodeRenderer` (80 source / 45 text).
pub fn register(reg: &mut RendererRegistry) {
    reg.register(Arc::new(MarkdownDocRenderer::new()));
    reg.register(Arc::new(CodeRenderer::new()));
}

/// Calibrated warm highlight backgrounds & WCAG-AA inks matching Workspace Find's
/// Dark & Paper Light contrast for both `CodeView` and `MarkdownDocView`.
pub(super) fn find_highlight_colors(
    p: theme::Palette,
    dark: bool,
    is_active: bool,
) -> (Color32, Color32) {
    let bg = if dark {
        if is_active {
            Color32::from_rgb(236, 182, 86)
        } else {
            Color32::from_rgb(112, 84, 42)
        }
    } else if is_active {
        Color32::from_rgb(245, 194, 78)
    } else {
        Color32::from_rgb(248, 224, 152)
    };
    let fg = if is_active {
        p.ink_on(Color32::from_rgb(20, 19, 16), bg)
    } else if dark {
        p.ink_on(Color32::from_rgb(255, 249, 238), bg)
    } else {
        p.ink_on(p.text, bg)
    };
    (bg, fg)
}
