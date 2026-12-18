//! Pure-Rust KiCad S-expression EDA structure inspector (PCB, Schematic, Footprint,
//! Symbol Library, Drawing Sheet, and Library Tables).

use super::common::{
    chip_pill, compact_seg_button, format_count, hairline_bar_28, lower_basename, rows_to_tsv,
    MAX_STRUCTURED_BYTES,
};
use crate::desktop::renderers::kicad::sexpr::{parse_root_checked, Sexpr};
use crate::desktop::renderers::{
    chrome_kit, shell, FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile,
    RenderedView, RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
};
use crate::desktop::{data_view, design, theme};
use eframe::egui::{self, FontId, RichText, Stroke, Ui};
use std::collections::{BTreeMap, HashMap};

pub struct KicadSexprRenderer {
    descriptor: RendererDescriptor,
}

impl KicadSexprRenderer {
    pub fn new() -> Self {
        Self {
            descriptor: RendererDescriptor::builtin(
                "builtin.kicad_structure",
                "EDA Structure",
                RendererGroup::Structured,
                78,
                Some(MAX_STRUCTURED_BYTES),
                true,
                "Pure-Rust KiCad S-expression inspector extracting board/sheet metadata, layers, counts, and schedules",
            ),
        }
    }
}

impl Default for KicadSexprRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl FileRenderer for KicadSexprRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        if !probe.is_text {
            return None;
        }
        let ext = probe.ext.as_str();
        let fmt = probe.format_id.as_str();
        let name = lower_basename(probe);
        if matches!(
            ext,
            "kicad_pcb" | "kicad_sch" | "kicad_mod" | "kicad_sym" | "kicad_wks"
        ) || matches!(
            fmt,
            "kicad_pcb"
                | "kicad_sch"
                | "kicad_mod"
                | "kicad_sym"
                | "kicad_wks"
                | "fp-lib-table"
                | "sym-lib-table"
                | "kicad_lib_table"
        ) || matches!(name.as_str(), "fp-lib-table" | "sym-lib-table")
        {
            return Some(78);
        }
        None
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let (text, truncated) = input.read_text_capped(MAX_STRUCTURED_BYTES)?;
        let parsed = parse_root_checked(&text)?;
        let summary = analyze_kicad_sexpr(&parsed.root, &input.display_name)?;
        let tables: Vec<data_view::TableView> = summary
            .schedules
            .iter()
            .map(|_| data_view::TableView::with_header(Some(true)))
            .collect();
        let inline_summary = summary.inline_summary();
        let tab_labels: Vec<String> = summary
            .schedules
            .iter()
            .map(|s| format!("{} ({})", s.title, format_count(s.count)))
            .collect();
        let copper_layers_text = if summary.copper_layers.is_empty() {
            String::new()
        } else {
            format!(
                "Cu ({}L): {}",
                summary.copper_layers.len(),
                summary.copper_layers.join(", ")
            )
        };
        let mut cached_chips = vec![MetadataChip::tinted(summary.kind_label, theme::ACCENT)];
        if !summary.version.is_empty() && summary.version != "—" {
            cached_chips.push(MetadataChip::plain(format!("Format {}", summary.version)));
        }
        if !summary.generator.is_empty() {
            cached_chips.push(MetadataChip::plain(summary.generator.clone()));
        }
        if !summary.paper.is_empty() {
            cached_chips.push(MetadataChip::plain(format!("Page: {}", summary.paper)));
        }
        if !copper_layers_text.is_empty() {
            cached_chips.push(MetadataChip::tinted(
                copper_layers_text.clone(),
                theme::GREEN,
            ));
        }
        for (k, v) in &summary.meta_pairs {
            cached_chips.push(MetadataChip::plain(format!("{k}: {v}")));
        }
        for m in &summary.metrics {
            let label = format!("{}: {}", m.label, m.value);
            if m.accent {
                cached_chips.push(MetadataChip::tinted(label, theme::ACCENT));
            } else {
                cached_chips.push(MetadataChip::plain(label));
            }
        }
        if truncated {
            cached_chips.push(MetadataChip::tinted(
                "Truncated at 24 MiB",
                chrome_kit::AMBER_TONE,
            ));
        } else if parsed.had_unclosed_lists || parsed.depth_capped {
            cached_chips.push(MetadataChip::tinted("Partial parse", chrome_kit::AMBER_TONE));
        }
        Ok(Box::new(KicadSexprView {
            summary,
            tables,
            active_tab: 0,
            inline_summary,
            tab_labels,
            copper_layers_text,
            hosted_chrome: false,
            cached_chips,
            truncated,
            had_unclosed_lists: parsed.had_unclosed_lists,
            depth_capped: parsed.depth_capped,
        }))
    }
}

struct KicadMetric {
    label: String,
    value: String,
    accent: bool,
}

struct KicadSchedule {
    title: String,
    count: usize,
    rows: Vec<Vec<String>>,
}

struct KicadSummary {
    kind_label: &'static str,
    version: String,
    generator: String,
    paper: String,
    copper_layers: Vec<String>,
    meta_pairs: Vec<(String, String)>,
    metrics: Vec<KicadMetric>,
    schedules: Vec<KicadSchedule>,
}

fn extract_title_block(root: &Sexpr<'_>, meta_pairs: &mut Vec<(String, String)>) {
    if let Some(tb) = root.child_args_by_tag("title_block") {
        for item in tb {
            if let Some(l) = item.as_list() {
                let Some(tag) = l.first().and_then(Sexpr::as_atom) else {
                    continue;
                };
                if let Some(val) = l.get(1).and_then(Sexpr::as_atom) {
                    if !val.trim().is_empty() && matches!(tag, "title" | "rev" | "date" | "company")
                    {
                        let cap = match tag {
                            "title" => "Title",
                            "rev" => "Revision",
                            "date" => "Date",
                            "company" => "Company",
                            _ => tag,
                        };
                        meta_pairs.push((cap.to_owned(), val.to_owned()));
                    }
                }
            }
        }
    }
}

fn extract_paper(root: &Sexpr<'_>) -> String {
    root.child_by_tag("paper")
        .or_else(|| root.child_by_tag("page"))
        .map(|n| n.join_arg_atoms(" "))
        .unwrap_or_default()
}

fn extract_at(node: &Sexpr<'_>) -> (String, String, String) {
    if let Some(at) = node.child_list_by_tag("at") {
        let x = at.get(1).and_then(Sexpr::as_atom).unwrap_or("").to_owned();
        let y = at.get(2).and_then(Sexpr::as_atom).unwrap_or("").to_owned();
        let rot = at.get(3).and_then(Sexpr::as_atom).unwrap_or("0").to_owned();
        (x, y, rot)
    } else {
        (String::new(), String::new(), String::new())
    }
}

fn analyze_kicad_sexpr(root: &Sexpr<'_>, display_name: &str) -> Result<KicadSummary, String> {
    let root_tag = root
        .tag()
        .ok_or_else(|| "Root S-expression has no tag atom.".to_owned())?;
    let version = root.child_atom("version").unwrap_or("—").to_owned();
    let generator = match (
        root.child_atom("generator"),
        root.child_atom("generator_version"),
    ) {
        (Some(g), Some(v)) => format!("{g} {v}"),
        (Some(g), None) => g.to_owned(),
        _ => String::new(),
    };
    let paper = extract_paper(root);
    let mut meta_pairs: Vec<(String, String)> = Vec::new();
    extract_title_block(root, &mut meta_pairs);

    match root_tag {
        "kicad_pcb" => Ok(analyze_pcb(root, version, generator, paper, meta_pairs)),
        "kicad_sch" => Ok(analyze_sch(root, version, generator, paper, meta_pairs)),
        "footprint" | "module" => Ok(analyze_footprint(
            root,
            display_name,
            version,
            generator,
            meta_pairs,
        )),
        "kicad_symbol_lib" => Ok(analyze_symbol_lib(root, version, generator, meta_pairs)),
        "kicad_wks" | "page_layout" => {
            Ok(analyze_worksheet(root, version, generator, paper, meta_pairs))
        }
        "fp_lib_table" | "sym_lib_table" => {
            Ok(analyze_lib_table(root, root_tag, version, meta_pairs))
        }
        other => Err(format!("Unsupported KiCad S-expression root `({other} ...)`.",)),
    }
}

fn analyze_pcb(
    root: &Sexpr<'_>,
    version: String,
    generator: String,
    paper: String,
    mut meta_pairs: Vec<(String, String)>,
) -> KicadSummary {
    if let Some(gen_node) = root.child_args_by_tag("general") {
        for item in gen_node {
            if item.tag() == Some("thickness") {
                if let Some(t) = item.atom_at(1) {
                    meta_pairs.push(("Board Thickness".to_owned(), format!("{t} mm")));
                }
            }
        }
    }

    // Layers
    let mut copper_layers: Vec<String> = Vec::new();
    let mut layer_rows: Vec<Vec<String>> = vec![vec![
        "ID".into(),
        "Layer".into(),
        "Type".into(),
        "Category".into(),
        "User Name".into(),
    ]];
    if let Some(layers) = root.child_args_by_tag("layers") {
        for item in layers {
            if let Some(l) = item.as_list() {
                let id = l.first().and_then(Sexpr::as_atom).unwrap_or("").to_owned();
                let name = l.get(1).and_then(Sexpr::as_atom).unwrap_or("").to_owned();
                let ltype = l.get(2).and_then(Sexpr::as_atom).unwrap_or("").to_owned();
                let alias = l.get(3).and_then(Sexpr::as_atom).unwrap_or("").to_owned();
                let is_cu = name.ends_with(".Cu");
                if is_cu {
                    copper_layers.push(name.clone());
                }
                layer_rows.push(vec![
                    id,
                    name,
                    ltype,
                    if is_cu { "Copper" } else { "Technical" }.to_owned(),
                    alias,
                ]);
            }
        }
    }

    // Nets & per-net usage stats
    let mut net_names: BTreeMap<usize, String> = BTreeMap::new();
    let mut net_pads: HashMap<usize, usize> = HashMap::new();
    let mut net_tracks: HashMap<usize, usize> = HashMap::new();
    let mut net_vias: HashMap<usize, usize> = HashMap::new();
    let mut net_zones: HashMap<usize, usize> = HashMap::new();

    let mut comp_rows: Vec<Vec<String>> = vec![vec![
        "Reference".into(),
        "Value".into(),
        "Footprint".into(),
        "Layer".into(),
        "X (mm)".into(),
        "Y (mm)".into(),
        "Rot".into(),
        "Pads".into(),
    ]];
    let mut footprint_count = 0_usize;
    let mut track_count = 0_usize;
    let mut via_count = 0_usize;
    let mut zone_count = 0_usize;
    let mut graphic_count = 0_usize;

    if let Some(items) = root.as_list() {
        for item in items.iter().skip(1) {
            match item.tag() {
                Some("net") => {
                    if let Some(l) = item.as_list() {
                        if let Some(id) = l
                            .get(1)
                            .and_then(Sexpr::as_atom)
                            .and_then(|s| s.parse::<usize>().ok())
                        {
                            let name = l.get(2).and_then(Sexpr::as_atom).unwrap_or("").to_owned();
                            net_names.insert(id, name);
                        }
                    }
                }
                Some("footprint" | "module") => {
                    footprint_count += 1;
                    let fp_id = item
                        .as_list()
                        .and_then(|l| l.get(1))
                        .and_then(Sexpr::as_atom)
                        .unwrap_or("")
                        .to_owned();
                    let layer = item.child_atom("layer").unwrap_or("").to_owned();
                    let (x, y, rot) = extract_at(item);
                    let reference = item.extract_property("Reference").unwrap_or("—").to_owned();
                    let value = item.extract_property("Value").unwrap_or("").to_owned();
                    let mut pad_count = 0_usize;
                    if let Some(children) = item.as_list() {
                        for ch in children.iter().skip(1) {
                            if ch.tag() == Some("pad") {
                                pad_count += 1;
                                if let Some(net_id) = ch
                                    .child_atom("net")
                                    .and_then(|s| s.parse::<usize>().ok())
                                {
                                    *net_pads.entry(net_id).or_insert(0) += 1;
                                }
                            }
                        }
                    }
                    comp_rows.push(vec![
                        reference,
                        value,
                        fp_id,
                        layer,
                        x,
                        y,
                        rot,
                        pad_count.to_string(),
                    ]);
                }
                Some("segment" | "arc") => {
                    track_count += 1;
                    if let Some(net_id) = item
                        .child_atom("net")
                        .and_then(|s| s.parse::<usize>().ok())
                    {
                        *net_tracks.entry(net_id).or_insert(0) += 1;
                    }
                }
                Some("via") => {
                    via_count += 1;
                    if let Some(net_id) = item
                        .child_atom("net")
                        .and_then(|s| s.parse::<usize>().ok())
                    {
                        *net_vias.entry(net_id).or_insert(0) += 1;
                    }
                }
                Some("zone") => {
                    zone_count += 1;
                    if let Some(net_id) = item
                        .child_atom("net")
                        .and_then(|s| s.parse::<usize>().ok())
                    {
                        *net_zones.entry(net_id).or_insert(0) += 1;
                    }
                }
                Some(
                    "gr_line" | "gr_rect" | "gr_circle" | "gr_arc" | "gr_poly" | "gr_text"
                    | "gr_curve" | "dimension",
                ) => {
                    graphic_count += 1;
                }
                _ => {}
            }
        }
    }

    let mut net_rows: Vec<Vec<String>> = vec![vec![
        "Net ID".into(),
        "Net Name".into(),
        "Pads".into(),
        "Tracks".into(),
        "Vias".into(),
        "Zones".into(),
    ]];
    for (&id, name) in &net_names {
        net_rows.push(vec![
            id.to_string(),
            if name.is_empty() {
                "<unconnected>".to_owned()
            } else {
                name.clone()
            },
            net_pads.get(&id).copied().unwrap_or(0).to_string(),
            net_tracks.get(&id).copied().unwrap_or(0).to_string(),
            net_vias.get(&id).copied().unwrap_or(0).to_string(),
            net_zones.get(&id).copied().unwrap_or(0).to_string(),
        ]);
    }

    let metrics = vec![
        KicadMetric {
            label: "Copper Layers".into(),
            value: format_count(copper_layers.len()),
            accent: true,
        },
        KicadMetric {
            label: "Footprints".into(),
            value: format_count(footprint_count),
            accent: false,
        },
        KicadMetric {
            label: "Nets".into(),
            value: format_count(net_names.len()),
            accent: false,
        },
        KicadMetric {
            label: "Tracks".into(),
            value: format_count(track_count),
            accent: false,
        },
        KicadMetric {
            label: "Vias".into(),
            value: format_count(via_count),
            accent: false,
        },
        KicadMetric {
            label: "Zones".into(),
            value: format_count(zone_count),
            accent: false,
        },
        KicadMetric {
            label: "Graphics".into(),
            value: format_count(graphic_count),
            accent: false,
        },
    ];

    let schedules = vec![
        KicadSchedule {
            title: "Components".into(),
            count: comp_rows.len().saturating_sub(1),
            rows: comp_rows,
        },
        KicadSchedule {
            title: "Nets".into(),
            count: net_rows.len().saturating_sub(1),
            rows: net_rows,
        },
        KicadSchedule {
            title: "Layers".into(),
            count: layer_rows.len().saturating_sub(1),
            rows: layer_rows,
        },
    ];

    KicadSummary {
        kind_label: "KiCad PCB Board",
        version,
        generator,
        paper,
        copper_layers,
        meta_pairs,
        metrics,
        schedules,
    }
}

fn analyze_sch(
    root: &Sexpr<'_>,
    version: String,
    generator: String,
    paper: String,
    meta_pairs: Vec<(String, String)>,
) -> KicadSummary {
    let mut symbol_rows: Vec<Vec<String>> = vec![vec![
        "Reference".into(),
        "Value".into(),
        "Lib ID".into(),
        "Footprint".into(),
        "Unit".into(),
        "X (mm)".into(),
        "Y (mm)".into(),
    ]];
    let mut label_rows: Vec<Vec<String>> = vec![vec![
        "Kind".into(),
        "Name".into(),
        "X (mm)".into(),
        "Y (mm)".into(),
        "Detail".into(),
    ]];

    let mut lib_sym_count = 0_usize;
    let mut symbol_count = 0_usize;
    let mut wire_count = 0_usize;
    let mut bus_count = 0_usize;
    let mut label_count = 0_usize;
    let mut junction_count = 0_usize;
    let mut no_connect_count = 0_usize;
    let mut sheet_count = 0_usize;

    if let Some(items) = root.as_list() {
        for item in items.iter().skip(1) {
            match item.tag() {
                Some("lib_symbols") => {
                    if let Some(l) = item.as_list() {
                        lib_sym_count = l.iter().skip(1).filter(|c| c.tag() == Some("symbol")).count();
                    }
                }
                Some("symbol") => {
                    symbol_count += 1;
                    let lib_id = item.child_atom("lib_id").unwrap_or("").to_owned();
                    let unit = item.child_atom("unit").unwrap_or("1").to_owned();
                    let (x, y, _) = extract_at(item);
                    let reference = item.extract_property("Reference").unwrap_or("—").to_owned();
                    let value = item.extract_property("Value").unwrap_or("").to_owned();
                    let footprint = item.extract_property("Footprint").unwrap_or("").to_owned();
                    symbol_rows.push(vec![reference, value, lib_id, footprint, unit, x, y]);
                }
                Some("wire") => wire_count += 1,
                Some("bus" | "bus_entry") => bus_count += 1,
                Some("junction") => junction_count += 1,
                Some("no_connect") => no_connect_count += 1,
                Some("label" | "global_label" | "hierarchical_label") => {
                    label_count += 1;
                    let kind = match item.tag() {
                        Some("global_label") => "Global Label",
                        Some("hierarchical_label") => "Hier. Label",
                        _ => "Net Label",
                    };
                    let name = item
                        .as_list()
                        .and_then(|l| l.get(1))
                        .and_then(Sexpr::as_atom)
                        .unwrap_or("")
                        .to_owned();
                    let shape = item.child_atom("shape").unwrap_or("").to_owned();
                    let (x, y, _) = extract_at(item);
                    label_rows.push(vec![kind.to_owned(), name, x, y, shape]);
                }
                Some("sheet") => {
                    sheet_count += 1;
                    let sname = item.extract_property("Sheetname")
                        .or_else(|| item.extract_property("Sheet name"))
                        .unwrap_or("Sheet")
                        .to_owned();
                    let sfile = item.extract_property("Sheetfile")
                        .or_else(|| item.extract_property("Sheet file"))
                        .unwrap_or("")
                        .to_owned();
                    let (x, y, _) = extract_at(item);
                    label_rows.push(vec!["Sub-sheet".to_owned(), sname, x, y, sfile]);
                }
                _ => {}
            }
        }
    }

    let metrics = vec![
        KicadMetric {
            label: "Symbols".into(),
            value: format_count(symbol_count),
            accent: true,
        },
        KicadMetric {
            label: "Wires".into(),
            value: format_count(wire_count),
            accent: false,
        },
        KicadMetric {
            label: "Labels".into(),
            value: format_count(label_count),
            accent: false,
        },
        KicadMetric {
            label: "Junctions".into(),
            value: format_count(junction_count),
            accent: false,
        },
        KicadMetric {
            label: "No-Connects".into(),
            value: format_count(no_connect_count),
            accent: false,
        },
        KicadMetric {
            label: "Sub-sheets".into(),
            value: format_count(sheet_count),
            accent: false,
        },
        KicadMetric {
            label: "Lib Defs".into(),
            value: format_count(lib_sym_count),
            accent: false,
        },
        KicadMetric {
            label: "Buses".into(),
            value: format_count(bus_count),
            accent: false,
        },
    ];

    let schedules = vec![
        KicadSchedule {
            title: "Symbols".into(),
            count: symbol_rows.len().saturating_sub(1),
            rows: symbol_rows,
        },
        KicadSchedule {
            title: "Labels & Sheets".into(),
            count: label_rows.len().saturating_sub(1),
            rows: label_rows,
        },
    ];

    KicadSummary {
        kind_label: "KiCad Schematic",
        version,
        generator,
        paper,
        copper_layers: Vec::new(),
        meta_pairs,
        metrics,
        schedules,
    }
}

fn analyze_footprint(
    root: &Sexpr<'_>,
    display_name: &str,
    version: String,
    generator: String,
    mut meta_pairs: Vec<(String, String)>,
) -> KicadSummary {
    let fp_name = root
        .as_list()
        .and_then(|l| l.get(1))
        .and_then(Sexpr::as_atom)
        .unwrap_or(display_name)
        .to_owned();
    meta_pairs.push(("Footprint".to_owned(), fp_name));
    if let Some(layer) = root.child_atom("layer") {
        meta_pairs.push(("Layer".to_owned(), layer.to_owned()));
    }
    if let Some(descr) = root.child_atom("descr") {
        meta_pairs.push(("Description".to_owned(), descr.to_owned()));
    }
    if let Some(tags) = root.child_atom("tags") {
        meta_pairs.push(("Tags".to_owned(), tags.to_owned()));
    }

    let mut pad_rows: Vec<Vec<String>> = vec![vec![
        "Pad".into(),
        "Type".into(),
        "Shape".into(),
        "X (mm)".into(),
        "Y (mm)".into(),
        "Size (mm)".into(),
        "Drill".into(),
        "Layers".into(),
    ]];
    let mut smd_pads = 0_usize;
    let mut tht_pads = 0_usize;
    let mut graphics = 0_usize;
    let mut models = 0_usize;

    if let Some(items) = root.as_list() {
        for item in items.iter().skip(1) {
            match item.tag() {
                Some("pad") => {
                    let l = item.as_list().unwrap_or(&[]);
                    let num = l.get(1).and_then(Sexpr::as_atom).unwrap_or("").to_owned();
                    let ptype = l.get(2).and_then(Sexpr::as_atom).unwrap_or("").to_owned();
                    let shape = l.get(3).and_then(Sexpr::as_atom).unwrap_or("").to_owned();
                    if ptype == "smd" {
                        smd_pads += 1;
                    } else if ptype.contains("thru") {
                        tht_pads += 1;
                    }
                    let (x, y, _) = extract_at(item);
                    let size = item
                        .child_by_tag("size")
                        .map(|s| s.join_arg_atoms(" × "))
                        .unwrap_or_default();
                    let drill = item
                        .child_by_tag("drill")
                        .map(|d| d.join_arg_atoms(" "))
                        .unwrap_or_default();
                    let layers = item
                        .child_by_tag("layers")
                        .map(|ls| ls.join_arg_atoms(", "))
                        .unwrap_or_default();
                    pad_rows.push(vec![num, ptype, shape, x, y, size, drill, layers]);
                }
                Some("fp_line" | "fp_rect" | "fp_circle" | "fp_arc" | "fp_poly" | "fp_text") => {
                    graphics += 1;
                }
                Some("model") => models += 1,
                _ => {}
            }
        }
    }

    let metrics = vec![
        KicadMetric {
            label: "Total Pads".into(),
            value: format_count(pad_rows.len().saturating_sub(1)),
            accent: true,
        },
        KicadMetric {
            label: "SMD Pads".into(),
            value: format_count(smd_pads),
            accent: false,
        },
        KicadMetric {
            label: "THT Pads".into(),
            value: format_count(tht_pads),
            accent: false,
        },
        KicadMetric {
            label: "Graphics".into(),
            value: format_count(graphics),
            accent: false,
        },
        KicadMetric {
            label: "3D Models".into(),
            value: format_count(models),
            accent: false,
        },
    ];

    KicadSummary {
        kind_label: "KiCad Footprint",
        version,
        generator,
        paper: String::new(),
        copper_layers: Vec::new(),
        meta_pairs,
        metrics,
        schedules: vec![KicadSchedule {
            title: "Pads".into(),
            count: pad_rows.len().saturating_sub(1),
            rows: pad_rows,
        }],
    }
}

fn count_pins_in_symbol(sym: &Sexpr<'_>) -> (usize, usize) {
    let mut pins = 0_usize;
    let mut units = 0_usize;
    let mut stack: Vec<&Sexpr<'_>> = vec![sym];
    while let Some(node) = stack.pop() {
        if let Some(items) = node.as_list() {
            for ch in items.iter().skip(1) {
                match ch.tag() {
                    Some("pin") => pins += 1,
                    Some("symbol") => {
                        units += 1;
                        stack.push(ch);
                    }
                    _ => {}
                }
            }
        }
    }
    (pins, units.max(1))
}

fn analyze_symbol_lib(
    root: &Sexpr<'_>,
    version: String,
    generator: String,
    meta_pairs: Vec<(String, String)>,
) -> KicadSummary {
    let mut rows: Vec<Vec<String>> = vec![vec![
        "Symbol".into(),
        "Ref".into(),
        "Value".into(),
        "Footprint".into(),
        "Pins".into(),
        "Units".into(),
        "Description".into(),
    ]];
    let mut total_pins = 0_usize;
    if let Some(items) = root.as_list() {
        for item in items.iter().skip(1) {
            if item.tag() == Some("symbol") {
                let name = item
                    .as_list()
                    .and_then(|l| l.get(1))
                    .and_then(Sexpr::as_atom)
                    .unwrap_or("")
                    .to_owned();
                let reference = item.extract_property("Reference").unwrap_or("").to_owned();
                let value = item.extract_property("Value").unwrap_or("").to_owned();
                let fp = item.extract_property("Footprint").unwrap_or("").to_owned();
                let descr = item.extract_property("Description")
                    .or_else(|| item.extract_property("ki_description"))
                    .unwrap_or("")
                    .to_owned();
                let (pins, units) = count_pins_in_symbol(item);
                total_pins += pins;
                rows.push(vec![
                    name,
                    reference,
                    value,
                    fp,
                    pins.to_string(),
                    units.to_string(),
                    descr,
                ]);
            }
        }
    }
    let sym_count = rows.len().saturating_sub(1);
    KicadSummary {
        kind_label: "KiCad Symbol Library",
        version,
        generator,
        paper: String::new(),
        copper_layers: Vec::new(),
        meta_pairs,
        metrics: vec![
            KicadMetric {
                label: "Symbols".into(),
                value: format_count(sym_count),
                accent: true,
            },
            KicadMetric {
                label: "Total Pins".into(),
                value: format_count(total_pins),
                accent: false,
            },
        ],
        schedules: vec![KicadSchedule {
            title: "Symbols".into(),
            count: sym_count,
            rows,
        }],
    }
}

fn analyze_lib_table(
    root: &Sexpr<'_>,
    root_tag: &str,
    version: String,
    meta_pairs: Vec<(String, String)>,
) -> KicadSummary {
    let mut rows: Vec<Vec<String>> = vec![vec![
        "Name".into(),
        "Type".into(),
        "URI".into(),
        "Options".into(),
        "Description".into(),
    ]];
    if let Some(items) = root.as_list() {
        for item in items.iter().skip(1) {
            if item.tag() == Some("lib") {
                rows.push(vec![
                    item.child_atom("name").unwrap_or("").to_owned(),
                    item.child_atom("type").unwrap_or("").to_owned(),
                    item.child_atom("uri").unwrap_or("").to_owned(),
                    item.child_atom("options").unwrap_or("").to_owned(),
                    item.child_atom("descr").unwrap_or("").to_owned(),
                ]);
            }
        }
    }
    let count = rows.len().saturating_sub(1);
    let kind_label = if root_tag == "fp_lib_table" {
        "KiCad Footprint Lib Table"
    } else {
        "KiCad Symbol Lib Table"
    };
    KicadSummary {
        kind_label,
        version,
        generator: String::new(),
        paper: String::new(),
        copper_layers: Vec::new(),
        meta_pairs,
        metrics: vec![KicadMetric {
            label: "Libraries".into(),
            value: format_count(count),
            accent: true,
        }],
        schedules: vec![KicadSchedule {
            title: "Libraries".into(),
            count,
            rows,
        }],
    }
}

fn format_wks_point(node: Option<&[Sexpr<'_>]>) -> String {
    let Some(list) = node else {
        return String::new();
    };
    let x = list.get(1).and_then(Sexpr::as_atom).unwrap_or("");
    let y = list.get(2).and_then(Sexpr::as_atom).unwrap_or("");
    let corner = list.get(3).and_then(Sexpr::as_atom).unwrap_or("");
    if x.is_empty() && y.is_empty() {
        return String::new();
    }
    if corner.is_empty() {
        format!("{x}, {y}")
    } else {
        format!("{x}, {y} ({corner})")
    }
}

fn format_wks_span(start: Option<&[Sexpr<'_>]>, end: Option<&[Sexpr<'_>]>) -> String {
    let s = format_wks_point(start);
    let e = format_wks_point(end);
    match (s.is_empty(), e.is_empty()) {
        (false, false) => format!("{s} → {e}"),
        (false, true) => s,
        (true, false) => e,
        (true, true) => String::new(),
    }
}

fn format_wks_repeat(item: &Sexpr<'_>) -> String {
    let Some(rep) = item.child_atom("repeat") else {
        return String::new();
    };
    let dx = item.child_atom("incrx").unwrap_or("");
    let dy = item.child_atom("incry").unwrap_or("");
    if dx.is_empty() && dy.is_empty() {
        rep.to_owned()
    } else {
        let dx_s = if dx.is_empty() { "0" } else { dx };
        let dy_s = if dy.is_empty() { "0" } else { dy };
        format!("{rep}× ({dx_s}, {dy_s})")
    }
}

fn format_wks_detail(base: &str, option: &str, comment: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if !base.is_empty() {
        parts.push(base);
    }
    if !option.is_empty() {
        parts.push(option);
    }
    if !comment.is_empty() {
        parts.push(comment);
    }
    parts.join(" · ")
}

fn format_wks_font(item: &Sexpr<'_>) -> String {
    let Some(font) = item.child_args_by_tag("font") else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for ch in font {
        if ch.tag() == Some("size") {
            let dims = ch.join_arg_atoms(" × ");
            if !dims.is_empty() {
                parts.push(dims);
            }
        } else if let Some(flag) = ch.as_atom() {
            parts.push(flag.to_owned());
        }
    }
    parts.join(" ")
}

fn count_wks_polygon_vertices(item: &Sexpr<'_>) -> usize {
    let mut count = 0_usize;
    for ch in item.args() {
        if ch.tag() == Some("pts") {
            count += ch.args().iter().filter(|p| p.tag() == Some("xy")).count();
        }
    }
    count
}

fn analyze_worksheet(
    root: &Sexpr<'_>,
    version: String,
    generator: String,
    paper: String,
    mut meta_pairs: Vec<(String, String)>,
) -> KicadSummary {
    let mut setup_rows: Vec<Vec<String>> = vec![vec!["Parameter".into(), "Value".into()]];
    if let Some(setup) = root.child_args_by_tag("setup") {
        let mut left_m: Option<&str> = None;
        let mut right_m: Option<&str> = None;
        let mut top_m: Option<&str> = None;
        let mut bottom_m: Option<&str> = None;
        for entry in setup {
            let Some(l) = entry.as_list() else {
                continue;
            };
            let Some(key) = l.first().and_then(Sexpr::as_atom) else {
                continue;
            };
            let vals: Vec<&str> = l.iter().skip(1).filter_map(Sexpr::as_atom).collect();
            let (label, formatted) = match key {
                "textsize" => {
                    let v = if vals.is_empty() {
                        String::new()
                    } else {
                        format!("{} mm", vals.join(" × "))
                    };
                    if !v.is_empty() {
                        meta_pairs.push(("Text Size".to_owned(), v.clone()));
                    }
                    ("Text Size".to_owned(), v)
                }
                "linewidth" => {
                    let v = vals
                        .first()
                        .map(|s| format!("{s} mm"))
                        .unwrap_or_default();
                    if !v.is_empty() {
                        meta_pairs.push(("Line Width".to_owned(), v.clone()));
                    }
                    ("Line Width".to_owned(), v)
                }
                "textlinewidth" => {
                    let v = vals
                        .first()
                        .map(|s| format!("{s} mm"))
                        .unwrap_or_default();
                    if !v.is_empty() {
                        meta_pairs.push(("Text Width".to_owned(), v.clone()));
                    }
                    ("Text Line Width".to_owned(), v)
                }
                "left_margin" => {
                    left_m = vals.first().copied();
                    (
                        "Left Margin".to_owned(),
                        left_m.map(|s| format!("{s} mm")).unwrap_or_default(),
                    )
                }
                "right_margin" => {
                    right_m = vals.first().copied();
                    (
                        "Right Margin".to_owned(),
                        right_m.map(|s| format!("{s} mm")).unwrap_or_default(),
                    )
                }
                "top_margin" => {
                    top_m = vals.first().copied();
                    (
                        "Top Margin".to_owned(),
                        top_m.map(|s| format!("{s} mm")).unwrap_or_default(),
                    )
                }
                "bottom_margin" => {
                    bottom_m = vals.first().copied();
                    (
                        "Bottom Margin".to_owned(),
                        bottom_m.map(|s| format!("{s} mm")).unwrap_or_default(),
                    )
                }
                other => (other.to_owned(), vals.join(" ")),
            };
            setup_rows.push(vec![label, formatted]);
        }
        if left_m.is_some() || right_m.is_some() || top_m.is_some() || bottom_m.is_some() {
            meta_pairs.push((
                "Margins".to_owned(),
                format!(
                    "L {} · R {} · T {} · B {} mm",
                    left_m.unwrap_or("—"),
                    right_m.unwrap_or("—"),
                    top_m.unwrap_or("—"),
                    bottom_m.unwrap_or("—"),
                ),
            ));
        }
    }

    let mut element_rows: Vec<Vec<String>> = vec![vec![
        "Kind".into(),
        "Name".into(),
        "Position / Bounds".into(),
        "Width / Scale".into(),
        "Repeat".into(),
        "Content / Detail".into(),
    ]];
    let mut text_rows: Vec<Vec<String>> = vec![vec![
        "Name".into(),
        "Text".into(),
        "Position".into(),
        "Font".into(),
        "Justify".into(),
        "Max Bounds".into(),
        "Option".into(),
    ]];

    let mut line_count = 0_usize;
    let mut rect_count = 0_usize;
    let mut polygon_count = 0_usize;
    let mut text_count = 0_usize;
    let mut bitmap_count = 0_usize;

    if let Some(items) = root.as_list() {
        for item in items.iter().skip(1) {
            match item.tag() {
                Some("line") => {
                    line_count += 1;
                    let name = item.child_atom("name").unwrap_or("").to_owned();
                    let span = format_wks_span(item.child_list_by_tag("start"), item.child_list_by_tag("end"));
                    let lw = item.child_atom("linewidth").unwrap_or("").to_owned();
                    let rep = format_wks_repeat(item);
                    let detail = format_wks_detail(
                        "",
                        item.child_atom("option").unwrap_or(""),
                        item.child_atom("comment").unwrap_or(""),
                    );
                    element_rows.push(vec!["Line".into(), name, span, lw, rep, detail]);
                }
                Some("rect") => {
                    rect_count += 1;
                    let name = item.child_atom("name").unwrap_or("").to_owned();
                    let span = format_wks_span(item.child_list_by_tag("start"), item.child_list_by_tag("end"));
                    let lw = item.child_atom("linewidth").unwrap_or("").to_owned();
                    let rep = format_wks_repeat(item);
                    let detail = format_wks_detail(
                        "",
                        item.child_atom("option").unwrap_or(""),
                        item.child_atom("comment").unwrap_or(""),
                    );
                    element_rows.push(vec!["Rect".into(), name, span, lw, rep, detail]);
                }
                Some("polygon") => {
                    polygon_count += 1;
                    let name = item.child_atom("name").unwrap_or("").to_owned();
                    let pos = format_wks_point(item.child_list_by_tag("pos"));
                    let lw = item.child_atom("linewidth").unwrap_or("").to_owned();
                    let rep = format_wks_repeat(item);
                    let verts = count_wks_polygon_vertices(item);
                    let mut base = format!("{} pts", format_count(verts));
                    if let Some(rot) = item.child_atom("rotate") {
                        if rot != "0" {
                            base.push_str(&format!(" · {rot}°"));
                        }
                    }
                    let detail = format_wks_detail(
                        &base,
                        item.child_atom("option").unwrap_or(""),
                        item.child_atom("comment").unwrap_or(""),
                    );
                    element_rows.push(vec!["Polygon".into(), name, pos, lw, rep, detail]);
                }
                Some("tbtext") => {
                    text_count += 1;
                    let raw_text = item
                        .as_list()
                        .and_then(|l| l.get(1))
                        .and_then(Sexpr::as_atom)
                        .unwrap_or("");
                    let clean_text = raw_text
                        .replace("\r\n", " ↵ ")
                        .replace(['\n', '\r'], " ↵ ");
                    let name = item.child_atom("name").unwrap_or("").to_owned();
                    let pos = format_wks_point(item.child_list_by_tag("pos"));
                    let lw = item.child_atom("linewidth").unwrap_or("").to_owned();
                    let rep = format_wks_repeat(item);
                    let font = format_wks_font(item);
                    let justify = item
                        .child_by_tag("justify")
                        .map(|j| j.join_arg_atoms(" "))
                        .unwrap_or_default();
                    let max_bounds = match (
                        item.child_atom("maxlen"),
                        item.child_atom("maxheight"),
                    ) {
                        (Some(w), Some(h)) => format!("{w} × {h}"),
                        (Some(w), None) => format!("len {w}"),
                        (None, Some(h)) => format!("h {h}"),
                        (None, None) => String::new(),
                    };
                    let option = item.child_atom("option").unwrap_or("").to_owned();
                    let detail = format_wks_detail(
                        &clean_text,
                        &option,
                        item.child_atom("comment").unwrap_or(""),
                    );
                    element_rows.push(vec![
                        "Text".into(),
                        name.clone(),
                        pos.clone(),
                        if lw.is_empty() { font.clone() } else { lw },
                        rep,
                        detail,
                    ]);
                    text_rows.push(vec![
                        name,
                        clean_text,
                        pos,
                        font,
                        justify,
                        max_bounds,
                        option,
                    ]);
                }
                Some("bitmap") => {
                    bitmap_count += 1;
                    let name = item.child_atom("name").unwrap_or("").to_owned();
                    let pos = format_wks_point(item.child_list_by_tag("pos"));
                    let scale = item
                        .child_atom("scale")
                        .map(|s| format!("scale {s}"))
                        .unwrap_or_default();
                    let rep = format_wks_repeat(item);
                    let detail = format_wks_detail(
                        "Embedded image",
                        item.child_atom("option").unwrap_or(""),
                        item.child_atom("comment").unwrap_or(""),
                    );
                    element_rows.push(vec!["Bitmap".into(), name, pos, scale, rep, detail]);
                }
                _ => {}
            }
        }
    }

    let total_elements = line_count + rect_count + polygon_count + text_count + bitmap_count;
    let mut metrics = vec![
        KicadMetric {
            label: "Elements".into(),
            value: format_count(total_elements),
            accent: true,
        },
        KicadMetric {
            label: "Lines".into(),
            value: format_count(line_count),
            accent: false,
        },
        KicadMetric {
            label: "Rectangles".into(),
            value: format_count(rect_count),
            accent: false,
        },
        KicadMetric {
            label: "Polygons".into(),
            value: format_count(polygon_count),
            accent: false,
        },
        KicadMetric {
            label: "Text Items".into(),
            value: format_count(text_count),
            accent: false,
        },
    ];
    if bitmap_count > 0 {
        metrics.push(KicadMetric {
            label: "Bitmaps".into(),
            value: format_count(bitmap_count),
            accent: false,
        });
    }

    let schedules = vec![
        KicadSchedule {
            title: "Elements".into(),
            count: element_rows.len().saturating_sub(1),
            rows: element_rows,
        },
        KicadSchedule {
            title: "Text Items".into(),
            count: text_rows.len().saturating_sub(1),
            rows: text_rows,
        },
        KicadSchedule {
            title: "Page Setup".into(),
            count: setup_rows.len().saturating_sub(1),
            rows: setup_rows,
        },
    ];

    KicadSummary {
        kind_label: "KiCad Drawing Sheet",
        version,
        generator,
        paper,
        copper_layers: Vec::new(),
        meta_pairs,
        metrics,
        schedules,
    }
}

impl KicadSummary {
    fn inline_summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.copper_layers.is_empty() {
            parts.push(format!("{}L Cu", self.copper_layers.len()));
        }
        let metric_val = |name: &str| -> Option<&str> {
            self.metrics
                .iter()
                .find(|m| m.label.eq_ignore_ascii_case(name))
                .map(|m| m.value.as_str())
        };
        if let Some(fp) = metric_val("Footprints") {
            parts.push(format!("{fp} parts"));
        }
        if let Some(nets) = metric_val("Nets") {
            parts.push(format!("{nets} nets"));
        }
        if parts.len() < 2 {
            for m in &self.metrics {
                if parts.len() >= 3 {
                    break;
                }
                if m.label.eq_ignore_ascii_case("Copper Layers")
                    || m.label.eq_ignore_ascii_case("Footprints")
                    || m.label.eq_ignore_ascii_case("Nets")
                {
                    continue;
                }
                parts.push(format!("{} {}", m.value, m.label.to_lowercase()));
            }
        }
        parts.join(" · ")
    }

    fn info_button_label(&self) -> &'static str {
        if !self.copper_layers.is_empty() || self.kind_label.contains("PCB") {
            "Board Info ▾"
        } else if self.kind_label.contains("Schematic") || self.kind_label.contains("Sheet") {
            "Sheet Info ▾"
        } else {
            "EDA Info ▾"
        }
    }
}

struct KicadSexprView {
    summary: KicadSummary,
    tables: Vec<data_view::TableView>,
    active_tab: usize,
    inline_summary: String,
    tab_labels: Vec<String>,
    copper_layers_text: String,
    hosted_chrome: bool,
    cached_chips: Vec<MetadataChip>,
    truncated: bool,
    had_unclosed_lists: bool,
    depth_capped: bool,
}

impl RenderedView for KicadSexprView {
    fn renderer_id(&self) -> &str {
        "builtin.kicad_structure"
    }

    fn label(&self) -> &str {
        "EDA Structure"
    }

    fn capabilities(&self) -> ViewCapabilities {
        ViewCapabilities {
            searchable: true,
            copyable: true,
            zoomable: false,
            wrappable: false,
        }
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match cmd {
            ViewCommand::Find(q) => {
                for table in &mut self.tables {
                    table.set_filter(q.clone());
                }
            }
            ViewCommand::Copy => {
                if let Some(sched) = self.summary.schedules.get(self.active_tab) {
                    ctx.copy_text(rows_to_tsv(&sched.rows));
                }
            }
            ViewCommand::ResetZoom | ViewCommand::ToggleWrap => {}
        }
    }

    fn find_next(&mut self) {
        if let (Some(sched), Some(table)) = (
            self.summary.schedules.get(self.active_tab),
            self.tables.get_mut(self.active_tab),
        ) {
            table.find_next(&sched.rows);
        }
    }

    fn find_prev(&mut self) {
        if let (Some(sched), Some(table)) = (
            self.summary.schedules.get(self.active_tab),
            self.tables.get_mut(self.active_tab),
        ) {
            table.find_prev(&sched.rows);
        }
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        let sched = self.summary.schedules.get(self.active_tab)?;
        let table = self.tables.get(self.active_tab)?;
        table.filter_match_count(&sched.rows)
    }

    fn set_hosted_chrome(&mut self, hosted: bool) {
        self.hosted_chrome = hosted;
        for table in &mut self.tables {
            table.set_hosted_chrome(hosted);
        }
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        self.cached_chips.clone()
    }

    fn truncation_notice(&self) -> Option<String> {
        let mut parts: Vec<&'static str> = Vec::new();
        if self.truncated {
            parts.push("Showing first 24 MiB of KiCad S-expression — counts and schedules reflect only the loaded prefix");
        }
        if self.depth_capped {
            parts.push("S-expression nesting depth limit reached");
        }
        if self.had_unclosed_lists && !self.truncated {
            parts.push("Unclosed S-expression lists at EOF — file may be incomplete");
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" · "))
        }
    }

    fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
        let dark = ui.visuals().dark_mode;
        let p = theme::palette(ui);

        if !shell::shell_truncation_banner_active(ui.ctx()) {
            if let Some(notice) = self.truncation_notice() {
                chrome_kit::amber_notice_banner(ui, &notice);
            }
        }

        if !self.summary.schedules.is_empty() {
            self.active_tab = self
                .active_tab
                .min(self.summary.schedules.len().saturating_sub(1));
        }

        let hosted = self.hosted_chrome;
        let show_bar = self.tab_labels.len() > 1 || !hosted;
        let bar_w = ui.available_width().max(1.0_f32);
        let tabs_min_w = (self.summary.schedules.len().max(1) as f32) * 96.0_f32;
        let show_inline_summary =
            !hosted && !self.inline_summary.is_empty() && bar_w >= tabs_min_w + 210.0_f32;
        let info_popup_id = ui.id().with("kicad-board-info-pop");
        let info_open = egui::Popup::is_id_open(ui.ctx(), info_popup_id);
        let info_label = self.summary.info_button_label();

        // ONE crisp 28px frameless hairline bar: schedule tabs left (+ standalone [Board Info ▾]
        // popover right when unhosted). Suppressed when hosted and <= 1 schedule tab.
        if show_bar {
            hairline_bar_28(
                ui,
                |ui| {
                    if self.tab_labels.len() > 1 {
                        for (i, tab_lbl) in self.tab_labels.iter().enumerate() {
                            if compact_seg_button(ui, tab_lbl, i == self.active_tab, p).clicked() {
                                self.active_tab = i;
                            }
                        }
                    } else if let Some(tab_lbl) = self.tab_labels.first() {
                        ui.label(design::semibold(tab_lbl, 11.5_f32).color(p.text));
                    } else {
                        ui.label(design::semibold(self.summary.kind_label, 11.5_f32).color(p.text));
                    }
                },
                |ui| {
                    if hosted {
                        return;
                    }
                    // Right-to-left closure: [Board Info ▾] at far right, concise inline summary to its left.
                    let info_btn = compact_seg_button(ui, info_label, info_open, p)
                        .on_hover_text(
                            "Inspect board/sheet metadata, copper stackup, and full metrics",
                        );
                    let pop_w = 380.0_f32
                        .min((ui.ctx().content_rect().width() - 24.0_f32).max(220.0_f32));
                    egui::Popup::from_toggle_button_response(&info_btn)
                        .id(info_popup_id)
                        .gap(4.0_f32)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                        .width(pop_w)
                        .show(|ui| {
                            ui.spacing_mut().item_spacing.y = 6.0_f32;
                            ui.horizontal_wrapped(|ui| {
                                let accent_fill =
                                    p.accent.gamma_multiply(if dark { 0.16 } else { 0.11 });
                                chip_pill(
                                    ui,
                                    self.summary.kind_label,
                                    accent_fill,
                                    p.accent.gamma_multiply(0.42_f32),
                                    p.ink_on(p.accent, accent_fill),
                                );
                                if !self.summary.version.is_empty() && self.summary.version != "—" {
                                    chip_pill(
                                        ui,
                                        &format!("Format {}", self.summary.version),
                                        p.plinth,
                                        p.hairline,
                                        p.muted,
                                    );
                                }
                                if !self.summary.generator.is_empty() {
                                    chip_pill(
                                        ui,
                                        &self.summary.generator,
                                        p.plinth,
                                        p.hairline,
                                        p.muted,
                                    );
                                }
                                if !self.summary.paper.is_empty() {
                                    chip_pill(
                                        ui,
                                        &format!("Page: {}", self.summary.paper),
                                        p.plinth,
                                        p.hairline,
                                        p.muted,
                                    );
                                }
                            });
                            if !self.copper_layers_text.is_empty() {
                                let cu_fill =
                                    theme::GREEN.gamma_multiply(if dark { 0.15 } else { 0.11 });
                                let cu_fg = p.ink_on(theme::GREEN, cu_fill);
                                egui::Frame::new()
                                    .fill(cu_fill)
                                    .stroke(Stroke::new(
                                        0.75_f32,
                                        theme::GREEN.gamma_multiply(0.38_f32),
                                    ))
                                    .corner_radius(4)
                                    .inner_margin(egui::Margin::symmetric(6, 2))
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&self.copper_layers_text)
                                                    .monospace()
                                                    .size(11.0_f32)
                                                    .color(cu_fg),
                                            )
                                            .wrap(),
                                        );
                                    });
                            }
                            if !self.summary.meta_pairs.is_empty() {
                                egui::Frame::new()
                                    .fill(p.field)
                                    .stroke(Stroke::new(0.75_f32, p.hairline))
                                    .corner_radius(5)
                                    .inner_margin(egui::Margin::symmetric(8, 6))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width().max(1.0_f32));
                                        ui.spacing_mut().item_spacing.y = 3.0_f32;
                                        for (k, v) in &self.summary.meta_pairs {
                                            let mut job = egui::text::LayoutJob::default();
                                            job.append(
                                                &format!("{k}: "),
                                                0.0_f32,
                                                egui::TextFormat {
                                                    font_id: FontId::proportional(11.5_f32),
                                                    color: p.muted,
                                                    ..Default::default()
                                                },
                                            );
                                            job.append(
                                                v,
                                                0.0_f32,
                                                egui::TextFormat {
                                                    font_id: FontId::proportional(11.5_f32),
                                                    color: p.text,
                                                    ..Default::default()
                                                },
                                            );
                                            ui.add(egui::Label::new(job).wrap());
                                        }
                                    });
                            }
                            if !self.summary.metrics.is_empty() {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 6.0_f32);
                                    for m in &self.summary.metrics {
                                        let stroke_col = if m.accent {
                                            p.accent.gamma_multiply(0.45_f32)
                                        } else {
                                            p.hairline
                                        };
                                        egui::Frame::new()
                                            .fill(p.field)
                                            .stroke(Stroke::new(0.75_f32, stroke_col))
                                            .corner_radius(5)
                                            .inner_margin(egui::Margin::symmetric(8, 4))
                                            .show(ui, |ui| {
                                                ui.vertical(|ui| {
                                                    ui.spacing_mut().item_spacing.y = 1.0_f32;
                                                    ui.label(
                                                        design::mono_bold(&m.value, 12.5_f32)
                                                            .color(if m.accent {
                                                                p.ink(p.accent)
                                                            } else {
                                                                p.text
                                                            }),
                                                    );
                                                    ui.label(
                                                        RichText::new(&m.label)
                                                            .size(10.5_f32)
                                                            .color(p.muted),
                                                    );
                                                });
                                            });
                                    }
                                });
                            }
                        });
                    if show_inline_summary {
                        chip_pill(ui, &self.inline_summary, p.plinth, p.hairline, p.muted);
                    }
                },
            );
        }

        if self.summary.schedules.is_empty() {
            return;
        }
        let sched = &self.summary.schedules[self.active_tab];
        self.tables[self.active_tab].ui(ui, &sched.rows);
    }
}
