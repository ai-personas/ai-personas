//! KiCad 5/6/7/8/9 PCB (`.kicad_pcb`) and footprint (`.kicad_mod`) parser.

use std::collections::{BTreeMap, HashSet};

use super::geom::{
    bbox_of_pts, extract_stroke_width, graphic_layer, is_right_angle, pcb_fp_to_board,
    tessellate_arc_3pt, tessellate_bezier_chain, triangulate_polygon, BBox,
};
use super::model::{
    PadKind, PadShape, PcbDoc, PcbFootprint, PcbGraphic, PcbLayerInfo, PcbPad, PcbTrack, PcbVia,
    PcbZone,
};
use super::sexpr::{parse_root, Sexpr};

const DEFAULT_GRAPHIC_WIDTH_MM: f64 = 0.12;
const DEFAULT_TRACK_WIDTH_MM: f64 = 0.2;
const DEFAULT_VIA_SIZE_MM: f64 = 0.6;
const MAX_ZONE_FILLED_POLYS: usize = 2000;

type FilledPoly = (Vec<[f64; 2]>, Vec<[u32; 3]>);

/// Parse a KiCad 5/6/7/8/9 board file (`.kicad_pcb`) into a [`PcbDoc`].
pub fn parse_pcb(src: &str) -> Result<PcbDoc, String> {
    let parsed = parse_root(src).ok_or_else(|| "Empty or invalid KiCad PCB".to_owned())?;
    let root = parsed.root;
    if root.tag() != Some("kicad_pcb") {
        return Err(format!(
            "Expected (kicad_pcb ...) root, found ({})",
            root.tag().unwrap_or("<atom>")
        ));
    }

    let layers = root
        .child_by_tag("layers")
        .map(parse_layers)
        .unwrap_or_default();

    let board_copper_layers: Vec<String> = layers
        .iter()
        .filter(|l| l.name.ends_with(".Cu") && !l.name.starts_with('*'))
        .map(|l| l.name.clone())
        .collect();

    let mut nets: BTreeMap<i32, String> = BTreeMap::new();
    if let Some(children) = root.as_list() {
        for child in children.iter().skip(1) {
            if child.tag() == Some("net") {
                if let Some(id) = child.i32_at(1) {
                    let name = child.atom_at(2).unwrap_or("").to_owned();
                    if id > 0 || !name.is_empty() {
                        nets.insert(id, name);
                    }
                }
            }
        }
    }

    let mut doc = PcbDoc {
        layers,
        nets,
        edge_cuts_bbox: BBox::empty(),
        bounds: BBox::empty(),
        had_unclosed_lists: parsed.had_unclosed_lists,
        depth_capped: parsed.depth_capped,
        ..PcbDoc::default()
    };

    let mut triangulated_zone_polys = 0usize;
    let mut omitted_zone_polys = 0usize;

    if let Some(children) = root.as_list() {
        for child in children.iter().skip(1) {
            match child.tag() {
                Some(
                    "gr_line" | "gr_rect" | "gr_circle" | "gr_arc" | "gr_poly" | "gr_curve"
                    | "gr_bezier",
                ) => {
                    if let Some(graphic) = parse_board_graphic(child) {
                        if graphic_layer(&graphic) == "Edge.Cuts" {
                            include_graphic_bbox(&mut doc.edge_cuts_bbox, &graphic);
                        }
                        doc.graphics.push(graphic);
                    }
                }
                Some("segment") => {
                    if let Some(track) = parse_track_segment(child) {
                        doc.tracks.push(track);
                    }
                }
                Some("arc") => {
                    if let Some(track) = parse_track_arc(child) {
                        doc.tracks.push(track);
                    }
                }
                Some("via") => {
                    if let Some(via) = parse_via(child) {
                        doc.vias.push(via);
                    }
                }
                Some("zone") => {
                    let parsed = parse_zones(
                        child,
                        &doc.nets,
                        &board_copper_layers,
                        &mut triangulated_zone_polys,
                        &mut omitted_zone_polys,
                    );
                    doc.zones.extend(parsed);
                }
                Some("footprint" | "module") => {
                    let fp = parse_footprint_node(child, &doc.nets, false);
                    doc.footprints.push(fp);
                }
                _ => {}
            }
        }
    }

    // Fallback: if no board-level Edge.Cuts graphics exist, check footprint Edge.Cuts outlines
    // (used by some board-template footprints).
    if !doc.edge_cuts_bbox.valid {
        for fp in &doc.footprints {
            for graphic in &fp.graphics {
                if graphic_layer(graphic) == "Edge.Cuts" {
                    include_graphic_bbox(&mut doc.edge_cuts_bbox, graphic);
                }
            }
        }
    }

    doc.omitted_zone_polys = omitted_zone_polys;
    doc.bounds = compute_pcb_bounds(&doc);
    Ok(doc)
}

/// Parse a standalone KiCad footprint file (`.kicad_mod`) as a single-footprint [`PcbDoc`].
pub fn parse_footprint(src: &str) -> Result<PcbDoc, String> {
    let parsed = parse_root(src).ok_or_else(|| "Empty or invalid KiCad footprint".to_owned())?;
    let root = parsed.root;
    if !matches!(root.tag(), Some("footprint" | "module")) {
        return Err(format!(
            "Expected (footprint ...) or (module ...) root, found ({})",
            root.tag().unwrap_or("<atom>")
        ));
    }

    let empty_nets = BTreeMap::new();
    let fp = parse_footprint_node(&root, &empty_nets, true);
    let layers = derive_footprint_layers(&fp);
    let bounds = fp.bbox;

    Ok(PcbDoc {
        layers,
        nets: BTreeMap::new(),
        footprints: vec![fp],
        tracks: Vec::new(),
        vias: Vec::new(),
        zones: Vec::new(),
        graphics: Vec::new(),
        edge_cuts_bbox: BBox::empty(),
        bounds,
        had_unclosed_lists: parsed.had_unclosed_lists,
        depth_capped: parsed.depth_capped,
        omitted_zone_polys: 0,
    })
}

fn parse_layers(layers_node: &Sexpr<'_>) -> Vec<PcbLayerInfo> {
    let Some(items) = layers_node.as_list() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len().saturating_sub(1));
    for item in items.iter().skip(1) {
        if item.i32_at(0).is_none() {
            continue;
        }
        let Some(name) = item.atom_at(1) else {
            continue;
        };
        out.push(PcbLayerInfo {
            name: name.to_owned(),
        });
    }
    out
}

fn parse_board_graphic(node: &Sexpr<'_>) -> Option<PcbGraphic> {
    let tag = node.tag()?;
    let layer = node.child_atom("layer").unwrap_or("F.SilkS").to_owned();
    let width = extract_stroke_width(node, DEFAULT_GRAPHIC_WIDTH_MM);

    match tag {
        "gr_line" => {
            let a = node.child_xy("start")?;
            let b = node.child_xy("end")?;
            Some(PcbGraphic::Line { a, b, width, layer })
        }
        "gr_rect" => {
            let a = node.child_xy("start")?;
            let b = node.child_xy("end")?;
            let fill = extract_fill_default(node, false);
            Some(PcbGraphic::Rect {
                min: [a[0].min(b[0]), a[1].min(b[1])],
                max: [a[0].max(b[0]), a[1].max(b[1])],
                width,
                layer,
                fill,
            })
        }
        "gr_circle" => {
            let center = node.child_xy("center")?;
            let radius = node
                .child_xy("end")
                .map(|end| (end[0] - center[0]).hypot(end[1] - center[1]))
                .or_else(|| node.child_f64("radius").map(f64::abs))?;
            if radius <= 0.0 {
                return None;
            }
            let fill = extract_fill_default(node, false);
            Some(PcbGraphic::Circle {
                center,
                radius,
                width,
                layer,
                fill,
            })
        }
        "gr_arc" => {
            let pts = parse_arc_points(node, 32)?;
            if pts.len() < 2 {
                return None;
            }
            Some(PcbGraphic::Poly {
                pts,
                width,
                layer,
                fill: false,
            })
        }
        "gr_poly" => {
            let mut pts = node.collect_pts();
            if pts.len() < 2 {
                return None;
            }
            close_ring_if_needed(&mut pts);
            let fill = extract_fill_default(node, layer != "Edge.Cuts");
            Some(PcbGraphic::Poly {
                pts,
                width,
                layer,
                fill,
            })
        }
        "gr_curve" | "gr_bezier" => {
            let raw = node.collect_pts();
            let pts = tessellate_bezier_chain(&raw, 20);
            if pts.len() < 2 {
                return None;
            }
            Some(PcbGraphic::Poly {
                pts,
                width,
                layer,
                fill: false,
            })
        }
        _ => None,
    }
}

fn parse_track_segment(node: &Sexpr<'_>) -> Option<PcbTrack> {
    let start = node.child_xy("start")?;
    let end = node.child_xy("end")?;
    let pts = vec![start, end];
    let bbox = bbox_of_pts(&pts);
    Some(PcbTrack {
        pts,
        width: extract_stroke_width(node, DEFAULT_TRACK_WIDTH_MM),
        layer: node.child_atom("layer").unwrap_or("F.Cu").to_owned(),
        net_id: node.child_by_tag("net").and_then(|n| n.i32_at(1)).unwrap_or(0),
        is_arc: false,
        bbox,
    })
}

fn parse_track_arc(node: &Sexpr<'_>) -> Option<PcbTrack> {
    let pts = parse_arc_points(node, 32)?;
    if pts.len() < 2 {
        return None;
    }
    let bbox = bbox_of_pts(&pts);
    Some(PcbTrack {
        pts,
        width: extract_stroke_width(node, DEFAULT_TRACK_WIDTH_MM),
        layer: node.child_atom("layer").unwrap_or("F.Cu").to_owned(),
        net_id: node.child_by_tag("net").and_then(|n| n.i32_at(1)).unwrap_or(0),
        is_arc: true,
        bbox,
    })
}

fn parse_via(node: &Sexpr<'_>) -> Option<PcbVia> {
    let (x, y, _) = node.child_at()?;
    let size = node
        .child_f64("size")
        .filter(|&v| v > 0.0)
        .unwrap_or(DEFAULT_VIA_SIZE_MM);
    let drill = node
        .child_f64("drill")
        .filter(|&v| v >= 0.0)
        .unwrap_or(size * 0.5);
    let layers = parse_via_layers(node);
    let net_id = node
        .child_by_tag("net")
        .and_then(|n| n.i32_at(1))
        .unwrap_or(0);

    Some(PcbVia {
        at: [x, y],
        size,
        drill,
        layers,
        net_id,
    })
}

fn parse_via_layers(node: &Sexpr<'_>) -> (String, String) {
    let Some(layers_node) = node.child_by_tag("layers") else {
        return ("F.Cu".to_owned(), "B.Cu".to_owned());
    };
    let l1 = layers_node.atom_at(1);
    let l2 = layers_node.atom_at(2);
    match (l1, l2) {
        (Some("*.Cu" | "F&B.Cu"), _) => ("F.Cu".to_owned(), "B.Cu".to_owned()),
        (Some(a), Some(b)) => (a.to_owned(), b.to_owned()),
        (Some(a), None) => (a.to_owned(), a.to_owned()),
        _ => ("F.Cu".to_owned(), "B.Cu".to_owned()),
    }
}

fn parse_zones(
    node: &Sexpr<'_>,
    nets: &BTreeMap<i32, String>,
    board_copper_layers: &[String],
    triangulated_count: &mut usize,
    omitted_zone_polys: &mut usize,
) -> Vec<PcbZone> {
    let uuid = node.extract_uuid().unwrap_or("").to_owned();
    let net_id = node
        .child_by_tag("net")
        .and_then(|n| n.i32_at(1))
        .unwrap_or(0);
    let net_name = node
        .child_atom("net_name")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| nets.get(&net_id).cloned())
        .unwrap_or_default();
    let keepout = node.child_by_tag("keepout").is_some();

    let outline = node
        .child_by_tag("polygon")
        .map(Sexpr::collect_pts)
        .unwrap_or_default();
    let outline_bbox = bbox_of_pts(&outline);

    let declared_layers = expand_zone_layers(node, board_copper_layers);
    let primary_layer = declared_layers
        .first()
        .map(String::as_str)
        .unwrap_or("F.Cu");

    // Group triangulated filled polygons by their target layer while respecting
    // the global parse-time triangulation budget.
    let mut layer_buckets: Vec<(String, Vec<FilledPoly>)> = Vec::new();
    for fp_node in node.children_by_tag("filled_polygon") {
        if *triangulated_count >= MAX_ZONE_FILLED_POLYS {
            *omitted_zone_polys += 1;
            continue;
        }
        let pts = fp_node.collect_pts();
        if pts.len() < 3 {
            continue;
        }
        let tris = triangulate_polygon(&pts);
        *triangulated_count += 1;
        if tris.is_empty() {
            continue;
        }
        let fp_layer = fp_node
            .child_atom("layer")
            .unwrap_or(primary_layer)
            .to_owned();
        if let Some((_, bucket)) = layer_buckets.iter_mut().find(|(l, _)| *l == fp_layer) {
            bucket.push((pts, tris));
        } else {
            layer_buckets.push((fp_layer, vec![(pts, tris)]));
        }
    }

    if !layer_buckets.is_empty() {
        let mut zones = Vec::with_capacity(layer_buckets.len());
        for (layer, filled_polys) in layer_buckets {
            let mut bbox = outline_bbox;
            for (verts, _) in &filled_polys {
                for pt in verts {
                    bbox.include(*pt);
                }
            }
            zones.push(PcbZone {
                uuid: uuid.clone(),
                net_id,
                net_name: net_name.clone(),
                layer,
                keepout,
                outline: outline.clone(),
                filled_polys,
                bbox,
            });
        }
        return zones;
    }

    if outline.is_empty() && !keepout {
        return Vec::new();
    }

    declared_layers
        .into_iter()
        .map(|layer| PcbZone {
            uuid: uuid.clone(),
            net_id,
            net_name: net_name.clone(),
            layer,
            keepout,
            outline: outline.clone(),
            filled_polys: Vec::new(),
            bbox: outline_bbox,
        })
        .collect()
}

fn expand_zone_layers(node: &Sexpr<'_>, board_copper_layers: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let mut push_unique = |name: &str| {
        if seen.insert(name.to_owned()) {
            out.push(name.to_owned());
        }
    };

    if let Some(layer) = node.child_atom("layer") {
        expand_layer_token(layer, board_copper_layers, &mut push_unique);
    }
    if let Some(layers_node) = node.child_by_tag("layers") {
        if let Some(items) = layers_node.as_list() {
            for item in items.iter().skip(1) {
                if let Some(tok) = item.as_atom() {
                    expand_layer_token(tok, board_copper_layers, &mut push_unique);
                }
            }
        }
    }

    if out.is_empty() {
        out.push("F.Cu".to_owned());
    }
    out
}

fn expand_layer_token(
    token: &str,
    board_copper_layers: &[String],
    push: &mut impl FnMut(&str),
) {
    match token {
        "*.Cu" => {
            if board_copper_layers.is_empty() {
                push("F.Cu");
                push("B.Cu");
            } else {
                for l in board_copper_layers {
                    push(l);
                }
            }
        }
        "F&B.Cu" => {
            push("F.Cu");
            push("B.Cu");
        }
        other => push(other),
    }
}

fn parse_footprint_node(
    node: &Sexpr<'_>,
    nets: &BTreeMap<i32, String>,
    is_standalone_mod: bool,
) -> PcbFootprint {
    let lib_id = node.atom_at(1).unwrap_or("").to_owned();
    let layer = node.child_atom("layer").unwrap_or("F.Cu").to_owned();
    let (x, y, angle_deg) = node.child_at().unwrap_or((0.0, 0.0, 0.0));
    let at = [x, y];
    let uuid = node.extract_uuid().unwrap_or("").to_owned();

    let dnp = node.has_flag("dnp")
        || node
            .children_by_tag("attr")
            .any(|attr| attr.has_flag("dnp"));

    let reference = node.extract_property("Reference").unwrap_or("").to_owned();
    let value = node.extract_property("Value").unwrap_or("").to_owned();

    let mut pads = Vec::new();
    let mut graphics = Vec::new();

    if let Some(children) = node.as_list() {
        for child in children.iter().skip(1) {
            match child.tag() {
                Some("pad") => {
                    if let Some(pad) = parse_pad(child, at, angle_deg, nets, is_standalone_mod) {
                        pads.push(pad);
                    }
                }
                Some(
                    "fp_line" | "fp_rect" | "fp_circle" | "fp_arc" | "fp_poly" | "fp_curve"
                    | "fp_bezier",
                ) => {
                    if let Some(graphic) = parse_fp_graphic(child, at, angle_deg) {
                        graphics.push(graphic);
                    }
                }
                _ => {}
            }
        }
    }

    let mut bbox = BBox::empty();
    for pad in &pads {
        include_pad_bbox(&mut bbox, pad);
    }
    for graphic in &graphics {
        include_graphic_bbox(&mut bbox, graphic);
    }
    if !bbox.valid {
        bbox.include(at);
    }

    PcbFootprint {
        uuid,
        reference,
        value,
        lib_id,
        layer,
        at,
        angle_deg,
        dnp,
        pads,
        graphics,
        bbox,
    }
}

fn parse_fp_graphic(node: &Sexpr<'_>, fp_at: [f64; 2], fp_angle_deg: f64) -> Option<PcbGraphic> {
    let tag = node.tag()?;
    let layer = node.child_atom("layer").unwrap_or("F.SilkS").to_owned();
    let width = extract_stroke_width(node, DEFAULT_GRAPHIC_WIDTH_MM);

    match tag {
        "fp_line" => {
            let start = node.child_xy("start")?;
            let end = node.child_xy("end")?;
            Some(PcbGraphic::Line {
                a: pcb_fp_to_board(start, fp_at, fp_angle_deg),
                b: pcb_fp_to_board(end, fp_at, fp_angle_deg),
                width,
                layer,
            })
        }
        "fp_rect" => {
            let start = node.child_xy("start")?;
            let end = node.child_xy("end")?;
            let fill = extract_fill_default(node, false);
            if is_right_angle(fp_angle_deg) {
                let a = pcb_fp_to_board(start, fp_at, fp_angle_deg);
                let b = pcb_fp_to_board(end, fp_at, fp_angle_deg);
                Some(PcbGraphic::Rect {
                    min: [a[0].min(b[0]), a[1].min(b[1])],
                    max: [a[0].max(b[0]), a[1].max(b[1])],
                    width,
                    layer,
                    fill,
                })
            } else {
                let corners = [
                    start,
                    [end[0], start[1]],
                    end,
                    [start[0], end[1]],
                    start,
                ];
                let pts = corners
                    .into_iter()
                    .map(|p| pcb_fp_to_board(p, fp_at, fp_angle_deg))
                    .collect();
                Some(PcbGraphic::Poly {
                    pts,
                    width,
                    layer,
                    fill,
                })
            }
        }
        "fp_circle" => {
            let center = node.child_xy("center")?;
            let radius = node
                .child_xy("end")
                .map(|end| (end[0] - center[0]).hypot(end[1] - center[1]))
                .or_else(|| node.child_f64("radius").map(f64::abs))?;
            if radius <= 0.0 {
                return None;
            }
            let fill = extract_fill_default(node, false);
            Some(PcbGraphic::Circle {
                center: pcb_fp_to_board(center, fp_at, fp_angle_deg),
                radius,
                width,
                layer,
                fill,
            })
        }
        "fp_arc" => {
            let local_pts = parse_arc_points(node, 24)?;
            if local_pts.len() < 2 {
                return None;
            }
            let pts = local_pts
                .into_iter()
                .map(|p| pcb_fp_to_board(p, fp_at, fp_angle_deg))
                .collect();
            Some(PcbGraphic::Poly {
                pts,
                width,
                layer,
                fill: false,
            })
        }
        "fp_poly" => {
            let local_pts = node.collect_pts();
            if local_pts.len() < 2 {
                return None;
            }
            let mut pts: Vec<[f64; 2]> = local_pts
                .into_iter()
                .map(|p| pcb_fp_to_board(p, fp_at, fp_angle_deg))
                .collect();
            close_ring_if_needed(&mut pts);
            let fill = extract_fill_default(node, layer != "Edge.Cuts");
            Some(PcbGraphic::Poly {
                pts,
                width,
                layer,
                fill,
            })
        }
        "fp_curve" | "fp_bezier" => {
            let raw = node.collect_pts();
            let local_pts = tessellate_bezier_chain(&raw, 16);
            if local_pts.len() < 2 {
                return None;
            }
            let pts = local_pts
                .into_iter()
                .map(|p| pcb_fp_to_board(p, fp_at, fp_angle_deg))
                .collect();
            Some(PcbGraphic::Poly {
                pts,
                width,
                layer,
                fill: false,
            })
        }
        _ => None,
    }
}

fn parse_pad(
    node: &Sexpr<'_>,
    fp_at: [f64; 2],
    fp_angle_deg: f64,
    nets: &BTreeMap<i32, String>,
    is_standalone_mod: bool,
) -> Option<PcbPad> {
    let number = node.atom_at(1).unwrap_or("").to_owned();
    let kind = match node.atom_at(2).unwrap_or("smd") {
        "smd" => PadKind::Smd,
        "thru_hole" => PadKind::ThruHole,
        "np_thru_hole" => PadKind::NpThruHole,
        "connect" => PadKind::Connect,
        _ => PadKind::Smd,
    };
    let shape = match node.atom_at(3).unwrap_or("rect") {
        "circle" => PadShape::Circle,
        "rect" => PadShape::Rect,
        "oval" => PadShape::Oval,
        "roundrect" => {
            let ratio = node
                .child_f64("roundrect_rratio")
                .unwrap_or(0.25)
                .clamp(0.0, 0.5);
            PadShape::RoundRect(ratio)
        }
        _ => PadShape::Rect,
    };

    let (px, py, pad_angle) = node.child_at()?;
    let at_board = pcb_fp_to_board([px, py], fp_at, fp_angle_deg);
    // In `.kicad_pcb`, pad orientation is stored as an absolute board angle;
    // in standalone `.kicad_mod`, it is footprint-local.
    let abs_angle_deg = if is_standalone_mod {
        fp_angle_deg + pad_angle
    } else {
        pad_angle
    };

    let drill = parse_pad_drill(node);
    let size = node
        .child_xy("size")
        .map(|[w, h]| [w.abs(), h.abs()])
        .or(drill)
        .unwrap_or([0.5, 0.5]);

    let layers = parse_pad_layers(node);

    let (net_id, net_name) = if let Some(net_node) = node.child_by_tag("net") {
        let id = net_node.i32_at(1).unwrap_or(0);
        let name = net_node
            .atom_at(2)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| nets.get(&id).cloned())
            .unwrap_or_default();
        (id, name)
    } else {
        (0, String::new())
    };

    Some(PcbPad {
        number,
        kind,
        shape,
        at_board,
        abs_angle_deg,
        size,
        drill,
        layers,
        net_id,
        net_name,
    })
}

fn parse_pad_drill(pad: &Sexpr<'_>) -> Option<[f64; 2]> {
    let drill = pad.child_by_tag("drill")?;
    if drill
        .atom_at(1)
        .is_some_and(|a| a.eq_ignore_ascii_case("oval"))
    {
        let dx = drill.f64_at(2)?.abs();
        let dy = drill.f64_at(3).map(f64::abs).unwrap_or(dx);
        (dx > 0.0 && dy > 0.0).then_some([dx, dy])
    } else {
        let dx = drill.f64_at(1)?.abs();
        let dy = drill.f64_at(2).map(f64::abs).unwrap_or(dx);
        (dx > 0.0 && dy > 0.0).then_some([dx, dy])
    }
}

fn parse_pad_layers(pad: &Sexpr<'_>) -> Vec<String> {
    let Some(layers_node) = pad.child_by_tag("layers") else {
        return Vec::new();
    };
    let Some(items) = layers_node.as_list() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push_unique = |name: &str| {
        if seen.insert(name.to_owned()) {
            out.push(name.to_owned());
        }
    };

    for item in items.iter().skip(1) {
        let Some(tok) = item.as_atom() else {
            continue;
        };
        match tok {
            "*.Cu" | "F&B.Cu" => {
                push_unique("F.Cu");
                push_unique("B.Cu");
            }
            other => push_unique(other),
        }
    }
    out
}

fn parse_arc_points(node: &Sexpr<'_>, max_segs: usize) -> Option<Vec<[f64; 2]>> {
    let start = node.child_xy("start")?;
    let end = node.child_xy("end")?;
    if let Some(mid) = node.child_xy("mid") {
        Some(tessellate_arc_3pt(start, mid, end, max_segs))
    } else if let Some(angle_deg) = node.child_f64("angle") {
        // KiCad 5 legacy arc: `(start cx cy) (end sx sy) (angle sweep_deg)`.
        Some(tessellate_legacy_arc(start, end, angle_deg, max_segs))
    } else {
        Some(vec![start, end])
    }
}

fn tessellate_legacy_arc(
    center: [f64; 2],
    start: [f64; 2],
    angle_deg: f64,
    max_segs: usize,
) -> Vec<[f64; 2]> {
    let dx = start[0] - center[0];
    let dy = start[1] - center[1];
    let radius = dx.hypot(dy);
    if !radius.is_finite() || radius < 1e-9 || !angle_deg.is_finite() || angle_deg.abs() < 1e-9 {
        return vec![start];
    }

    let a0 = dy.atan2(dx);
    let sweep = angle_deg.to_radians();
    let limit = max_segs.max(2);
    let desired = (sweep.abs() / (std::f64::consts::PI / 16.0)).ceil() as usize;
    let segs = desired.clamp(2, limit);

    let mut out = Vec::with_capacity(segs + 1);
    for i in 0..=segs {
        let a = a0 + sweep * (i as f64 / segs as f64);
        let (sin, cos) = a.sin_cos();
        out.push([center[0] + radius * cos, center[1] + radius * sin]);
    }
    out
}

fn close_ring_if_needed(pts: &mut Vec<[f64; 2]>) {
    if pts.len() >= 3 {
        let first = pts[0];
        if let Some(&last) = pts.last() {
            if (first[0] - last[0]).abs() > 1e-9 || (first[1] - last[1]).abs() > 1e-9 {
                pts.push(first);
            }
        }
    }
}

fn extract_fill_default(node: &Sexpr<'_>, default_fill: bool) -> bool {
    let Some(fill) = node.child_by_tag("fill") else {
        return default_fill;
    };
    if let Some(kind) = fill.child_atom("type").or_else(|| fill.atom_at(1)) {
        return !kind.eq_ignore_ascii_case("none")
            && !kind.eq_ignore_ascii_case("no")
            && !kind.eq_ignore_ascii_case("false")
            && kind != "0";
    }
    true
}

fn include_graphic_bbox(bbox: &mut BBox, g: &PcbGraphic) {
    match g {
        PcbGraphic::Line { a, b, .. } => {
            bbox.include(*a);
            bbox.include(*b);
        }
        PcbGraphic::Rect { min, max, .. } => {
            bbox.include(*min);
            bbox.include(*max);
        }
        PcbGraphic::Circle { center, radius, .. } => {
            let r = radius.abs();
            bbox.include([center[0] - r, center[1] - r]);
            bbox.include([center[0] + r, center[1] + r]);
        }
        PcbGraphic::Poly { pts, .. } => {
            for pt in pts {
                bbox.include(*pt);
            }
        }
    }
}

fn include_pad_bbox(bbox: &mut BBox, pad: &PcbPad) {
    let [w, h] = pad.size;
    let (rx, ry) = match pad.shape {
        PadShape::Circle => {
            let r = w.max(h) * 0.5;
            (r, r)
        }
        PadShape::Rect | PadShape::Oval | PadShape::RoundRect(_) => {
            let (sin, cos) = pad.abs_angle_deg.to_radians().sin_cos();
            (
                0.5 * (w * cos.abs() + h * sin.abs()),
                0.5 * (w * sin.abs() + h * cos.abs()),
            )
        }
    };
    bbox.include([pad.at_board[0] - rx, pad.at_board[1] - ry]);
    bbox.include([pad.at_board[0] + rx, pad.at_board[1] + ry]);
}

fn compute_pcb_bounds(doc: &PcbDoc) -> BBox {
    let mut bounds = BBox::empty();
    bounds.include_bbox(doc.edge_cuts_bbox);

    for fp in &doc.footprints {
        bounds.include_bbox(fp.bbox);
    }
    for tr in &doc.tracks {
        bounds.include_bbox(tr.bbox.expand(tr.width * 0.5));
    }
    for via in &doc.vias {
        let r = via.size * 0.5;
        bounds.include([via.at[0] - r, via.at[1] - r]);
        bounds.include([via.at[0] + r, via.at[1] + r]);
    }
    for zone in &doc.zones {
        bounds.include_bbox(zone.bbox);
    }
    for graphic in &doc.graphics {
        include_graphic_bbox(&mut bounds, graphic);
    }

    bounds
}

fn derive_footprint_layers(fp: &PcbFootprint) -> Vec<PcbLayerInfo> {
    let mut seen = HashSet::new();
    let mut names = Vec::new();
    let mut push_name = |name: &str| {
        if !name.is_empty() && !name.starts_with('*') && seen.insert(name.to_owned()) {
            names.push(name.to_owned());
        }
    };

    push_name(&fp.layer);
    for pad in &fp.pads {
        for layer in &pad.layers {
            push_name(layer);
        }
    }
    for graphic in &fp.graphics {
        push_name(graphic_layer(graphic));
    }
    if names.is_empty() {
        for fallback in ["F.Cu", "B.Cu", "F.SilkS", "F.Fab", "F.CrtYd"] {
            names.push(fallback.to_owned());
        }
    }

    names
        .into_iter()
        .map(|name| PcbLayerInfo { name })
        .collect()
}
