//! Pure-Rust interactive KiCad Schematic, PCB, Footprint, and Symbol Library
//! renderer (`KicadCanvasRenderer`) and semantic visual diff engine (`diff`).

pub mod canvas;
pub mod diff;
pub mod geom;
pub mod model;
pub mod palette;
pub mod parse_pcb;
pub mod parse_sch;
pub mod sexpr;

use std::sync::Arc;

use super::{
    FileProbe, FileRenderer, RenderInput, RenderProfile, RenderedView, RendererDescriptor,
    RendererGroup, RendererRegistry,
};
use model::KicadDoc;

const MAX_KICAD_BYTES: u64 = 32 * 1024 * 1024;

/// Built-in visual renderer for KiCad schematics (`.kicad_sch`), PCB layouts
/// (`.kicad_pcb`), footprints (`.kicad_mod`), and symbol libraries (`.kicad_sym`).
pub struct KicadCanvasRenderer {
    descriptor: RendererDescriptor,
}

impl KicadCanvasRenderer {
    pub fn new() -> Self {
        Self {
            descriptor: RendererDescriptor::builtin(
                "builtin.kicad_canvas",
                "KiCad Canvas",
                RendererGroup::Visual,
                92,
                Some(MAX_KICAD_BYTES),
                true,
                "Interactive pure-Rust vector canvas for KiCad schematics, PCBs, footprints, and symbol libraries",
            ),
        }
    }
}

impl Default for KicadCanvasRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl FileRenderer for KicadCanvasRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        if !probe.is_text {
            return None;
        }
        let fmt = probe.format_id.as_str();
        let ext = probe.ext.as_str();
        if matches!(fmt, "kicad_sch" | "kicad_pcb" | "kicad_mod" | "kicad_sym")
            || matches!(ext, "kicad_sch" | "kicad_pcb" | "kicad_mod" | "kicad_sym")
        {
            return Some(92);
        }
        None
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let (text, truncated) = input.read_text_capped(MAX_KICAD_BYTES)?;
        if truncated {
            return Err("KiCad file exceeds the 32 MiB canvas render limit.".into());
        }
        let kind = detect_kicad_kind(&input.probe.format_id, &input.probe.ext, &text)
            .ok_or_else(|| format!("Unrecognized KiCad document `{}`", input.display_name))?;
        let doc = match kind {
            "kicad_sch" => KicadDoc::Schematic(parse_sch::parse_schematic(&text)?),
            "kicad_pcb" => KicadDoc::Pcb(parse_pcb::parse_pcb(&text)?),
            "kicad_mod" => KicadDoc::Footprint(parse_pcb::parse_footprint(&text)?),
            "kicad_sym" => KicadDoc::SymbolLib(parse_sch::parse_symbol_lib(&text)?),
            other => return Err(format!("Unsupported KiCad document kind `{other}`")),
        };
        Ok(Box::new(canvas::KicadCanvasView::new(doc)))
    }
}

fn detect_kicad_kind(format_id: &str, ext: &str, src: &str) -> Option<&'static str> {
    let by_meta = match (format_id, ext) {
        ("kicad_sch", _) | (_, "kicad_sch") => Some("kicad_sch"),
        ("kicad_pcb", _) | (_, "kicad_pcb") => Some("kicad_pcb"),
        ("kicad_mod", _) | (_, "kicad_mod") => Some("kicad_mod"),
        ("kicad_sym", _) | (_, "kicad_sym") => Some("kicad_sym"),
        _ => None,
    };
    if by_meta.is_some() {
        return by_meta;
    }
    let head = src
        .strip_prefix('\u{feff}')
        .unwrap_or(src)
        .trim_start();
    if head.starts_with("(kicad_sch") {
        Some("kicad_sch")
    } else if head.starts_with("(kicad_pcb") {
        Some("kicad_pcb")
    } else if head.starts_with("(footprint") || head.starts_with("(module") {
        Some("kicad_mod")
    } else if head.starts_with("(kicad_symbol_lib") {
        Some("kicad_sym")
    } else {
        None
    }
}

pub fn register(registry: &mut RendererRegistry) {
    registry.register(Arc::new(KicadCanvasRenderer::new()));
}
