//! KiCad 6/7/8/9 schematic (`.kicad_sch`) and symbol library (`.kicad_sym`) parser.

use std::collections::{HashMap, HashSet};

use super::geom::{
    bbox_of_pts, dist_point_to_segment, extract_stroke_width, is_right_angle, sch_lib_to_sheet,
    tessellate_arc_3pt, tessellate_bezier_chain, BBox,
};
use super::model::{
    LabelKind, SchJunction, SchLabel, SchNoConnect, SchPin, SchPrim, SchSheet, SchSymbol, SchText,
    SchWire, SchematicDoc,
};
use super::sexpr::{parse_root, Sexpr};

const DEFAULT_SYM_STROKE_MM: f64 = 0.254;
const DEFAULT_WIRE_WIDTH_MM: f64 = 0.1524;
const DEFAULT_BUS_WIDTH_MM: f64 = 0.3048;
const MAX_EXTENDS_DEPTH: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WireKind {
    Electrical,
    Bus,
    BusEntry,
    Graphic,
}

#[derive(Clone)]
enum LibPrim {
    Rect {
        start: [f64; 2],
        end: [f64; 2],
        width: f64,
        fill: bool,
    },
    Polyline {
        pts: Vec<[f64; 2]>,
        width: f64,
        fill: bool,
    },
    Circle {
        center: [f64; 2],
        radius: f64,
        width: f64,
        fill: bool,
    },
}

#[derive(Clone)]
struct LibPin {
    number: String,
    name: String,
    elec_type: String,
    tip: [f64; 2],
    body: [f64; 2],
    hidden: bool,
}

#[derive(Clone)]
struct LibSubSymbol {
    unit: u32,
    style: u32,
    prims: Vec<LibPrim>,
    pins: Vec<LibPin>,
}

#[derive(Clone)]
struct LibSymbolDef {
    extends: Option<String>,
    default_reference: String,
    default_value: String,
    default_footprint: String,
    sub_symbols: Vec<LibSubSymbol>,
}

#[derive(Default)]
struct SymbolInstanceOverride {
    reference: Option<String>,
    value: Option<String>,
    footprint: Option<String>,
    unit: Option<u32>,
}

/// Parse a KiCad 6/7/8/9 schematic (`.kicad_sch`) into a [`SchematicDoc`].
pub fn parse_schematic(src: &str) -> Result<SchematicDoc, String> {
    let parsed = parse_root(src).ok_or_else(|| "Empty or invalid KiCad schematic".to_owned())?;
    let root = parsed.root;
    if root.tag() != Some("kicad_sch") {
        return Err(format!(
            "Expected (kicad_sch ...) root, found ({})",
            root.tag().unwrap_or("<atom>")
        ));
    }

    let root_uuid = root.extract_uuid().unwrap_or("").to_owned();
    let paper_size = parse_paper_size(&root);
    let title = root
        .child_by_tag("title_block")
        .and_then(|tb| tb.child_atom("title"))
        .unwrap_or("")
        .to_owned();

    let raw_lib_defs = root
        .child_by_tag("lib_symbols")
        .map(|ls| parse_lib_symbol_map(ls).1)
        .unwrap_or_default();

    let mut resolved_cache: HashMap<String, LibSymbolDef> = HashMap::new();
    let sym_instances = parse_symbol_instances_map(&root);

    let mut doc = SchematicDoc {
        title,
        paper_size,
        had_unclosed_lists: parsed.had_unclosed_lists,
        depth_capped: parsed.depth_capped,
        ..SchematicDoc::default()
    };

    let mut wire_kinds: Vec<WireKind> = Vec::new();
    let mut power_pin_nets: Vec<(usize, usize, String)> = Vec::new();

    if let Some(children) = root.as_list() {
        for child in children.iter().skip(1) {
            match child.tag() {
                Some("symbol") => {
                    let sym_idx = doc.symbols.len();
                    let sym = parse_placed_symbol(
                        child,
                        &root_uuid,
                        &raw_lib_defs,
                        &mut resolved_cache,
                        &sym_instances,
                    );
                    if is_power_symbol(&sym) && !sym.value.is_empty() && sym.value != "~" {
                        for (pin_idx, pin) in sym.pins.iter().enumerate() {
                            if sym.pins.len() == 1
                                || pin.elec_type == "power_in"
                                || pin.elec_type == "power_out"
                            {
                                power_pin_nets.push((sym_idx, pin_idx, sym.value.clone()));
                            }
                        }
                    }
                    doc.symbols.push(sym);
                }
                Some("wire") => {
                    let pts = child.collect_pts();
                    if pts.len() >= 2 {
                        let bbox = bbox_of_pts(&pts);
                        doc.wires.push(SchWire {
                            pts,
                            is_bus: false,
                            width: extract_stroke_width(child, DEFAULT_WIRE_WIDTH_MM),
                            net_id: None,
                            bbox,
                        });
                        wire_kinds.push(WireKind::Electrical);
                    }
                }
                Some("bus") => {
                    let pts = child.collect_pts();
                    if pts.len() >= 2 {
                        let bbox = bbox_of_pts(&pts);
                        doc.wires.push(SchWire {
                            pts,
                            is_bus: true,
                            width: extract_stroke_width(child, DEFAULT_BUS_WIDTH_MM),
                            net_id: None,
                            bbox,
                        });
                        wire_kinds.push(WireKind::Bus);
                    }
                }
                Some("bus_entry") => {
                    if let (Some((x, y, _)), Some([dx, dy])) =
                        (child.child_at(), child.child_xy("size"))
                    {
                        let pts = vec![[x, y], [x + dx, y + dy]];
                        let bbox = bbox_of_pts(&pts);
                        doc.wires.push(SchWire {
                            pts,
                            is_bus: false,
                            width: extract_stroke_width(child, DEFAULT_WIRE_WIDTH_MM),
                            net_id: None,
                            bbox,
                        });
                        wire_kinds.push(WireKind::BusEntry);
                    }
                }
                Some("junction") => {
                    if let Some((x, y, _)) = child.child_at() {
                        doc.junctions.push(SchJunction {
                            at: [x, y],
                            net_id: None,
                        });
                    }
                }
                Some("no_connect") => {
                    if let Some((x, y, _)) = child.child_at() {
                        doc.no_connects.push(SchNoConnect { at: [x, y] });
                    }
                }
                Some("label") => {
                    if let Some(lbl) = parse_label(child, LabelKind::Local) {
                        doc.labels.push(lbl);
                    }
                }
                Some("global_label") => {
                    if let Some(lbl) = parse_label(child, LabelKind::Global) {
                        doc.labels.push(lbl);
                    }
                }
                Some("hierarchical_label") => {
                    if let Some(lbl) = parse_label(child, LabelKind::Hierarchical) {
                        doc.labels.push(lbl);
                    }
                }
                Some("sheet") => {
                    if let Some(sheet) = parse_sheet(child) {
                        doc.sheets.push(sheet);
                    }
                }
                Some("text") => {
                    if let Some(txt) = parse_text(child) {
                        doc.texts.push(txt);
                    }
                }
                Some("text_box") => {
                    if let Some(txt) = parse_text(child) {
                        doc.texts.push(txt);
                    }
                    if let Some(frame) = parse_text_box_frame(child) {
                        doc.wires.push(frame);
                        wire_kinds.push(WireKind::Graphic);
                    }
                }
                Some("polyline" | "rectangle" | "circle" | "arc" | "bezier") => {
                    if let Some(gwire) = parse_top_level_graphic_as_wire(child) {
                        doc.wires.push(gwire);
                        wire_kinds.push(WireKind::Graphic);
                    }
                }
                _ => {}
            }
        }
    }

    assign_electrical_nets(&mut doc, &wire_kinds, &power_pin_nets);
    doc.bounds = compute_schematic_bounds(&doc);
    Ok(doc)
}

/// Parse a standalone KiCad symbol library (`.kicad_sym`) into a catalog [`SchematicDoc`]
/// laid out in a clean non-overlapping grid.
pub fn parse_symbol_lib(src: &str) -> Result<SchematicDoc, String> {
    let parsed =
        parse_root(src).ok_or_else(|| "Empty or invalid KiCad symbol library".to_owned())?;
    let root = parsed.root;
    if root.tag() != Some("kicad_symbol_lib") {
        return Err(format!(
            "Expected (kicad_symbol_lib ...) root, found ({})",
            root.tag().unwrap_or("<atom>")
        ));
    }

    let (order, raw_defs) = parse_lib_symbol_map(&root);
    let mut resolved_cache: HashMap<String, LibSymbolDef> = HashMap::new();

    let mut local_symbols: Vec<SchSymbol> = Vec::with_capacity(order.len());
    for (idx, name) in order.iter().enumerate() {
        let resolved = lookup_resolved_symbol(name, &raw_defs, &mut resolved_cache);
        let unit = resolved
            .as_ref()
            .map(choose_catalog_unit)
            .unwrap_or(1);

        let default_ref = resolved
            .as_ref()
            .map(|d| d.default_reference.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "U".to_owned());
        let default_fp = resolved
            .as_ref()
            .map(|d| d.default_footprint.clone())
            .unwrap_or_default();

        let sym = instantiate_symbol(
            format!("lib-sym-{idx}"),
            default_ref,
            name.clone(),
            name.clone(),
            default_fp,
            [0.0, 0.0],
            0.0,
            false,
            false,
            unit,
            1,
            false,
            resolved.as_ref(),
        );
        local_symbols.push(sym);
    }

    let total_syms = local_symbols.len();
    let cols = if total_syms == 0 {
        1
    } else {
        ((total_syms as f64 * 1.75_f64).sqrt().ceil() as usize).clamp(4, 16)
    };
    let rows = total_syms.div_ceil(cols).max(1);

    let pad_x = 14.0;
    let pad_y = 16.0;
    let mut col_widths = vec![24.0f64; cols];
    let mut row_heights = vec![20.0f64; rows];

    for (idx, sym) in local_symbols.iter().enumerate() {
        let c = idx % cols;
        let r = idx / cols;
        let w = sym.bbox.width().max(10.0) + pad_x;
        let h = sym.bbox.height().max(8.0) + pad_y;
        col_widths[c] = col_widths[c].max(w);
        row_heights[r] = row_heights[r].max(h);
    }

    let mut col_x = vec![0.0f64; cols];
    let mut acc_x = 0.0;
    for c in 0..cols {
        col_x[c] = acc_x;
        acc_x += col_widths[c];
    }

    let mut row_y = vec![0.0f64; rows];
    let mut acc_y = 0.0;
    for r in 0..rows {
        row_y[r] = acc_y;
        acc_y += row_heights[r];
    }

    for (idx, sym) in local_symbols.iter_mut().enumerate() {
        let c = idx % cols;
        let r = idx / cols;
        let target_cx = col_x[c] + col_widths[c] * 0.5;
        let target_cy = row_y[r] + row_heights[r] * 0.5;
        let cur_center = sym.bbox.center();
        let dx = target_cx - cur_center[0];
        let dy = target_cy - cur_center[1];
        translate_sch_symbol(sym, dx, dy);
    }

    let mut doc = SchematicDoc {
        title: format!("Symbol Library ({total_syms} symbols)"),
        paper_size: None,
        symbols: local_symbols,
        had_unclosed_lists: parsed.had_unclosed_lists,
        depth_capped: parsed.depth_capped,
        ..SchematicDoc::default()
    };
    doc.bounds = compute_schematic_bounds(&doc);
    Ok(doc)
}

fn parse_paper_size(root: &Sexpr<'_>) -> Option<[f64; 2]> {
    let paper = root
        .child_by_tag("paper")
        .or_else(|| root.child_by_tag("page"))?;
    let kind = paper.atom_at(1)?;
    let portrait = paper.has_flag("portrait");

    if kind.eq_ignore_ascii_case("User") {
        let w = paper.f64_at(2)?;
        let h = paper.f64_at(3)?;
        if w > 0.0 && h > 0.0 {
            return Some(if portrait { [h, w] } else { [w, h] });
        }
        return None;
    }

    let [w, h] = match kind {
        "A0" => [1189.0, 841.0],
        "A1" => [841.0, 594.0],
        "A2" => [594.0, 420.0],
        "A3" => [420.0, 297.0],
        "A4" => [297.0, 210.0],
        "A5" => [210.0, 148.0],
        "USLetter" | "A" => [279.4, 215.9],
        "USLegal" => [355.6, 215.9],
        "USLedger" | "B" => [431.8, 279.4],
        "C" => [558.8, 431.8],
        "D" => [863.6, 558.8],
        "E" => [1117.6, 863.6],
        _ => return None,
    };
    Some(if portrait { [h, w] } else { [w, h] })
}

fn parse_lib_symbol_map(container: &Sexpr<'_>) -> (Vec<String>, HashMap<String, LibSymbolDef>) {
    let mut order = Vec::new();
    let mut map = HashMap::new();
    for sym_node in container.children_by_tag("symbol") {
        if let Some((name, def)) = parse_single_lib_symbol(sym_node) {
            if !map.contains_key(&name) {
                order.push(name.clone());
            }
            map.insert(name, def);
        }
    }
    (order, map)
}

fn parse_single_lib_symbol(node: &Sexpr<'_>) -> Option<(String, LibSymbolDef)> {
    let name = node.atom_at(1)?.to_owned();
    let extends = node.child_atom("extends").map(|s| s.to_owned());
    let default_reference = node.extract_property("Reference").unwrap_or("").to_owned();
    let default_value = node.extract_property("Value").unwrap_or("").to_owned();
    let default_footprint = node.extract_property("Footprint").unwrap_or("").to_owned();

    let mut sub_symbols = Vec::new();

    // Direct graphics/pins on the top-level symbol (rare/hand-authored files).
    let mut root_prims = Vec::new();
    let mut root_pins = Vec::new();
    parse_lib_prims_and_pins(node, &mut root_prims, &mut root_pins);
    if !root_prims.is_empty() || !root_pins.is_empty() {
        sub_symbols.push(LibSubSymbol {
            unit: 0,
            style: 0,
            prims: root_prims,
            pins: root_pins,
        });
    }

    for sub in node.children_by_tag("symbol") {
        let sub_name = sub.atom_at(1).unwrap_or("");
        let (unit, style) = parse_sub_symbol_unit_style(sub_name);
        let mut prims = Vec::new();
        let mut pins = Vec::new();
        parse_lib_prims_and_pins(sub, &mut prims, &mut pins);
        if !prims.is_empty() || !pins.is_empty() {
            sub_symbols.push(LibSubSymbol {
                unit,
                style,
                prims,
                pins,
            });
        }
    }

    Some((
        name,
        LibSymbolDef {
            extends,
            default_reference,
            default_value,
            default_footprint,
            sub_symbols,
        },
    ))
}

fn parse_sub_symbol_unit_style(name: &str) -> (u32, u32) {
    let mut parts = name.rsplitn(3, '_');
    let style = parts.next().and_then(|s| s.parse::<u32>().ok());
    let unit = parts.next().and_then(|s| s.parse::<u32>().ok());
    match (unit, style) {
        (Some(u), Some(s)) => (u, s),
        _ => (0, 0),
    }
}

fn parse_lib_prims_and_pins(node: &Sexpr<'_>, prims: &mut Vec<LibPrim>, pins: &mut Vec<LibPin>) {
    let Some(items) = node.as_list() else {
        return;
    };
    for child in items.iter().skip(1) {
        match child.tag() {
            Some("rectangle") => {
                if let (Some(start), Some(end)) = (child.child_xy("start"), child.child_xy("end")) {
                    prims.push(LibPrim::Rect {
                        start,
                        end,
                        width: extract_stroke_width(child, DEFAULT_SYM_STROKE_MM),
                        fill: extract_fill(child),
                    });
                }
            }
            Some("polyline") => {
                let pts = child.collect_pts();
                if pts.len() >= 2 {
                    prims.push(LibPrim::Polyline {
                        pts,
                        width: extract_stroke_width(child, DEFAULT_SYM_STROKE_MM),
                        fill: extract_fill(child),
                    });
                }
            }
            Some("circle") => {
                if let (Some(center), Some(radius)) =
                    (child.child_xy("center"), child.child_f64("radius"))
                {
                    if radius.abs() > 0.0 {
                        prims.push(LibPrim::Circle {
                            center,
                            radius: radius.abs(),
                            width: extract_stroke_width(child, DEFAULT_SYM_STROKE_MM),
                            fill: extract_fill(child),
                        });
                    }
                }
            }
            Some("arc") => {
                if let (Some(start), Some(mid), Some(end)) = (
                    child.child_xy("start"),
                    child.child_xy("mid"),
                    child.child_xy("end"),
                ) {
                    let pts = tessellate_arc_3pt(start, mid, end, 24);
                    if pts.len() >= 2 {
                        prims.push(LibPrim::Polyline {
                            pts,
                            width: extract_stroke_width(child, DEFAULT_SYM_STROKE_MM),
                            fill: extract_fill(child),
                        });
                    }
                }
            }
            Some("bezier") => {
                let raw = child.collect_pts();
                let pts = tessellate_bezier_chain(&raw, 16);
                if pts.len() >= 2 {
                    prims.push(LibPrim::Polyline {
                        pts,
                        width: extract_stroke_width(child, DEFAULT_SYM_STROKE_MM),
                        fill: extract_fill(child),
                    });
                }
            }
            Some("pin") => {
                if let Some(pin) = parse_lib_pin(child) {
                    pins.push(pin);
                }
            }
            _ => {}
        }
    }
}

fn parse_lib_pin(pin: &Sexpr<'_>) -> Option<LibPin> {
    let elec_type = pin.atom_at(1).unwrap_or("unspecified").to_owned();
    let (px, py, angle_deg) = pin.child_at()?;
    let length = pin.child_f64("length").unwrap_or(2.54).max(0.0);
    let (sin, cos) = angle_deg.to_radians().sin_cos();
    let tip = [px, py];
    let body = [px + length * cos, py + length * sin];

    let raw_name = pin.child_atom("name").unwrap_or("");
    let name = if raw_name == "~" {
        String::new()
    } else {
        raw_name.to_owned()
    };
    let raw_num = pin.child_atom("number").unwrap_or("");
    let number = if raw_num == "~" {
        String::new()
    } else {
        raw_num.to_owned()
    };

    Some(LibPin {
        number,
        name,
        elec_type,
        tip,
        body,
        hidden: pin.has_flag("hide"),
    })
}

fn lookup_resolved_symbol(
    key: &str,
    raw_defs: &HashMap<String, LibSymbolDef>,
    cache: &mut HashMap<String, LibSymbolDef>,
) -> Option<LibSymbolDef> {
    if let Some(cached) = cache.get(key) {
        return Some(cached.clone());
    }
    let mut visited = HashSet::new();
    let resolved = resolve_lib_symbol(key, raw_defs, 0, &mut visited)?;
    cache.insert(key.to_owned(), resolved.clone());
    Some(resolved)
}

fn resolve_lib_symbol(
    key: &str,
    raw_defs: &HashMap<String, LibSymbolDef>,
    depth: usize,
    visited: &mut HashSet<String>,
) -> Option<LibSymbolDef> {
    if depth > MAX_EXTENDS_DEPTH || !visited.insert(key.to_owned()) {
        return None;
    }

    let def = raw_defs.get(key)?;
    let Some(parent_raw) = def.extends.as_deref() else {
        return Some(def.clone());
    };

    let parent_key = if raw_defs.contains_key(parent_raw) {
        Some(parent_raw.to_owned())
    } else if let Some((lib_prefix, _)) = key.split_once(':') {
        let qualified = format!("{lib_prefix}:{parent_raw}");
        if raw_defs.contains_key(&qualified) {
            Some(qualified)
        } else {
            None
        }
    } else {
        None
    };

    let Some(parent_key) = parent_key else {
        return Some(def.clone());
    };

    let Some(mut merged) = resolve_lib_symbol(&parent_key, raw_defs, depth + 1, visited) else {
        return Some(def.clone());
    };

    if !def.default_reference.is_empty() {
        merged.default_reference = def.default_reference.clone();
    }
    if !def.default_value.is_empty() {
        merged.default_value = def.default_value.clone();
    }
    if !def.default_footprint.is_empty() {
        merged.default_footprint = def.default_footprint.clone();
    }
    merged.sub_symbols.extend(def.sub_symbols.iter().cloned());
    merged.extends = None;
    Some(merged)
}

fn parse_symbol_instances_map(root: &Sexpr<'_>) -> HashMap<String, SymbolInstanceOverride> {
    let mut out = HashMap::new();
    let Some(inst) = root.child_by_tag("symbol_instances") else {
        return out;
    };
    for path_node in inst.children_by_tag("path") {
        let Some(raw_path) = path_node.atom_at(1) else {
            continue;
        };
        let key = raw_path
            .rsplit('/')
            .next()
            .unwrap_or(raw_path)
            .to_owned();
        if key.is_empty() {
            continue;
        }
        let ov = SymbolInstanceOverride {
            reference: path_node
                .child_atom("reference")
                .filter(|s| !s.is_empty())
                .map(|s| s.to_owned()),
            value: path_node
                .child_atom("value")
                .filter(|s| !s.is_empty())
                .map(|s| s.to_owned()),
            footprint: path_node
                .child_atom("footprint")
                .filter(|s| !s.is_empty())
                .map(|s| s.to_owned()),
            unit: path_node
                .child_by_tag("unit")
                .and_then(|u| u.usize_at(1))
                .filter(|&u| u > 0)
                .map(|u| u as u32),
        };
        out.entry(key).or_insert(ov);
    }
    out
}

fn extract_inline_instance_override(
    sym: &Sexpr<'_>,
    root_uuid: &str,
) -> Option<SymbolInstanceOverride> {
    let instances = sym.child_by_tag("instances")?;
    let root_path_match = if root_uuid.is_empty() {
        None
    } else {
        Some(format!("/{root_uuid}"))
    };

    let mut best_rank: u8 = 0;
    let mut best: Option<SymbolInstanceOverride> = None;

    for proj in instances.children_by_tag("project") {
        for path_node in proj.children_by_tag("path") {
            let path_str = path_node.atom_at(1).unwrap_or("");
            let reference = path_node
                .child_atom("reference")
                .filter(|s| !s.is_empty())
                .map(|s| s.to_owned());
            let unit = path_node
                .child_by_tag("unit")
                .and_then(|u| u.usize_at(1))
                .filter(|&u| u > 0)
                .map(|u| u as u32);
            let value = path_node
                .child_atom("value")
                .filter(|s| !s.is_empty())
                .map(|s| s.to_owned());
            let footprint = path_node
                .child_atom("footprint")
                .filter(|s| !s.is_empty())
                .map(|s| s.to_owned());

            let matches_root = root_path_match
                .as_deref()
                .is_some_and(|rp| path_str == rp || path_str.ends_with(rp));
            let annotated = reference.as_deref().is_some_and(|r| !r.ends_with('?'));

            let rank = match (matches_root, annotated) {
                (true, true) => 4,
                (false, true) => 3,
                (true, false) => 2,
                (false, false) => 1,
            };

            if rank > best_rank {
                best_rank = rank;
                best = Some(SymbolInstanceOverride {
                    reference,
                    value,
                    footprint,
                    unit,
                });
            }
        }
    }

    best
}

fn parse_placed_symbol(
    node: &Sexpr<'_>,
    root_uuid: &str,
    raw_lib_defs: &HashMap<String, LibSymbolDef>,
    resolved_cache: &mut HashMap<String, LibSymbolDef>,
    sym_instances: &HashMap<String, SymbolInstanceOverride>,
) -> SchSymbol {
    let lib_id = node.child_atom("lib_id").unwrap_or("").to_owned();
    let lib_name = node.child_atom("lib_name");
    let (x, y, angle_deg) = node.child_at().unwrap_or((0.0, 0.0, 0.0));

    let mut mirror_x = false;
    let mut mirror_y = false;
    for m in node.children_by_tag("mirror") {
        if let Some(axis) = m.atom_at(1) {
            if axis.contains('x') || axis.contains('X') {
                mirror_x = true;
            }
            if axis.contains('y') || axis.contains('Y') {
                mirror_y = true;
            }
        }
    }

    let mut unit = node
        .child_by_tag("unit")
        .and_then(|u| u.usize_at(1))
        .filter(|&u| u > 0)
        .map(|u| u as u32)
        .unwrap_or(1);
    let convert = node
        .child_by_tag("convert")
        .and_then(|c| c.usize_at(1))
        .filter(|&c| c > 0)
        .map(|c| c as u32)
        .unwrap_or(1);

    let dnp = node.has_flag("dnp");
    let uuid = node.extract_uuid().unwrap_or("").to_owned();

    let mut reference = node.extract_property("Reference").unwrap_or("").to_owned();
    let mut value = node.extract_property("Value").unwrap_or("").to_owned();
    let mut footprint = node.extract_property("Footprint").unwrap_or("").to_owned();

    // KiCad 7/8/9 inline `(instances ...)` override.
    let mut applied_inline_ref = false;
    if let Some(ov) = extract_inline_instance_override(node, root_uuid) {
        if let Some(r) = ov.reference {
            reference = r;
            applied_inline_ref = true;
        }
        if let Some(u) = ov.unit {
            unit = u;
        }
        if value.is_empty() {
            if let Some(v) = ov.value {
                value = v;
            }
        }
        if footprint.is_empty() {
            if let Some(f) = ov.footprint {
                footprint = f;
            }
        }
    }

    // KiCad 6/7 root `(symbol_instances ...)` fallback.
    if !uuid.is_empty() {
        if let Some(ov) = sym_instances.get(&uuid) {
            if !applied_inline_ref && (reference.is_empty() || reference.ends_with('?')) {
                if let Some(r) = &ov.reference {
                    reference = r.clone();
                }
            }
            if value.is_empty() {
                if let Some(v) = &ov.value {
                    value = v.clone();
                }
            }
            if footprint.is_empty() {
                if let Some(f) = &ov.footprint {
                    footprint = f.clone();
                }
            }
            if let Some(u) = ov.unit {
                if !applied_inline_ref {
                    unit = u;
                }
            }
        }
    }

    // Match library symbol definition: `lib_name` first, then `lib_id`, then suffix after ':'.
    let lib_def = lib_name
        .and_then(|ln| lookup_resolved_symbol(ln, raw_lib_defs, resolved_cache))
        .or_else(|| lookup_resolved_symbol(&lib_id, raw_lib_defs, resolved_cache))
        .or_else(|| {
            lib_id
                .split_once(':')
                .and_then(|(_, short)| lookup_resolved_symbol(short, raw_lib_defs, resolved_cache))
        });

    if let Some(def) = &lib_def {
        if reference.is_empty() {
            reference = def.default_reference.clone();
        }
        if value.is_empty() {
            value = def.default_value.clone();
        }
        if footprint.is_empty() {
            footprint = def.default_footprint.clone();
        }
    }

    instantiate_symbol(
        uuid,
        reference,
        value,
        lib_id,
        footprint,
        [x, y],
        angle_deg,
        mirror_x,
        mirror_y,
        unit,
        convert,
        dnp,
        lib_def.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
fn instantiate_symbol(
    uuid: String,
    reference: String,
    value: String,
    lib_id: String,
    footprint: String,
    at: [f64; 2],
    angle_deg: f64,
    mirror_x: bool,
    mirror_y: bool,
    unit: u32,
    convert: u32,
    dnp: bool,
    lib_def: Option<&LibSymbolDef>,
) -> SchSymbol {
    let mut prims = Vec::new();
    let mut pins = Vec::new();

    if let Some(def) = lib_def {
        collect_transformed_sub_symbols(
            def,
            unit,
            convert,
            at,
            angle_deg,
            mirror_x,
            mirror_y,
            &mut prims,
            &mut pins,
        );
        if prims.is_empty() && pins.is_empty() && (unit != 1 || convert != 1) {
            collect_transformed_sub_symbols(
                def,
                1,
                1,
                at,
                angle_deg,
                mirror_x,
                mirror_y,
                &mut prims,
                &mut pins,
            );
        }
    }

    if prims.is_empty() && pins.is_empty() {
        prims.push(fallback_symbol_rect(at));
    }

    let mut bbox = BBox::empty();
    for prim in &prims {
        include_prim_bbox(&mut bbox, prim);
    }
    for pin in &pins {
        bbox.include(pin.tip);
        bbox.include(pin.body);
    }
    if !bbox.valid {
        bbox.include(at);
    }

    SchSymbol {
        uuid,
        reference,
        value,
        lib_id,
        footprint,
        at,
        angle_deg,
        mirror_x,
        mirror_y,
        unit,
        dnp,
        prims,
        pins,
        bbox,
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_transformed_sub_symbols(
    def: &LibSymbolDef,
    placed_unit: u32,
    placed_convert: u32,
    at: [f64; 2],
    angle_deg: f64,
    mirror_x: bool,
    mirror_y: bool,
    prims: &mut Vec<SchPrim>,
    pins: &mut Vec<SchPin>,
) {
    for sub in &def.sub_symbols {
        let unit_ok = sub.unit == 0 || sub.unit == placed_unit;
        let style_ok = sub.style == 0 || sub.style == placed_convert;
        if !unit_ok || !style_ok {
            continue;
        }
        for lp in &sub.prims {
            if let Some(tp) = transform_lib_prim(lp, at, angle_deg, mirror_x, mirror_y) {
                prims.push(tp);
            }
        }
        for lpin in &sub.pins {
            let tip = sch_lib_to_sheet(lpin.tip, at, angle_deg, mirror_x, mirror_y);
            let body = sch_lib_to_sheet(lpin.body, at, angle_deg, mirror_x, mirror_y);
            pins.push(SchPin {
                number: lpin.number.clone(),
                name: lpin.name.clone(),
                elec_type: lpin.elec_type.clone(),
                tip,
                body,
                hidden: lpin.hidden,
                net_id: None,
            });
        }
    }
}

fn transform_lib_prim(
    prim: &LibPrim,
    at: [f64; 2],
    angle_deg: f64,
    mirror_x: bool,
    mirror_y: bool,
) -> Option<SchPrim> {
    match prim {
        LibPrim::Rect {
            start,
            end,
            width,
            fill,
        } => {
            if is_right_angle(angle_deg) {
                let a = sch_lib_to_sheet(*start, at, angle_deg, mirror_x, mirror_y);
                let b = sch_lib_to_sheet(*end, at, angle_deg, mirror_x, mirror_y);
                Some(SchPrim::Rect {
                    min: [a[0].min(b[0]), a[1].min(b[1])],
                    max: [a[0].max(b[0]), a[1].max(b[1])],
                    width: *width,
                    fill: *fill,
                })
            } else {
                let corners = [
                    *start,
                    [end[0], start[1]],
                    *end,
                    [start[0], end[1]],
                    *start,
                ];
                let pts = corners
                    .into_iter()
                    .map(|p| sch_lib_to_sheet(p, at, angle_deg, mirror_x, mirror_y))
                    .collect();
                Some(SchPrim::Polyline {
                    pts,
                    width: *width,
                    fill: *fill,
                })
            }
        }
        LibPrim::Polyline { pts, width, fill } => {
            if pts.len() < 2 {
                return None;
            }
            let tpts = pts
                .iter()
                .map(|p| sch_lib_to_sheet(*p, at, angle_deg, mirror_x, mirror_y))
                .collect();
            Some(SchPrim::Polyline {
                pts: tpts,
                width: *width,
                fill: *fill,
            })
        }
        LibPrim::Circle {
            center,
            radius,
            width,
            fill,
        } => {
            let tc = sch_lib_to_sheet(*center, at, angle_deg, mirror_x, mirror_y);
            Some(SchPrim::Circle {
                center: tc,
                radius: *radius,
                width: *width,
                fill: *fill,
            })
        }
    }
}

fn fallback_symbol_rect(at: [f64; 2]) -> SchPrim {
    SchPrim::Rect {
        min: [at[0] - 6.0, at[1] - 4.0],
        max: [at[0] + 6.0, at[1] + 4.0],
        width: DEFAULT_SYM_STROKE_MM,
        fill: true,
    }
}

fn include_prim_bbox(bbox: &mut BBox, prim: &SchPrim) {
    match prim {
        SchPrim::Polyline { pts, .. } => {
            for pt in pts {
                bbox.include(*pt);
            }
        }
        SchPrim::Rect { min, max, .. } => {
            bbox.include(*min);
            bbox.include(*max);
        }
        SchPrim::Circle { center, radius, .. } => {
            let r = radius.abs();
            bbox.include([center[0] - r, center[1] - r]);
            bbox.include([center[0] + r, center[1] + r]);
        }
    }
}

fn parse_label(node: &Sexpr<'_>, kind: LabelKind) -> Option<SchLabel> {
    let text = node.atom_at(1).unwrap_or("").to_owned();
    let (x, y, angle_deg) = node.child_at()?;
    let shape = node.child_atom("shape").unwrap_or("").to_owned();
    Some(SchLabel {
        kind,
        text,
        at: [x, y],
        angle_deg,
        shape,
        net_id: None,
    })
}

fn parse_sheet(node: &Sexpr<'_>) -> Option<SchSheet> {
    let (x, y, _) = node.child_at()?;
    let size = node.child_xy("size").unwrap_or([25.4, 25.4]);
    let name = node
        .extract_property("Sheetname")
        .or_else(|| node.extract_property("Sheet name"))
        .unwrap_or("")
        .to_owned();
    let file = node
        .extract_property("Sheetfile")
        .or_else(|| node.extract_property("Sheet file"))
        .unwrap_or("")
        .to_owned();

    let mut pins = Vec::new();
    for pin in node.children_by_tag("pin") {
        let pin_name = pin.atom_at(1).unwrap_or("").to_owned();
        if let Some((px, py, _)) = pin.child_at() {
            pins.push((pin_name, [px, py]));
        }
    }

    Some(SchSheet {
        name,
        file,
        at: [x, y],
        size,
        pins,
    })
}

fn parse_text(node: &Sexpr<'_>) -> Option<SchText> {
    let text = node.atom_at(1).unwrap_or("").to_owned();
    if text.is_empty() {
        return None;
    }
    let (x, y, _) = node.child_at()?;
    let size = extract_font_size(node, 1.27);
    Some(SchText {
        text,
        at: [x, y],
        size,
    })
}

fn parse_text_box_frame(node: &Sexpr<'_>) -> Option<SchWire> {
    let stroke_type = node
        .child_by_tag("stroke")
        .and_then(|s| s.child_atom("type"))
        .unwrap_or("solid");
    if stroke_type.eq_ignore_ascii_case("none") {
        return None;
    }
    let (x, y, _) = node.child_at()?;
    let [w, h] = node.child_xy("size")?;
    if w.abs() < 1e-6 || h.abs() < 1e-6 {
        return None;
    }
    let pts = vec![[x, y], [x + w, y], [x + w, y + h], [x, y + h], [x, y]];
    let bbox = bbox_of_pts(&pts);
    Some(SchWire {
        pts,
        is_bus: false,
        width: extract_stroke_width(node, DEFAULT_WIRE_WIDTH_MM),
        net_id: None,
        bbox,
    })
}

fn parse_top_level_graphic_as_wire(node: &Sexpr<'_>) -> Option<SchWire> {
    let pts = match node.tag()? {
        "polyline" => node.collect_pts(),
        "rectangle" => {
            let a = node.child_xy("start")?;
            let b = node.child_xy("end")?;
            vec![a, [b[0], a[1]], b, [a[0], b[1]], a]
        }
        "circle" => {
            let c = node.child_xy("center")?;
            let r = node.child_f64("radius")?.abs();
            if r <= 0.0 {
                return None;
            }
            let segs = 32usize;
            let mut ring = Vec::with_capacity(segs + 1);
            for i in 0..=segs {
                let ang = std::f64::consts::TAU * (i as f64 / segs as f64);
                let (sin, cos) = ang.sin_cos();
                ring.push([c[0] + r * cos, c[1] + r * sin]);
            }
            ring
        }
        "arc" => {
            let start = node.child_xy("start")?;
            let mid = node.child_xy("mid")?;
            let end = node.child_xy("end")?;
            tessellate_arc_3pt(start, mid, end, 24)
        }
        "bezier" => {
            let raw = node.collect_pts();
            tessellate_bezier_chain(&raw, 16)
        }
        _ => return None,
    };

    if pts.len() < 2 {
        return None;
    }
    let bbox = bbox_of_pts(&pts);
    Some(SchWire {
        pts,
        is_bus: false,
        width: extract_stroke_width(node, DEFAULT_WIRE_WIDTH_MM),
        net_id: None,
        bbox,
    })
}

fn extract_fill(node: &Sexpr<'_>) -> bool {
    let Some(fill) = node.child_by_tag("fill") else {
        return false;
    };
    if let Some(kind) = fill.child_atom("type").or_else(|| fill.atom_at(1)) {
        return !kind.eq_ignore_ascii_case("none") && !kind.eq_ignore_ascii_case("no");
    }
    false
}

fn extract_font_size(node: &Sexpr<'_>, default_sz: f64) -> f64 {
    node.child_by_tag("effects")
        .and_then(|e| e.child_by_tag("font"))
        .and_then(|f| f.child_xy("size"))
        .map(|[sx, sy]| sx.abs().max(sy.abs()))
        .filter(|&s| s > 0.0)
        .unwrap_or(default_sz)
}

fn is_power_symbol(sym: &SchSymbol) -> bool {
    sym.reference.starts_with("#PWR") || sym.lib_id.starts_with("power:")
}

fn choose_catalog_unit(def: &LibSymbolDef) -> u32 {
    let has_unit_1 = def
        .sub_symbols
        .iter()
        .any(|s| s.unit == 1 && (!s.prims.is_empty() || !s.pins.is_empty()));
    if has_unit_1 {
        return 1;
    }
    def.sub_symbols
        .iter()
        .filter(|s| s.unit > 0 && (!s.prims.is_empty() || !s.pins.is_empty()))
        .map(|s| s.unit)
        .min()
        .unwrap_or(1)
}

fn translate_sch_symbol(sym: &mut SchSymbol, dx: f64, dy: f64) {
    sym.at = [sym.at[0] + dx, sym.at[1] + dy];
    for prim in &mut sym.prims {
        match prim {
            SchPrim::Polyline { pts, .. } => {
                for pt in pts {
                    pt[0] += dx;
                    pt[1] += dy;
                }
            }
            SchPrim::Rect { min, max, .. } => {
                min[0] += dx;
                min[1] += dy;
                max[0] += dx;
                max[1] += dy;
            }
            SchPrim::Circle { center, .. } => {
                center[0] += dx;
                center[1] += dy;
            }
        }
    }
    for pin in &mut sym.pins {
        pin.tip = [pin.tip[0] + dx, pin.tip[1] + dy];
        pin.body = [pin.body[0] + dx, pin.body[1] + dy];
    }
    if sym.bbox.valid {
        sym.bbox.min = [sym.bbox.min[0] + dx, sym.bbox.min[1] + dy];
        sym.bbox.max = [sym.bbox.max[0] + dx, sym.bbox.max[1] + dy];
    }
}

// ---------------------------------------------------------------------------
// Electrical Netlist Union-Find
// ---------------------------------------------------------------------------

struct UnionFind {
    parent: Vec<usize>,
    rank: Vec<u8>,
}

impl UnionFind {
    fn new() -> Self {
        Self {
            parent: Vec::new(),
            rank: Vec::new(),
        }
    }

    fn push(&mut self) -> usize {
        let id = self.parent.len();
        self.parent.push(id);
        self.rank.push(0);
        id
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            let p = self.parent[x];
            self.parent[x] = self.parent[p];
            x = p;
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        if self.rank[ra] < self.rank[rb] {
            self.parent[ra] = rb;
        } else if self.rank[ra] > self.rank[rb] {
            self.parent[rb] = ra;
        } else {
            self.parent[rb] = ra;
            self.rank[ra] = self.rank[ra].saturating_add(1);
        }
    }
}

fn quantize_sch(pt: [f64; 2]) -> (i64, i64) {
    ((pt[0] * 100.0).round() as i64, (pt[1] * 100.0).round() as i64)
}

fn assign_electrical_nets(
    doc: &mut SchematicDoc,
    wire_kinds: &[WireKind],
    power_pin_nets: &[(usize, usize, String)],
) {
    let mut uf = UnionFind::new();
    let mut pt_nodes: HashMap<(i64, i64), usize> = HashMap::new();
    let mut label_nodes: HashMap<String, usize> = HashMap::new();

    let mut get_pt = |uf: &mut UnionFind, pt: [f64; 2]| -> usize {
        let key = quantize_sch(pt);
        *pt_nodes.entry(key).or_insert_with(|| uf.push())
    };

    // 1. Electrical wire endpoints & polyline chains (ignoring buses/graphics/bus_entries).
    let mut wire_uf_node: Vec<Option<usize>> = vec![None; doc.wires.len()];
    let mut electrical_wire_indices: Vec<usize> = Vec::new();
    for (idx, wire) in doc.wires.iter().enumerate() {
        if wire_kinds.get(idx).copied() != Some(WireKind::Electrical) || wire.pts.is_empty() {
            continue;
        }
        let first = get_pt(&mut uf, wire.pts[0]);
        for pt in wire.pts.iter().skip(1) {
            let next = get_pt(&mut uf, *pt);
            uf.union(first, next);
        }
        wire_uf_node[idx] = Some(first);
        electrical_wire_indices.push(idx);
    }

    // 2. Symbol pin tips.
    let mut pin_uf_nodes: Vec<Vec<usize>> = Vec::with_capacity(doc.symbols.len());
    for sym in &doc.symbols {
        let mut nodes = Vec::with_capacity(sym.pins.len());
        for pin in &sym.pins {
            nodes.push(get_pt(&mut uf, pin.tip));
        }
        pin_uf_nodes.push(nodes);
    }

    // 3. Power symbols tie identically named power nets globally across the sheet.
    for (sym_idx, pin_idx, net_name) in power_pin_nets {
        let pnode = pin_uf_nodes[*sym_idx][*pin_idx];
        let lnode = *label_nodes
            .entry(net_name.clone())
            .or_insert_with(|| uf.push());
        uf.union(pnode, lnode);
    }

    // 4. Junctions (coinciding endpoints AND T-junctions sitting on electrical wire segments).
    let mut junction_uf_nodes: Vec<usize> = Vec::with_capacity(doc.junctions.len());
    for j in &doc.junctions {
        let jnode = get_pt(&mut uf, j.at);
        union_point_with_touching_wires(&mut uf, j.at, jnode, &doc.wires, &electrical_wire_indices, &wire_uf_node);
        junction_uf_nodes.push(jnode);
    }

    // 5. Labels (coinciding endpoints, mid-wire attachment, AND matching local/global/hierarchical names).
    let mut label_uf_nodes: Vec<usize> = Vec::with_capacity(doc.labels.len());
    for lbl in &doc.labels {
        let pnode = get_pt(&mut uf, lbl.at);
        union_point_with_touching_wires(&mut uf, lbl.at, pnode, &doc.wires, &electrical_wire_indices, &wire_uf_node);
        if !lbl.text.is_empty() {
            let name_node = *label_nodes
                .entry(lbl.text.clone())
                .or_insert_with(|| uf.push());
            uf.union(pnode, name_node);
        }
        label_uf_nodes.push(pnode);
    }

    // 6. Sheet pins (optional tie to touching wires & fallback naming).
    let mut sheet_pin_nodes: Vec<(usize, String)> = Vec::new();
    for sheet in &doc.sheets {
        for (pin_name, pin_at) in &sheet.pins {
            let pnode = get_pt(&mut uf, *pin_at);
            union_point_with_touching_wires(
                &mut uf,
                *pin_at,
                pnode,
                &doc.wires,
                &electrical_wire_indices,
                &wire_uf_node,
            );
            if !pin_name.is_empty() {
                sheet_pin_nodes.push((pnode, pin_name.clone()));
            }
        }
    }

    // 7. Determine active components and best deterministic name per root.
    // Priority: 0=Global, 1=Hierarchical, 2=Local, 3=Power, 4=SheetPin, 5=Auto(Pin)
    let mut root_best_name: HashMap<usize, (u8, String)> = HashMap::new();
    let mut root_active: HashSet<usize> = HashSet::new();
    let mut root_pin_count: HashMap<usize, usize> = HashMap::new();

    let mut offer_name = |root: usize, prio: u8, name: String| {
        if name.is_empty() {
            return;
        }
        match root_best_name.get_mut(&root) {
            Some((cur_prio, cur_name)) => {
                if prio < *cur_prio || (prio == *cur_prio && name < *cur_name) {
                    *cur_prio = prio;
                    *cur_name = name;
                }
            }
            None => {
                root_best_name.insert(root, (prio, name));
            }
        }
    };

    for &w_idx in &electrical_wire_indices {
        if let Some(node) = wire_uf_node[w_idx] {
            root_active.insert(uf.find(node));
        }
    }
    for &jnode in &junction_uf_nodes {
        root_active.insert(uf.find(jnode));
    }
    for (lbl, &lnode) in doc.labels.iter().zip(label_uf_nodes.iter()) {
        let root = uf.find(lnode);
        root_active.insert(root);
        let prio = match lbl.kind {
            LabelKind::Global => 0,
            LabelKind::Hierarchical => 1,
            LabelKind::Local => 2,
        };
        offer_name(root, prio, lbl.text.clone());
    }
    for (sym_idx, pin_idx, net_name) in power_pin_nets {
        let root = uf.find(pin_uf_nodes[*sym_idx][*pin_idx]);
        root_active.insert(root);
        offer_name(root, 3, net_name.clone());
    }
    for (pnode, pin_name) in &sheet_pin_nodes {
        let root = uf.find(*pnode);
        offer_name(root, 4, pin_name.clone());
    }
    for (sym_idx, sym) in doc.symbols.iter().enumerate() {
        for (pin_idx, pin) in sym.pins.iter().enumerate() {
            let root = uf.find(pin_uf_nodes[sym_idx][pin_idx]);
            let count = root_pin_count.entry(root).or_insert(0);
            *count += 1;
            if *count >= 2 {
                root_active.insert(root);
            }
            if !sym.reference.is_empty() && !pin.number.is_empty() {
                offer_name(root, 5, format!("Net-({}-Pad{})", sym.reference, pin.number));
            }
        }
    }

    let mut active_roots: Vec<(u8, String, usize)> = Vec::with_capacity(root_active.len());
    let mut unnamed_roots: Vec<usize> = Vec::new();
    for root in root_active {
        if let Some((prio, name)) = root_best_name.remove(&root) {
            active_roots.push((prio, name, root));
        } else {
            unnamed_roots.push(root);
        }
    }
    active_roots.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
    unnamed_roots.sort_unstable();

    let mut root_to_net_id: HashMap<usize, u32> = HashMap::with_capacity(active_roots.len() + unnamed_roots.len());
    let mut net_names: Vec<String> = Vec::with_capacity(active_roots.len() + unnamed_roots.len());

    for (_, name, root) in active_roots {
        let id = net_names.len() as u32;
        net_names.push(name);
        root_to_net_id.insert(root, id);
    }
    for (idx, root) in unnamed_roots.into_iter().enumerate() {
        let id = net_names.len() as u32;
        net_names.push(format!("Net-{}", idx + 1));
        root_to_net_id.insert(root, id);
    }

    // 8. Write net_ids back onto wires, bus entries, pins, labels, and junctions.
    for (idx, wire) in doc.wires.iter_mut().enumerate() {
        match wire_kinds.get(idx).copied() {
            Some(WireKind::Electrical) => {
                if let Some(node) = wire_uf_node[idx] {
                    wire.net_id = root_to_net_id.get(&uf.find(node)).copied();
                }
            }
            Some(WireKind::BusEntry) => {
                let net_a = wire
                    .pts
                    .first()
                    .and_then(|p| pt_nodes.get(&quantize_sch(*p)).copied())
                    .and_then(|n| root_to_net_id.get(&uf.find(n)).copied());
                let net_b = wire
                    .pts
                    .last()
                    .and_then(|p| pt_nodes.get(&quantize_sch(*p)).copied())
                    .and_then(|n| root_to_net_id.get(&uf.find(n)).copied());
                wire.net_id = match (net_a, net_b) {
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (Some(a), Some(b)) if a == b => Some(a),
                    _ => None,
                };
            }
            _ => {
                wire.net_id = None;
            }
        }
    }

    for (sym_idx, sym) in doc.symbols.iter_mut().enumerate() {
        for (pin_idx, pin) in sym.pins.iter_mut().enumerate() {
            let root = uf.find(pin_uf_nodes[sym_idx][pin_idx]);
            pin.net_id = root_to_net_id.get(&root).copied();
        }
    }

    for (lbl, &lnode) in doc.labels.iter_mut().zip(label_uf_nodes.iter()) {
        let root = uf.find(lnode);
        lbl.net_id = root_to_net_id.get(&root).copied();
    }

    for (j, &jnode) in doc.junctions.iter_mut().zip(junction_uf_nodes.iter()) {
        let root = uf.find(jnode);
        j.net_id = root_to_net_id.get(&root).copied();
    }

    doc.net_names = net_names;
}

fn union_point_with_touching_wires(
    uf: &mut UnionFind,
    pt: [f64; 2],
    pt_node: usize,
    wires: &[SchWire],
    electrical_wire_indices: &[usize],
    wire_uf_node: &[Option<usize>],
) {
    const TOL_MM: f64 = 0.02;
    for &w_idx in electrical_wire_indices {
        let wire = &wires[w_idx];
        if !wire.bbox.valid
            || pt[0] < wire.bbox.min[0] - TOL_MM
            || pt[0] > wire.bbox.max[0] + TOL_MM
            || pt[1] < wire.bbox.min[1] - TOL_MM
            || pt[1] > wire.bbox.max[1] + TOL_MM
        {
            continue;
        }
        let Some(wnode) = wire_uf_node[w_idx] else {
            continue;
        };
        for seg in wire.pts.windows(2) {
            if dist_point_to_segment(pt, seg[0], seg[1]) <= TOL_MM {
                uf.union(pt_node, wnode);
                break;
            }
        }
    }
}

fn compute_schematic_bounds(doc: &SchematicDoc) -> BBox {
    let mut entity_bounds = BBox::empty();
    for sym in &doc.symbols {
        entity_bounds.include_bbox(sym.bbox);
    }
    for wire in &doc.wires {
        entity_bounds.include_bbox(wire.bbox);
    }
    for j in &doc.junctions {
        entity_bounds.include(j.at);
    }
    for nc in &doc.no_connects {
        entity_bounds.include(nc.at);
    }
    for lbl in &doc.labels {
        entity_bounds.include(lbl.at);
    }
    for sheet in &doc.sheets {
        entity_bounds.include(sheet.at);
        entity_bounds.include([sheet.at[0] + sheet.size[0], sheet.at[1] + sheet.size[1]]);
        for (_, pin_at) in &sheet.pins {
            entity_bounds.include(*pin_at);
        }
    }
    for txt in &doc.texts {
        entity_bounds.include(txt.at);
    }

    if entity_bounds.valid {
        return entity_bounds.expand(2.54);
    }
    if let Some([w, h]) = doc.paper_size {
        if w > 0.0 && h > 0.0 {
            return BBox {
                min: [0.0, 0.0],
                max: [w, h],
                valid: true,
            };
        }
    }
    BBox::empty()
}
