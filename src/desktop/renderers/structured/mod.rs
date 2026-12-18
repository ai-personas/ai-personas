//! Multi-view structured data renderers:
//! - `JsonTreeRenderer` + `JsonTableRenderer` (JSON / GeoJSON / KiCad project / Gerber job / ipynb)
//! - `JsonlRenderer` (JSON Lines / NDJSON)
//! - `CsvTableRenderer` (CSV / TSV / columnar `.dat`)
//! - `XmlTreeRenderer` (XML / net.xml / plist / XSD / XHTML / SVG DOM)
//! - `ConfigOutlineRenderer` (YAML / TOML / INI / CFG / CONF / ENV / KiCad DRC & ERC `.rpt`)
//! - `KicadSexprRenderer` (KiCad PCB / Schematic / Footprint / Symbol / Lib-tables)

mod common;
mod config_outline;
mod csv_table;
mod json_table;
mod json_tree;
mod jsonl;
mod kicad_report;
mod kicad_sexpr;
mod xml_tree;

use super::RendererRegistry;
use std::sync::Arc;

use config_outline::ConfigOutlineRenderer;
use csv_table::CsvTableRenderer;
use json_table::JsonTableRenderer;
use json_tree::JsonTreeRenderer;
use jsonl::JsonlRenderer;
use kicad_sexpr::KicadSexprRenderer;
use xml_tree::XmlTreeRenderer;

pub fn register(reg: &mut RendererRegistry) {
    reg.register(Arc::new(JsonTreeRenderer::new()));
    reg.register(Arc::new(JsonTableRenderer::new()));
    reg.register(Arc::new(JsonlRenderer::new()));
    reg.register(Arc::new(CsvTableRenderer::new()));
    reg.register(Arc::new(XmlTreeRenderer::new()));
    reg.register(Arc::new(ConfigOutlineRenderer::new()));
    reg.register(Arc::new(KicadSexprRenderer::new()));
}
