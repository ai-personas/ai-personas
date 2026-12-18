//! Semantic KiCad PCB & Schematic visual diff engine and reusable vector painters.
//!
//! Used by both `src/desktop/delta/` (Change Map / Visual Diff Studio) and
//! `file_history` (timeline thumbnails and interactive revision compare).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, FontId, Margin, Pos2, Rect, RichText, Sense,
    Shape, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
};

use super::canvas::{
    self, nice_scale_bar_mm, pad_world_polygon, paint_pcb_graphic, paint_pcb_pad, paint_pcb_via,
    paint_sch_label_flag, paint_triangulated_mesh, paint_zone_fill, scale_alpha, with_alpha,
    ViewportXform,
};
use super::geom::{
    self, axis_aligned_rect_bbox, bbox_of_pts, graphic_cull_bbox, graphic_layer,
    sch_prim_cull_bbox, track_cull_bbox, BBox,
};
use super::model::{
    LabelKind, PadKind, PadShape, PcbDoc, PcbFootprint, PcbGraphic, PcbPad, PcbTrack, PcbVia,
    PcbZone, SchLabel, SchPrim, SchSymbol, SchWire, SchematicDoc,
};
use super::palette::{self, SchPalette};
use super::{parse_pcb, parse_sch};
use crate::desktop::{design, theme};

const MIN_ZOOM: f32 = 0.15;
const MAX_ZOOM: f32 = 64.0;
const HUD_INSET: f32 = 8.0;
const THUMB_UNCHANGED_MAX: usize = 1200;
const THUMB_CHANGED_TRACK_MAX: usize = 2400;
const THUMB_CHANGED_VIA_MAX: usize = 1200;
const THUMB_CHANGED_FP_MAX: usize = 600;
const THUMB_CHANGED_LABEL_MAX: usize = 800;
const CULL_CHUNK_SIZE: usize = 64;
const MAX_DIFF_GALLEYS: usize = 1024;

// ---------------------------------------------------------------------------
// Public Semantic Diff Data Model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum KicadDiff {
    Pcb(PcbDiff),
    Schematic(SchDiff),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffOverlayMode {
    Composite,
    Wipe,
    Blink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffStatus {
    Added,
    Removed,
    Modified,
}

impl DiffStatus {
    pub fn color(self) -> Color32 {
        match self {
            Self::Added => palette::DIFF_ADDED,
            Self::Removed => palette::DIFF_REMOVED,
            Self::Modified => palette::DIFF_MODIFIED,
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Self::Added => "+",
            Self::Removed => "−",
            Self::Modified => "~",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DiffChangeItem {
    pub category: String,
    pub label: String,
    pub detail: String,
    pub status: DiffStatus,
    pub bbox: BBox,
}

#[derive(Clone, Debug)]
pub struct PcbDiff {
    pub before: Arc<PcbDoc>,
    pub after: Arc<PcbDoc>,
    pub added_tracks: usize,
    pub removed_tracks: usize,
    pub added_vias: usize,
    pub removed_vias: usize,
    pub added_footprints: usize,
    pub removed_footprints: usize,
    pub moved_footprints: usize,
    pub modified_zones: usize,
    pub items: Vec<DiffChangeItem>,
    pub track_status_after: Vec<Option<DiffStatus>>,
    pub track_status_before: Vec<Option<DiffStatus>>,
    pub via_status_after: Vec<Option<DiffStatus>>,
    pub via_status_before: Vec<Option<DiffStatus>>,
    pub fp_status_after: Vec<Option<DiffStatus>>,
    pub fp_status_before: Vec<Option<DiffStatus>>,
    pub fp_move_vectors: Vec<([f64; 2], [f64; 2], String)>,
    pub changed_bbox: BBox,
    pub bounds: BBox,
    added_track_indices: Vec<usize>,
    removed_track_indices: Vec<usize>,
    added_via_indices: Vec<usize>,
    removed_via_indices: Vec<usize>,
    changed_fp_before: Vec<(usize, DiffStatus)>,
    changed_fp_after: Vec<(usize, DiffStatus)>,
    edge_graphic_indices_after: Vec<usize>,
    paint_cache: LazyPcbPaintCache,
}

#[derive(Clone, Debug)]
pub struct SchDiff {
    pub before: Arc<SchematicDoc>,
    pub after: Arc<SchematicDoc>,
    pub added_symbols: usize,
    pub removed_symbols: usize,
    pub modified_symbols: usize,
    pub added_wires: usize,
    pub removed_wires: usize,
    pub added_labels: usize,
    pub removed_labels: usize,
    pub items: Vec<DiffChangeItem>,
    pub sym_status_after: Vec<Option<DiffStatus>>,
    pub sym_status_before: Vec<Option<DiffStatus>>,
    pub wire_status_after: Vec<Option<DiffStatus>>,
    pub wire_status_before: Vec<Option<DiffStatus>>,
    pub label_status_after: Vec<Option<DiffStatus>>,
    pub label_status_before: Vec<Option<DiffStatus>>,
    pub sym_move_vectors: Vec<([f64; 2], [f64; 2], String)>,
    pub changed_bbox: BBox,
    pub bounds: BBox,
    changed_sym_before: Vec<(usize, DiffStatus)>,
    changed_sym_after: Vec<(usize, DiffStatus)>,
    added_wire_indices: Vec<usize>,
    removed_wire_indices: Vec<usize>,
    added_label_indices: Vec<usize>,
    removed_label_indices: Vec<usize>,
    paint_cache: LazySchPaintCache,
}

impl KicadDiff {
    pub fn summary_line(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        match self {
            Self::Pcb(d) => {
                if d.added_tracks > 0 {
                    parts.push(format!("+{} {}", d.added_tracks, plural(d.added_tracks, "track", "tracks")));
                }
                if d.removed_tracks > 0 {
                    parts.push(format!("-{} {}", d.removed_tracks, plural(d.removed_tracks, "track", "tracks")));
                }
                if d.added_vias > 0 {
                    parts.push(format!("+{} {}", d.added_vias, plural(d.added_vias, "via", "vias")));
                }
                if d.removed_vias > 0 {
                    parts.push(format!("-{} {}", d.removed_vias, plural(d.removed_vias, "via", "vias")));
                }
                if d.added_footprints > 0 {
                    parts.push(format!("+{} {}", d.added_footprints, plural(d.added_footprints, "part", "parts")));
                }
                if d.removed_footprints > 0 {
                    parts.push(format!("-{} {}", d.removed_footprints, plural(d.removed_footprints, "part", "parts")));
                }
                if d.moved_footprints > 0 {
                    parts.push(format!("~{} moved", d.moved_footprints));
                }
                if d.modified_zones > 0 {
                    parts.push(format!("~{} {}", d.modified_zones, plural(d.modified_zones, "zone", "zones")));
                }
            }
            Self::Schematic(d) => {
                if d.added_symbols > 0 {
                    parts.push(format!("+{} {}", d.added_symbols, plural(d.added_symbols, "symbol", "symbols")));
                }
                if d.removed_symbols > 0 {
                    parts.push(format!("-{} {}", d.removed_symbols, plural(d.removed_symbols, "symbol", "symbols")));
                }
                if d.modified_symbols > 0 {
                    parts.push(format!("~{} modified", d.modified_symbols));
                }
                if d.added_wires > 0 {
                    parts.push(format!("+{} {}", d.added_wires, plural(d.added_wires, "wire", "wires")));
                }
                if d.removed_wires > 0 {
                    parts.push(format!("-{} {}", d.removed_wires, plural(d.removed_wires, "wire", "wires")));
                }
                if d.added_labels > 0 {
                    parts.push(format!("+{} {}", d.added_labels, plural(d.added_labels, "label", "labels")));
                }
                if d.removed_labels > 0 {
                    parts.push(format!("-{} {}", d.removed_labels, plural(d.removed_labels, "label", "labels")));
                }
            }
        }
        if parts.is_empty() {
            "No geometric circuit changes".to_owned()
        } else {
            parts.join(" · ")
        }
    }

    pub fn summary_chips(&self) -> Vec<(String, Color32)> {
        let mut chips = Vec::new();
        match self {
            Self::Pcb(d) => {
                let added = d.added_tracks + d.added_vias + d.added_footprints;
                let removed = d.removed_tracks + d.removed_vias + d.removed_footprints;
                let modified = d.moved_footprints + d.modified_zones;
                if added > 0 {
                    chips.push((format!("+{added}"), palette::DIFF_ADDED));
                }
                if removed > 0 {
                    chips.push((format!("-{removed}"), palette::DIFF_REMOVED));
                }
                if modified > 0 {
                    chips.push((format!("~{modified}"), palette::DIFF_MODIFIED));
                }
            }
            Self::Schematic(d) => {
                let added = d.added_symbols + d.added_wires + d.added_labels;
                let removed = d.removed_symbols + d.removed_wires + d.removed_labels;
                let modified = d.modified_symbols;
                if added > 0 {
                    chips.push((format!("+{added}"), palette::DIFF_ADDED));
                }
                if removed > 0 {
                    chips.push((format!("-{removed}"), palette::DIFF_REMOVED));
                }
                if modified > 0 {
                    chips.push((format!("~{modified}"), palette::DIFF_MODIFIED));
                }
            }
        }
        chips
    }

    pub fn items(&self) -> &[DiffChangeItem] {
        match self {
            Self::Pcb(d) => &d.items,
            Self::Schematic(d) => &d.items,
        }
    }

    pub fn changed_bbox(&self) -> BBox {
        match self {
            Self::Pcb(d) => d.changed_bbox,
            Self::Schematic(d) => d.changed_bbox,
        }
    }

    pub fn bounds(&self) -> BBox {
        match self {
            Self::Pcb(d) => d.bounds,
            Self::Schematic(d) => d.bounds,
        }
    }
}

// ---------------------------------------------------------------------------
// Semantic Diff Computation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct TrackKey<'a> {
    p0: (i64, i64),
    p1: (i64, i64),
    mid: (i64, i64),
    layer: &'a str,
    width_10um: i64,
    is_arc: bool,
}

fn track_key(tr: &PcbTrack) -> TrackKey<'_> {
    let first = tr.pts.first().copied().unwrap_or([0.0, 0.0]);
    let last = tr.pts.last().copied().unwrap_or(first);
    let q0 = (geom::quantize_um(first[0]), geom::quantize_um(first[1]));
    let q1 = (geom::quantize_um(last[0]), geom::quantize_um(last[1]));
    let (p0, p1) = if q0 <= q1 { (q0, q1) } else { (q1, q0) };
    let mid = if tr.pts.len() > 2 {
        let m = tr.pts[tr.pts.len() / 2];
        (geom::quantize_um(m[0]), geom::quantize_um(m[1]))
    } else {
        (0, 0)
    };
    TrackKey {
        p0,
        p1,
        mid,
        layer: tr.layer.as_str(),
        width_10um: geom::quantize_um(tr.width) / 10,
        is_arc: tr.is_arc,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ViaKey {
    x: i64,
    y: i64,
    size_10um: i64,
    drill_10um: i64,
}

fn via_key(v: &PcbVia) -> ViaKey {
    ViaKey {
        x: geom::quantize_um(v.at[0]),
        y: geom::quantize_um(v.at[1]),
        size_10um: geom::quantize_um(v.size) / 10,
        drill_10um: geom::quantize_um(v.drill) / 10,
    }
}

pub fn compute_pcb_diff(before: Arc<PcbDoc>, after: Arc<PcbDoc>) -> PcbDiff {
    let mut changed_bbox = BBox::empty();
    let mut bounds = BBox::empty();
    bounds.include_bbox(before.bounds);
    bounds.include_bbox(after.bounds);
    bounds.include_bbox(before.edge_cuts_bbox);
    bounds.include_bbox(after.edge_cuts_bbox);

    // 1. Tracks (1 um quantized endpoint multiset matching)
    let mut track_status_before = vec![None; before.tracks.len()];
    let mut track_status_after = vec![None; after.tracks.len()];
    let mut before_tracks_map: HashMap<TrackKey<'_>, Vec<usize>> =
        HashMap::with_capacity(before.tracks.len());
    for (bi, tr) in before.tracks.iter().enumerate() {
        before_tracks_map.entry(track_key(tr)).or_default().push(bi);
    }

    let mut added_tracks = 0usize;
    let mut added_track_indices: Vec<usize> = Vec::new();
    let mut added_track_nets: BTreeMap<String, (usize, BBox)> = BTreeMap::new();
    for (ai, tr) in after.tracks.iter().enumerate() {
        let key = track_key(tr);
        let matched = before_tracks_map
            .get_mut(&key)
            .and_then(Vec::pop)
            .is_some();
        if !matched {
            track_status_after[ai] = Some(DiffStatus::Added);
            added_tracks += 1;
            added_track_indices.push(ai);
            let bb = tr.bbox.expand(tr.width.max(0.25));
            changed_bbox.include_bbox(bb);
            let net_name = after
                .nets
                .get(&tr.net_id)
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| tr.layer.clone());
            let entry = added_track_nets
                .entry(net_name)
                .or_insert_with(|| (0, BBox::empty()));
            entry.0 += 1;
            entry.1.include_bbox(bb);
        }
    }

    let mut removed_tracks = 0usize;
    let mut removed_track_indices: Vec<usize> = Vec::new();
    let mut removed_track_nets: BTreeMap<String, (usize, BBox)> = BTreeMap::new();
    for remaining in before_tracks_map.into_values() {
        for bi in remaining {
            track_status_before[bi] = Some(DiffStatus::Removed);
            removed_tracks += 1;
            removed_track_indices.push(bi);
            let tr = &before.tracks[bi];
            let bb = tr.bbox.expand(tr.width.max(0.25));
            changed_bbox.include_bbox(bb);
            let net_name = before
                .nets
                .get(&tr.net_id)
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| tr.layer.clone());
            let entry = removed_track_nets
                .entry(net_name)
                .or_insert_with(|| (0, BBox::empty()));
            entry.0 += 1;
            entry.1.include_bbox(bb);
        }
    }
    removed_track_indices.sort_unstable();

    // 2. Vias (1 um quantized position matching)
    let mut via_status_before = vec![None; before.vias.len()];
    let mut via_status_after = vec![None; after.vias.len()];
    let mut before_vias_map: HashMap<ViaKey, Vec<usize>> =
        HashMap::with_capacity(before.vias.len());
    for (bi, v) in before.vias.iter().enumerate() {
        before_vias_map.entry(via_key(v)).or_default().push(bi);
    }

    let mut added_vias = 0usize;
    let mut added_via_indices: Vec<usize> = Vec::new();
    let mut added_via_bb = BBox::empty();
    for (ai, v) in after.vias.iter().enumerate() {
        let matched = before_vias_map
            .get_mut(&via_key(v))
            .and_then(Vec::pop)
            .is_some();
        if !matched {
            via_status_after[ai] = Some(DiffStatus::Added);
            added_vias += 1;
            added_via_indices.push(ai);
            let r = v.size.max(0.5);
            let bb = BBox {
                min: [v.at[0] - r, v.at[1] - r],
                max: [v.at[0] + r, v.at[1] + r],
                valid: true,
            };
            changed_bbox.include_bbox(bb);
            added_via_bb.include_bbox(bb);
        }
    }

    let mut removed_vias = 0usize;
    let mut removed_via_indices: Vec<usize> = Vec::new();
    let mut removed_via_bb = BBox::empty();
    for remaining in before_vias_map.into_values() {
        for bi in remaining {
            via_status_before[bi] = Some(DiffStatus::Removed);
            removed_vias += 1;
            removed_via_indices.push(bi);
            let v = &before.vias[bi];
            let r = v.size.max(0.5);
            let bb = BBox {
                min: [v.at[0] - r, v.at[1] - r],
                max: [v.at[0] + r, v.at[1] + r],
                valid: true,
            };
            changed_bbox.include_bbox(bb);
            removed_via_bb.include_bbox(bb);
        }
    }
    removed_via_indices.sort_unstable();

    // 3. Footprints (UUID -> Reference -> proximity matching)
    let mut fp_status_before = vec![None; before.footprints.len()];
    let mut fp_status_after = vec![None; after.footprints.len()];
    let mut matched_before = vec![false; before.footprints.len()];
    let mut matched_after = vec![false; after.footprints.len()];
    let mut fp_pairs: Vec<(usize, usize)> = Vec::new();

    // Tier 1: UUID match
    let mut before_by_uuid: HashMap<&str, Vec<usize>> = HashMap::new();
    for (bi, fp) in before.footprints.iter().enumerate() {
        if !fp.uuid.is_empty() {
            before_by_uuid.entry(fp.uuid.as_str()).or_default().push(bi);
        }
    }
    for (ai, fp) in after.footprints.iter().enumerate() {
        if !fp.uuid.is_empty() {
            if let Some(list) = before_by_uuid.get_mut(fp.uuid.as_str()) {
                if let Some(bi) = list.pop() {
                    matched_before[bi] = true;
                    matched_after[ai] = true;
                    fp_pairs.push((bi, ai));
                }
            }
        }
    }

    // Tier 2: Reference match (prefer nearest if duplicate ref)
    let mut before_by_ref: HashMap<&str, Vec<usize>> = HashMap::new();
    for (bi, fp) in before.footprints.iter().enumerate() {
        if !matched_before[bi] && !fp.reference.is_empty() {
            before_by_ref
                .entry(fp.reference.as_str())
                .or_default()
                .push(bi);
        }
    }
    for (ai, fp) in after.footprints.iter().enumerate() {
        if matched_after[ai] || fp.reference.is_empty() {
            continue;
        }
        if let Some(cands) = before_by_ref.get_mut(fp.reference.as_str()) {
            let best_pos = cands
                .iter()
                .enumerate()
                .filter(|(_, &bi)| !matched_before[bi])
                .min_by(|(_, &b1), (_, &b2)| {
                    let d1 = dist2(before.footprints[b1].at, fp.at);
                    let d2 = dist2(before.footprints[b2].at, fp.at);
                    d1.total_cmp(&d2)
                })
                .map(|(idx, _)| idx);
            if let Some(idx) = best_pos {
                let bi = cands.swap_remove(idx);
                matched_before[bi] = true;
                matched_after[ai] = true;
                fp_pairs.push((bi, ai));
            }
        }
    }

    // Tier 3: Proximity match (same lib_id or value within 5 mm)
    for (ai, fp) in after.footprints.iter().enumerate() {
        if matched_after[ai] {
            continue;
        }
        let mut best: Option<(usize, f64)> = None;
        for (bi, bfp) in before.footprints.iter().enumerate() {
            if matched_before[bi] {
                continue;
            }
            if !fp.lib_id.is_empty() && fp.lib_id != bfp.lib_id {
                continue;
            }
            let d = (fp.at[0] - bfp.at[0]).hypot(fp.at[1] - bfp.at[1]);
            if d <= 5.0 && best.is_none_or(|(_, bd)| d < bd) {
                best = Some((bi, d));
            }
        }
        if let Some((bi, _)) = best {
            matched_before[bi] = true;
            matched_after[ai] = true;
            fp_pairs.push((bi, ai));
        }
    }

    let mut items: Vec<DiffChangeItem> = Vec::new();
    let mut fp_move_vectors: Vec<([f64; 2], [f64; 2], String)> = Vec::new();
    let mut moved_footprints = 0usize;
    let mut added_footprints = 0usize;
    let mut removed_footprints = 0usize;
    let mut changed_fp_before: Vec<(usize, DiffStatus)> = Vec::new();
    let mut changed_fp_after: Vec<(usize, DiffStatus)> = Vec::new();

    for (bi, ai) in fp_pairs {
        let b = &before.footprints[bi];
        let a = &after.footprints[ai];
        let move_dist = (a.at[0] - b.at[0]).hypot(a.at[1] - b.at[1]);
        let rot_delta = angle_diff_deg(b.angle_deg, a.angle_deg);
        let layer_changed = b.layer != a.layer;
        let val_changed = b.value != a.value;
        let lib_changed = b.lib_id != a.lib_id;
        let dnp_changed = b.dnp != a.dnp;

        if move_dist > 0.02 || rot_delta > 0.1 || layer_changed || val_changed || lib_changed || dnp_changed {
            fp_status_before[bi] = Some(DiffStatus::Modified);
            fp_status_after[ai] = Some(DiffStatus::Modified);
            changed_fp_before.push((bi, DiffStatus::Modified));
            changed_fp_after.push((ai, DiffStatus::Modified));
            moved_footprints += 1;

            let mut bb = footprint_bbox(b);
            bb.include_bbox(footprint_bbox(a));
            changed_bbox.include_bbox(bb);

            let label = footprint_label(a);
            if move_dist > 0.02 {
                fp_move_vectors.push((b.at, a.at, label.clone()));
            }
            let mut details = Vec::new();
            if move_dist > 0.02 {
                details.push(format!(
                    "Moved {:.2} mm ({:.1}, {:.1}) → ({:.1}, {:.1})",
                    move_dist, b.at[0], b.at[1], a.at[0], a.at[1]
                ));
            }
            if rot_delta > 0.1 {
                details.push(format!("Rotated {:.0}° → {:.0}°", b.angle_deg, a.angle_deg));
            }
            if layer_changed {
                details.push(format!("Layer {} → {}", b.layer, a.layer));
            }
            if val_changed {
                details.push(format!("Value {} → {}", b.value, a.value));
            }
            if lib_changed {
                details.push(format!("Footprint {} → {}", b.lib_id, a.lib_id));
            }
            if dnp_changed {
                details.push(if a.dnp { "Marked DNP".to_owned() } else { "Cleared DNP".to_owned() });
            }
            items.push(DiffChangeItem {
                category: "Footprint".to_owned(),
                label,
                detail: details.join(" · "),
                status: DiffStatus::Modified,
                bbox: bb,
            });
        }
    }

    for (ai, fp) in after.footprints.iter().enumerate() {
        if !matched_after[ai] {
            fp_status_after[ai] = Some(DiffStatus::Added);
            changed_fp_after.push((ai, DiffStatus::Added));
            added_footprints += 1;
            let bb = footprint_bbox(fp);
            changed_bbox.include_bbox(bb);
            items.push(DiffChangeItem {
                category: "Footprint".to_owned(),
                label: footprint_label(fp),
                detail: format!("{} ({}) on {}", fp.value, fp.lib_id, fp.layer),
                status: DiffStatus::Added,
                bbox: bb,
            });
        }
    }

    for (bi, fp) in before.footprints.iter().enumerate() {
        if !matched_before[bi] {
            fp_status_before[bi] = Some(DiffStatus::Removed);
            changed_fp_before.push((bi, DiffStatus::Removed));
            removed_footprints += 1;
            let bb = footprint_bbox(fp);
            changed_bbox.include_bbox(bb);
            items.push(DiffChangeItem {
                category: "Footprint".to_owned(),
                label: footprint_label(fp),
                detail: format!("Removed {} ({}) from {}", fp.value, fp.lib_id, fp.layer),
                status: DiffStatus::Removed,
                bbox: bb,
            });
        }
    }
    changed_fp_before.sort_unstable_by_key(|&(idx, _)| idx);
    changed_fp_after.sort_unstable_by_key(|&(idx, _)| idx);

    let edge_graphic_indices_after: Vec<usize> = after
        .graphics
        .iter()
        .enumerate()
        .filter_map(|(idx, g)| is_edge_graphic(g).then_some(idx))
        .collect();

    // 4. Copper zones comparison
    let modified_zones = diff_pcb_zones(&before.zones, &after.zones, &mut changed_bbox, &mut items);

    // 5. Add net-grouped track and via summary items (capped cleanly for crisp UI)
    const MAX_TRACK_NET_ITEMS: usize = 24;
    let mut added_iter = added_track_nets.into_iter();
    for (net, (cnt, bb)) in (&mut added_iter).take(MAX_TRACK_NET_ITEMS) {
        items.push(DiffChangeItem {
            category: "Tracks".to_owned(),
            label: net,
            detail: format!("+{cnt} {}", plural(cnt, "segment", "segments")),
            status: DiffStatus::Added,
            bbox: bb,
        });
    }
    let mut extra_added_nets = 0usize;
    let mut extra_added_segs = 0usize;
    let mut extra_added_bb = BBox::empty();
    for (_, (cnt, bb)) in added_iter {
        extra_added_nets += 1;
        extra_added_segs += cnt;
        extra_added_bb.include_bbox(bb);
    }
    if extra_added_nets > 0 {
        items.push(DiffChangeItem {
            category: "Tracks".to_owned(),
            label: format!(
                "+{extra_added_nets} more {}",
                plural(extra_added_nets, "net", "nets")
            ),
            detail: format!(
                "+{extra_added_segs} {}",
                plural(extra_added_segs, "segment", "segments")
            ),
            status: DiffStatus::Added,
            bbox: extra_added_bb,
        });
    }

    let mut removed_iter = removed_track_nets.into_iter();
    for (net, (cnt, bb)) in (&mut removed_iter).take(MAX_TRACK_NET_ITEMS) {
        items.push(DiffChangeItem {
            category: "Tracks".to_owned(),
            label: net,
            detail: format!("-{cnt} {}", plural(cnt, "segment", "segments")),
            status: DiffStatus::Removed,
            bbox: bb,
        });
    }
    let mut extra_removed_nets = 0usize;
    let mut extra_removed_segs = 0usize;
    let mut extra_removed_bb = BBox::empty();
    for (_, (cnt, bb)) in removed_iter {
        extra_removed_nets += 1;
        extra_removed_segs += cnt;
        extra_removed_bb.include_bbox(bb);
    }
    if extra_removed_nets > 0 {
        items.push(DiffChangeItem {
            category: "Tracks".to_owned(),
            label: format!(
                "+{extra_removed_nets} more {}",
                plural(extra_removed_nets, "net", "nets")
            ),
            detail: format!(
                "-{extra_removed_segs} {}",
                plural(extra_removed_segs, "segment", "segments")
            ),
            status: DiffStatus::Removed,
            bbox: extra_removed_bb,
        });
    }
    if added_vias > 0 {
        items.push(DiffChangeItem {
            category: "Vias".to_owned(),
            label: format!("+{added_vias} {}", plural(added_vias, "via", "vias")),
            detail: "Added drill transitions".to_owned(),
            status: DiffStatus::Added,
            bbox: added_via_bb,
        });
    }
    if removed_vias > 0 {
        items.push(DiffChangeItem {
            category: "Vias".to_owned(),
            label: format!("-{removed_vias} {}", plural(removed_vias, "via", "vias")),
            detail: "Removed drill transitions".to_owned(),
            status: DiffStatus::Removed,
            bbox: removed_via_bb,
        });
    }

    if !bounds.valid {
        bounds = BBox {
            min: [-10.0, -10.0],
            max: [10.0, 10.0],
            valid: true,
        };
    }

    PcbDiff {
        before,
        after,
        added_tracks,
        removed_tracks,
        added_vias,
        removed_vias,
        added_footprints,
        removed_footprints,
        moved_footprints,
        modified_zones,
        items,
        track_status_after,
        track_status_before,
        via_status_after,
        via_status_before,
        fp_status_after,
        fp_status_before,
        fp_move_vectors,
        changed_bbox,
        bounds,
        added_track_indices,
        removed_track_indices,
        added_via_indices,
        removed_via_indices,
        changed_fp_before,
        changed_fp_after,
        edge_graphic_indices_after,
        paint_cache: LazyPcbPaintCache::default(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WireKey {
    p0: (i64, i64),
    p1: (i64, i64),
    mid: (i64, i64),
    len: usize,
    is_bus: bool,
}

fn wire_key(w: &SchWire) -> WireKey {
    let first = w.pts.first().copied().unwrap_or([0.0, 0.0]);
    let last = w.pts.last().copied().unwrap_or(first);
    let q0 = (geom::quantize_um(first[0]), geom::quantize_um(first[1]));
    let q1 = (geom::quantize_um(last[0]), geom::quantize_um(last[1]));
    let (p0, p1) = if q0 <= q1 { (q0, q1) } else { (q1, q0) };
    let mid = if w.pts.len() > 2 {
        let m = w.pts[w.pts.len() / 2];
        (geom::quantize_um(m[0]), geom::quantize_um(m[1]))
    } else {
        (0, 0)
    };
    WireKey {
        p0,
        p1,
        mid,
        len: w.pts.len(),
        is_bus: w.is_bus,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct LabelKey<'a> {
    kind: LabelKind,
    text: &'a str,
    x: i64,
    y: i64,
}

fn label_key(l: &SchLabel) -> LabelKey<'_> {
    LabelKey {
        kind: l.kind,
        text: l.text.as_str(),
        x: geom::quantize_um(l.at[0]),
        y: geom::quantize_um(l.at[1]),
    }
}

pub fn compute_sch_diff(before: Arc<SchematicDoc>, after: Arc<SchematicDoc>) -> SchDiff {
    let mut changed_bbox = BBox::empty();
    let mut bounds = BBox::empty();
    bounds.include_bbox(before.bounds);
    bounds.include_bbox(after.bounds);
    if !bounds.valid {
        if let Some([pw, ph]) = after.paper_size.or(before.paper_size) {
            bounds = BBox {
                min: [0.0, 0.0],
                max: [pw, ph],
                valid: true,
            };
        } else {
            bounds = BBox {
                min: [0.0, 0.0],
                max: [297.0, 210.0],
                valid: true,
            };
        }
    }

    // 1. Symbols (UUID -> Reference + unit -> lib_id proximity matching)
    let mut sym_status_before = vec![None; before.symbols.len()];
    let mut sym_status_after = vec![None; after.symbols.len()];
    let mut matched_before = vec![false; before.symbols.len()];
    let mut matched_after = vec![false; after.symbols.len()];
    let mut sym_pairs: Vec<(usize, usize)> = Vec::new();

    // Tier 1: UUID
    let mut before_by_uuid: HashMap<&str, Vec<usize>> = HashMap::new();
    for (bi, s) in before.symbols.iter().enumerate() {
        if !s.uuid.is_empty() {
            before_by_uuid.entry(s.uuid.as_str()).or_default().push(bi);
        }
    }
    for (ai, s) in after.symbols.iter().enumerate() {
        if !s.uuid.is_empty() {
            if let Some(list) = before_by_uuid.get_mut(s.uuid.as_str()) {
                if let Some(bi) = list.pop() {
                    matched_before[bi] = true;
                    matched_after[ai] = true;
                    sym_pairs.push((bi, ai));
                }
            }
        }
    }

    // Tier 2: (reference, unit) preferring nearest
    let mut before_by_ref: HashMap<(&str, u32), Vec<usize>> = HashMap::new();
    for (bi, s) in before.symbols.iter().enumerate() {
        if !matched_before[bi] && !s.reference.is_empty() {
            before_by_ref
                .entry((s.reference.as_str(), s.unit))
                .or_default()
                .push(bi);
        }
    }
    for (ai, s) in after.symbols.iter().enumerate() {
        if matched_after[ai] || s.reference.is_empty() {
            continue;
        }
        if let Some(cands) = before_by_ref.get_mut(&(s.reference.as_str(), s.unit)) {
            let best_pos = cands
                .iter()
                .enumerate()
                .filter(|(_, &bi)| !matched_before[bi])
                .min_by(|(_, &b1), (_, &b2)| {
                    dist2(before.symbols[b1].at, s.at).total_cmp(&dist2(before.symbols[b2].at, s.at))
                })
                .map(|(idx, _)| idx);
            if let Some(idx) = best_pos {
                let bi = cands.swap_remove(idx);
                matched_before[bi] = true;
                matched_after[ai] = true;
                sym_pairs.push((bi, ai));
            }
        }
    }

    // Tier 3: Proximity match (same lib_id within 5 mm)
    for (ai, s) in after.symbols.iter().enumerate() {
        if matched_after[ai] {
            continue;
        }
        let mut best: Option<(usize, f64)> = None;
        for (bi, bs) in before.symbols.iter().enumerate() {
            if matched_before[bi] || s.lib_id != bs.lib_id {
                continue;
            }
            let d = (s.at[0] - bs.at[0]).hypot(s.at[1] - bs.at[1]);
            if d <= 5.0 && best.is_none_or(|(_, bd)| d < bd) {
                best = Some((bi, d));
            }
        }
        if let Some((bi, _)) = best {
            matched_before[bi] = true;
            matched_after[ai] = true;
            sym_pairs.push((bi, ai));
        }
    }

    let mut items: Vec<DiffChangeItem> = Vec::new();
    let mut sym_move_vectors: Vec<([f64; 2], [f64; 2], String)> = Vec::new();
    let mut added_symbols = 0usize;
    let mut removed_symbols = 0usize;
    let mut modified_symbols = 0usize;
    let mut changed_sym_before: Vec<(usize, DiffStatus)> = Vec::new();
    let mut changed_sym_after: Vec<(usize, DiffStatus)> = Vec::new();

    for (bi, ai) in sym_pairs {
        let b = &before.symbols[bi];
        let a = &after.symbols[ai];
        let move_dist = (a.at[0] - b.at[0]).hypot(a.at[1] - b.at[1]);
        let rot_delta = angle_diff_deg(b.angle_deg, a.angle_deg);
        let mirror_changed = b.mirror_x != a.mirror_x || b.mirror_y != a.mirror_y;
        let val_changed = b.value != a.value;
        let fp_changed = b.footprint != a.footprint;
        let lib_changed = b.lib_id != a.lib_id;
        let dnp_changed = b.dnp != a.dnp;

        if move_dist > 0.05
            || rot_delta > 0.1
            || mirror_changed
            || val_changed
            || fp_changed
            || lib_changed
            || dnp_changed
        {
            sym_status_before[bi] = Some(DiffStatus::Modified);
            sym_status_after[ai] = Some(DiffStatus::Modified);
            changed_sym_before.push((bi, DiffStatus::Modified));
            changed_sym_after.push((ai, DiffStatus::Modified));
            modified_symbols += 1;

            let mut bb = symbol_bbox(b);
            bb.include_bbox(symbol_bbox(a));
            changed_bbox.include_bbox(bb);

            let label = symbol_label(a);
            if move_dist > 0.05 {
                sym_move_vectors.push((b.at, a.at, label.clone()));
            }
            let mut details = Vec::new();
            if val_changed {
                details.push(format!("Value {} → {}", b.value, a.value));
            }
            if fp_changed {
                details.push(format!("Footprint {} → {}", b.footprint, a.footprint));
            }
            if lib_changed {
                details.push(format!("Lib {} → {}", b.lib_id, a.lib_id));
            }
            if move_dist > 0.05 {
                details.push(format!("Moved {:.1} mm", move_dist));
            }
            if rot_delta > 0.1 || mirror_changed {
                details.push(format!("Orientation {:.0}° → {:.0}°", b.angle_deg, a.angle_deg));
            }
            if dnp_changed {
                details.push(if a.dnp { "Marked DNP".to_owned() } else { "Cleared DNP".to_owned() });
            }
            items.push(DiffChangeItem {
                category: "Symbol".to_owned(),
                label,
                detail: details.join(" · "),
                status: DiffStatus::Modified,
                bbox: bb,
            });
        }
    }

    for (ai, s) in after.symbols.iter().enumerate() {
        if !matched_after[ai] {
            sym_status_after[ai] = Some(DiffStatus::Added);
            changed_sym_after.push((ai, DiffStatus::Added));
            added_symbols += 1;
            let bb = symbol_bbox(s);
            changed_bbox.include_bbox(bb);
            items.push(DiffChangeItem {
                category: "Symbol".to_owned(),
                label: symbol_label(s),
                detail: format!("{} ({})", s.value, s.lib_id),
                status: DiffStatus::Added,
                bbox: bb,
            });
        }
    }

    for (bi, s) in before.symbols.iter().enumerate() {
        if !matched_before[bi] {
            sym_status_before[bi] = Some(DiffStatus::Removed);
            changed_sym_before.push((bi, DiffStatus::Removed));
            removed_symbols += 1;
            let bb = symbol_bbox(s);
            changed_bbox.include_bbox(bb);
            items.push(DiffChangeItem {
                category: "Symbol".to_owned(),
                label: symbol_label(s),
                detail: format!("Removed {} ({})", s.value, s.lib_id),
                status: DiffStatus::Removed,
                bbox: bb,
            });
        }
    }
    changed_sym_before.sort_unstable_by_key(|&(idx, _)| idx);
    changed_sym_after.sort_unstable_by_key(|&(idx, _)| idx);

    // 2. Wires (1 um quantized segment multiset matching)
    let mut wire_status_before = vec![None; before.wires.len()];
    let mut wire_status_after = vec![None; after.wires.len()];
    let mut before_wires_map: HashMap<WireKey, Vec<usize>> =
        HashMap::with_capacity(before.wires.len());
    for (bi, w) in before.wires.iter().enumerate() {
        before_wires_map.entry(wire_key(w)).or_default().push(bi);
    }

    let mut added_wires = 0usize;
    let mut added_wire_indices: Vec<usize> = Vec::new();
    let mut added_wire_bb = BBox::empty();
    for (ai, w) in after.wires.iter().enumerate() {
        let matched = before_wires_map
            .get_mut(&wire_key(w))
            .and_then(Vec::pop)
            .is_some();
        if !matched {
            wire_status_after[ai] = Some(DiffStatus::Added);
            added_wires += 1;
            added_wire_indices.push(ai);
            let bb = w.bbox.expand(0.6);
            changed_bbox.include_bbox(bb);
            added_wire_bb.include_bbox(bb);
        }
    }

    let mut removed_wires = 0usize;
    let mut removed_wire_indices: Vec<usize> = Vec::new();
    let mut removed_wire_bb = BBox::empty();
    for remaining in before_wires_map.into_values() {
        for bi in remaining {
            wire_status_before[bi] = Some(DiffStatus::Removed);
            removed_wires += 1;
            removed_wire_indices.push(bi);
            let bb = before.wires[bi].bbox.expand(0.6);
            changed_bbox.include_bbox(bb);
            removed_wire_bb.include_bbox(bb);
        }
    }
    removed_wire_indices.sort_unstable();

    // 3. Labels (1 um quantized matching)
    let mut label_status_before = vec![None; before.labels.len()];
    let mut label_status_after = vec![None; after.labels.len()];
    let mut before_labels_map: HashMap<LabelKey<'_>, Vec<usize>> =
        HashMap::with_capacity(before.labels.len());
    for (bi, l) in before.labels.iter().enumerate() {
        before_labels_map.entry(label_key(l)).or_default().push(bi);
    }

    let mut added_labels = 0usize;
    let mut added_label_indices: Vec<usize> = Vec::new();
    for (ai, l) in after.labels.iter().enumerate() {
        let matched = before_labels_map
            .get_mut(&label_key(l))
            .and_then(Vec::pop)
            .is_some();
        if !matched {
            label_status_after[ai] = Some(DiffStatus::Added);
            added_labels += 1;
            added_label_indices.push(ai);
            let bb = BBox {
                min: [l.at[0] - 3.0, l.at[1] - 2.0],
                max: [l.at[0] + 8.0, l.at[1] + 2.0],
                valid: true,
            };
            changed_bbox.include_bbox(bb);
            items.push(DiffChangeItem {
                category: "Label".to_owned(),
                label: l.text.clone(),
                detail: format!("Added {:?} label", l.kind),
                status: DiffStatus::Added,
                bbox: bb,
            });
        }
    }

    let mut removed_labels = 0usize;
    let mut removed_label_indices: Vec<usize> = Vec::new();
    for remaining in before_labels_map.into_values() {
        for bi in remaining {
            label_status_before[bi] = Some(DiffStatus::Removed);
            removed_labels += 1;
            removed_label_indices.push(bi);
            let l = &before.labels[bi];
            let bb = BBox {
                min: [l.at[0] - 3.0, l.at[1] - 2.0],
                max: [l.at[0] + 8.0, l.at[1] + 2.0],
                valid: true,
            };
            changed_bbox.include_bbox(bb);
            items.push(DiffChangeItem {
                category: "Label".to_owned(),
                label: l.text.clone(),
                detail: format!("Removed {:?} label", l.kind),
                status: DiffStatus::Removed,
                bbox: bb,
            });
        }
    }
    removed_label_indices.sort_unstable();

    if added_wires > 0 {
        items.push(DiffChangeItem {
            category: "Wires".to_owned(),
            label: format!("+{added_wires} {}", plural(added_wires, "wire", "wires")),
            detail: "Added schematic connections".to_owned(),
            status: DiffStatus::Added,
            bbox: added_wire_bb,
        });
    }
    if removed_wires > 0 {
        items.push(DiffChangeItem {
            category: "Wires".to_owned(),
            label: format!("-{removed_wires} {}", plural(removed_wires, "wire", "wires")),
            detail: "Removed schematic connections".to_owned(),
            status: DiffStatus::Removed,
            bbox: removed_wire_bb,
        });
    }

    SchDiff {
        before,
        after,
        added_symbols,
        removed_symbols,
        modified_symbols,
        added_wires,
        removed_wires,
        added_labels,
        removed_labels,
        items,
        sym_status_after,
        sym_status_before,
        wire_status_after,
        wire_status_before,
        label_status_after,
        label_status_before,
        sym_move_vectors,
        changed_bbox,
        bounds,
        changed_sym_before,
        changed_sym_after,
        added_wire_indices,
        removed_wire_indices,
        added_label_indices,
        removed_label_indices,
        paint_cache: LazySchPaintCache::default(),
    }
}

pub fn compute_kicad_diff(ext: &str, before_src: &str, after_src: &str) -> Result<KicadDiff, String> {
    let clean_ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let before_empty = before_src.trim().is_empty();
    let after_empty = after_src.trim().is_empty();

    match clean_ext.as_str() {
        "kicad_pcb" => {
            let before = if before_empty {
                PcbDoc::default()
            } else {
                parse_pcb::parse_pcb(before_src)?
            };
            let after = if after_empty {
                PcbDoc::default()
            } else {
                parse_pcb::parse_pcb(after_src)?
            };
            Ok(KicadDiff::Pcb(compute_pcb_diff(
                Arc::new(before),
                Arc::new(after),
            )))
        }
        "kicad_mod" => {
            let before = if before_empty {
                PcbDoc::default()
            } else {
                parse_pcb::parse_footprint(before_src)?
            };
            let after = if after_empty {
                PcbDoc::default()
            } else {
                parse_pcb::parse_footprint(after_src)?
            };
            Ok(KicadDiff::Pcb(compute_pcb_diff(
                Arc::new(before),
                Arc::new(after),
            )))
        }
        "kicad_sch" => {
            let before = if before_empty {
                SchematicDoc::default()
            } else {
                parse_sch::parse_schematic(before_src)?
            };
            let after = if after_empty {
                SchematicDoc::default()
            } else {
                parse_sch::parse_schematic(after_src)?
            };
            Ok(KicadDiff::Schematic(compute_sch_diff(
                Arc::new(before),
                Arc::new(after),
            )))
        }
        "kicad_sym" => {
            let before = if before_empty {
                SchematicDoc::default()
            } else {
                parse_sch::parse_symbol_lib(before_src)?
            };
            let after = if after_empty {
                SchematicDoc::default()
            } else {
                parse_sch::parse_symbol_lib(after_src)?
            };
            Ok(KicadDiff::Schematic(compute_sch_diff(
                Arc::new(before),
                Arc::new(after),
            )))
        }
        other => Err(format!("Unsupported KiCad diff extension: `{other}`")),
    }
}

// ---------------------------------------------------------------------------
// Painter 1: Ultra-Fast Vector Diff Thumbnail (<0.2 ms, 38x24px to 160x96px+)
// ---------------------------------------------------------------------------

pub fn paint_kicad_diff_thumbnail(
    painter: &egui::Painter,
    rect: Rect,
    diff: &KicadDiff,
    dark: bool,
) {
    if rect.width() < 4.0 || rect.height() < 4.0 || !painter.clip_rect().intersects(rect) {
        return;
    }
    let clipped = painter.with_clip_rect(rect);
    let pad = (rect.width().min(rect.height()) * 0.08).clamp(2.0, 8.0) as f64;
    let rounding = if rect.height() <= 32.0 {
        CornerRadius::same(3)
    } else {
        CornerRadius::same(5)
    };
    let thin = if rect.width() < 64.0 { 0.85_f32 } else { 1.15_f32 };
    let hi_w = if rect.width() < 64.0 { 1.35_f32 } else { 1.85_f32 };

    match diff {
        KicadDiff::Pcb(d) => {
            clipped.rect_filled(rect, rounding, palette::PCB_BG);
            let (xf, _) = ViewportXform::compute(d.bounds, rect, 1.0, Vec2::ZERO, false, pad);

            // Dim board substrate + Edge.Cuts outline
            let edge_bb = if d.after.edge_cuts_bbox.valid {
                d.after.edge_cuts_bbox
            } else {
                d.before.edge_cuts_bbox
            };
            if edge_bb.valid {
                let sr = xf.rect_to_screen(edge_bb);
                clipped.rect_filled(sr, CornerRadius::same(1), palette::PCB_SUBSTRATE);
            }

            let dim_edge = scale_alpha(palette::pcb_layer_style("Edge.Cuts").color, 0.34);
            for &g_idx in &d.edge_graphic_indices_after {
                if let Some(g) = d.after.graphics.get(g_idx) {
                    paint_pcb_graphic(&clipped, &xf, g, dim_edge, 0.75);
                }
            }

            // Dim unchanged copper tracks (strided when huge so thumbnail stays <0.2ms)
            let stride = (d.after.tracks.len() / THUMB_UNCHANGED_MAX).max(1);
            for (idx, tr) in d.after.tracks.iter().enumerate().step_by(stride) {
                if d.track_status_after.get(idx).copied().flatten().is_some() {
                    continue;
                }
                let col = scale_alpha(palette::pcb_layer_style(&tr.layer).color, 0.24);
                paint_pcb_track_unchecked(&clipped, &xf, tr, col, 0.65);
            }

            // Dim unchanged footprints
            let fp_stride = (d.after.footprints.len() / 400).max(1);
            let dim_fp = Color32::from_rgba_unmultiplied(186, 204, 218, 52);
            let fp_stroke = Stroke::new(0.6_f32, dim_fp);
            for (idx, fp) in d.after.footprints.iter().enumerate().step_by(fp_stride) {
                if d.fp_status_after.get(idx).copied().flatten().is_some() {
                    continue;
                }
                if fp.bbox.valid {
                    let sr = xf.rect_to_screen(fp.bbox);
                    clipped.rect_stroke(sr, CornerRadius::ZERO, fp_stroke, StrokeKind::Middle);
                }
            }

            // Removed tracks / vias / footprints in bright coral
            let rem_tr_stride = (d.removed_track_indices.len() / THUMB_CHANGED_TRACK_MAX).max(1);
            for &idx in d.removed_track_indices.iter().step_by(rem_tr_stride) {
                paint_pcb_track_unchecked(&clipped, &xf, &d.before.tracks[idx], palette::DIFF_REMOVED, hi_w);
            }
            let rem_via_stride = (d.removed_via_indices.len() / THUMB_CHANGED_VIA_MAX).max(1);
            let via_r = hi_w.max(1.6);
            for &idx in d.removed_via_indices.iter().step_by(rem_via_stride) {
                clipped.circle_filled(xf.to_screen(d.before.vias[idx].at), via_r, palette::DIFF_REMOVED);
            }
            let rem_fp_stride = (d.changed_fp_before.len() / THUMB_CHANGED_FP_MAX).max(1);
            for &(idx, st) in d.changed_fp_before.iter().step_by(rem_fp_stride) {
                if st == DiffStatus::Removed {
                    paint_thumb_box(
                        &clipped,
                        &xf,
                        footprint_bbox(&d.before.footprints[idx]),
                        palette::DIFF_REMOVED,
                        hi_w,
                    );
                }
            }

            // Added tracks / vias / footprints in bright emerald green
            let add_tr_stride = (d.added_track_indices.len() / THUMB_CHANGED_TRACK_MAX).max(1);
            for &idx in d.added_track_indices.iter().step_by(add_tr_stride) {
                paint_pcb_track_unchecked(&clipped, &xf, &d.after.tracks[idx], palette::DIFF_ADDED, hi_w);
            }
            let add_via_stride = (d.added_via_indices.len() / THUMB_CHANGED_VIA_MAX).max(1);
            for &idx in d.added_via_indices.iter().step_by(add_via_stride) {
                clipped.circle_filled(xf.to_screen(d.after.vias[idx].at), via_r, palette::DIFF_ADDED);
            }
            let add_fp_stride = (d.changed_fp_after.len() / THUMB_CHANGED_FP_MAX).max(1);
            for &(idx, st) in d.changed_fp_after.iter().step_by(add_fp_stride) {
                let col = match st {
                    DiffStatus::Added => palette::DIFF_ADDED,
                    DiffStatus::Modified => palette::DIFF_MODIFIED,
                    DiffStatus::Removed => continue,
                };
                paint_thumb_box(&clipped, &xf, footprint_bbox(&d.after.footprints[idx]), col, hi_w);
            }

            // Highlight ring around changed_bbox
            paint_changed_bbox_ring(&clipped, &xf, d.changed_bbox, thin);
        }
        KicadDiff::Schematic(d) => {
            let pal = SchPalette::for_theme(dark);
            clipped.rect_filled(rect, rounding, pal.bg);
            let (xf, _) = ViewportXform::compute(d.bounds, rect, 1.0, Vec2::ZERO, false, pad);

            // Dim unchanged wires
            let w_stride = (d.after.wires.len() / THUMB_UNCHANGED_MAX).max(1);
            let dim_wire_stroke = Stroke::new(0.65_f32, scale_alpha(pal.wire, 0.24));
            for (idx, w) in d.after.wires.iter().enumerate().step_by(w_stride) {
                if d.wire_status_after.get(idx).copied().flatten().is_some() {
                    continue;
                }
                paint_wire_pts(&clipped, &xf, &w.pts, dim_wire_stroke);
            }

            // Dim unchanged symbols
            let s_stride = (d.after.symbols.len() / 400).max(1);
            let dim_sym_stroke = Stroke::new(0.7_f32, scale_alpha(pal.symbol_stroke, 0.24));
            for (idx, sym) in d.after.symbols.iter().enumerate().step_by(s_stride) {
                if d.sym_status_after.get(idx).copied().flatten().is_some() {
                    continue;
                }
                if sym.bbox.valid {
                    let sr = xf.rect_to_screen(sym.bbox);
                    clipped.rect_stroke(sr, CornerRadius::ZERO, dim_sym_stroke, StrokeKind::Middle);
                }
            }

            // Removed wires / symbols / labels (coral)
            let rem_wire_stroke = Stroke::new(hi_w, palette::DIFF_REMOVED);
            let rem_w_stride = (d.removed_wire_indices.len() / THUMB_CHANGED_TRACK_MAX).max(1);
            for &idx in d.removed_wire_indices.iter().step_by(rem_w_stride) {
                paint_wire_pts(&clipped, &xf, &d.before.wires[idx].pts, rem_wire_stroke);
            }
            let rem_s_stride = (d.changed_sym_before.len() / THUMB_CHANGED_FP_MAX).max(1);
            for &(idx, st) in d.changed_sym_before.iter().step_by(rem_s_stride) {
                if st == DiffStatus::Removed {
                    paint_thumb_box(
                        &clipped,
                        &xf,
                        symbol_bbox(&d.before.symbols[idx]),
                        palette::DIFF_REMOVED,
                        hi_w,
                    );
                }
            }
            let lbl_r = hi_w.max(1.6);
            let rem_l_stride = (d.removed_label_indices.len() / THUMB_CHANGED_LABEL_MAX).max(1);
            for &idx in d.removed_label_indices.iter().step_by(rem_l_stride) {
                clipped.circle_filled(xf.to_screen(d.before.labels[idx].at), lbl_r, palette::DIFF_REMOVED);
            }

            // Added / modified wires, symbols, labels (emerald / amber)
            let add_wire_stroke = Stroke::new(hi_w, palette::DIFF_ADDED);
            let add_w_stride = (d.added_wire_indices.len() / THUMB_CHANGED_TRACK_MAX).max(1);
            for &idx in d.added_wire_indices.iter().step_by(add_w_stride) {
                paint_wire_pts(&clipped, &xf, &d.after.wires[idx].pts, add_wire_stroke);
            }
            let add_s_stride = (d.changed_sym_after.len() / THUMB_CHANGED_FP_MAX).max(1);
            for &(idx, st) in d.changed_sym_after.iter().step_by(add_s_stride) {
                let col = match st {
                    DiffStatus::Added => palette::DIFF_ADDED,
                    DiffStatus::Modified => palette::DIFF_MODIFIED,
                    DiffStatus::Removed => continue,
                };
                paint_thumb_box(&clipped, &xf, symbol_bbox(&d.after.symbols[idx]), col, hi_w);
            }
            let add_l_stride = (d.added_label_indices.len() / THUMB_CHANGED_LABEL_MAX).max(1);
            for &idx in d.added_label_indices.iter().step_by(add_l_stride) {
                clipped.circle_filled(xf.to_screen(d.after.labels[idx].at), lbl_r, palette::DIFF_ADDED);
            }

            paint_changed_bbox_ring(&clipped, &xf, d.changed_bbox, thin);
        }
    }
}

// ---------------------------------------------------------------------------
// Painter 2: Full Interactive Visual Diff Canvas (Overlay | Wipe | Blink)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct DiffGalleyCache {
    ppp_bits: u32,
    frame_seq: u64,
    by_font: HashMap<(u8, u32), (u64, HashMap<String, Arc<egui::Galley>>)>,
    total_entries: usize,
}

impl DiffGalleyCache {
    fn begin_frame(&mut self, ppp_bits: u32) {
        self.frame_seq = self.frame_seq.wrapping_add(1);
        if self.ppp_bits != ppp_bits {
            self.by_font.clear();
            self.total_entries = 0;
            self.ppp_bits = ppp_bits;
            return;
        }
        if self.total_entries > MAX_DIFF_GALLEYS {
            let prev_frame = self.frame_seq.wrapping_sub(1);
            let mut kept = 0usize;
            self.by_font.retain(|_, (last_used, map)| {
                if *last_used == prev_frame {
                    kept += map.len();
                    true
                } else {
                    false
                }
            });
            self.total_entries = kept;
            if self.total_entries > MAX_DIFF_GALLEYS {
                self.by_font.clear();
                self.total_entries = 0;
            }
        }
    }

    fn layout_no_wrap(
        &mut self,
        painter: &egui::Painter,
        text: &str,
        mono: bool,
        font_px: f32,
    ) -> Arc<egui::Galley> {
        self.layout_no_wrap_kind(painter, text, if mono { 1 } else { 0 }, font_px)
    }

    fn layout_no_wrap_mono_bold(
        &mut self,
        painter: &egui::Painter,
        text: &str,
        font_px: f32,
    ) -> Arc<egui::Galley> {
        self.layout_no_wrap_kind(painter, text, 2, font_px)
    }

    fn layout_no_wrap_kind(
        &mut self,
        painter: &egui::Painter,
        text: &str,
        kind: u8,
        font_px: f32,
    ) -> Arc<egui::Galley> {
        let font_key = (kind, font_px.to_bits());
        let frame_seq = self.frame_seq;
        if let Some((last_used, map)) = self.by_font.get_mut(&font_key) {
            *last_used = frame_seq;
            if let Some(cached) = map.get(text) {
                return Arc::clone(cached);
            }
        }
        if self.total_entries >= MAX_DIFF_GALLEYS * 2 {
            self.by_font
                .retain(|_, (last_used, _)| *last_used == frame_seq);
            self.total_entries = self.by_font.values().map(|(_, m)| m.len()).sum();
            if self.total_entries >= MAX_DIFF_GALLEYS * 2 {
                self.by_font.clear();
                self.total_entries = 0;
            }
        }
        let font_id = match kind {
            2 => FontId::new(font_px, theme::font_mono_bold()),
            1 => FontId::monospace(font_px),
            _ => FontId::proportional(font_px),
        };
        let galley = painter.layout_no_wrap(text.to_owned(), font_id, Color32::PLACEHOLDER);
        let entry = self
            .by_font
            .entry(font_key)
            .or_insert_with(|| (frame_seq, HashMap::new()));
        entry.0 = frame_seq;
        entry.1.insert(text.to_owned(), Arc::clone(&galley));
        self.total_entries += 1;
        galley
    }
}

#[derive(Clone, Default)]
struct SharedGalleyCache(Arc<Mutex<DiffGalleyCache>>);

impl std::fmt::Debug for SharedGalleyCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedGalleyCache(..)")
    }
}

#[derive(Clone, Debug)]
pub struct KicadDiffViewState {
    pub mode: DiffOverlayMode,
    pub wipe_ratio: f32,
    pub blink_period_secs: f64,
    pub blink_paused: bool,
    pub blink_show_after: bool,
    pub fit_mode: bool,
    pub zoom: f32,
    pub pan: Vec2,
    pub pending_focus_bbox: Option<BBox>,
    pub selected_item: Option<usize>,
    dragging_wipe: bool,
    prev_hud_rects: [Rect; 4],
    prev_hud_count: u8,
    galley_cache: SharedGalleyCache,
}

impl Default for KicadDiffViewState {
    fn default() -> Self {
        Self::new()
    }
}

impl KicadDiffViewState {
    pub fn new() -> Self {
        Self {
            mode: DiffOverlayMode::Composite,
            wipe_ratio: 0.5,
            blink_period_secs: 0.85,
            blink_paused: false,
            blink_show_after: true,
            fit_mode: true,
            zoom: 1.0,
            pan: Vec2::ZERO,
            pending_focus_bbox: None,
            selected_item: None,
            dragging_wipe: false,
            prev_hud_rects: [Rect::NOTHING; 4],
            prev_hud_count: 0,
            galley_cache: SharedGalleyCache::default(),
        }
    }

    pub fn reset(&mut self) {
        self.fit_mode = true;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.pending_focus_bbox = None;
    }

    pub fn zoom_to_changes(&mut self, diff: &KicadDiff) {
        let cb = diff.changed_bbox();
        if cb.valid {
            self.pending_focus_bbox = Some(cb.expand(cb.width().max(cb.height()).max(4.0) * 0.14));
        } else {
            self.reset();
        }
    }

    fn apply_focus_bbox(&mut self, target: BBox, bounds: BBox, rect: Rect) {
        if !target.valid {
            return;
        }
        let (_, fit_scale) = ViewportXform::compute(bounds, rect, 1.0, Vec2::ZERO, false, 24.0);
        let tw = target.width().max(3.0);
        let th = target.height().max(3.0);
        let desired_scale = ((rect.width() as f64 * 0.68) / tw)
            .min((rect.height() as f64 * 0.64) / th);
        let next_zoom = (desired_scale / fit_scale.max(1e-4))
            .clamp(MIN_ZOOM as f64, MAX_ZOOM as f64) as f32;
        self.fit_mode = false;
        self.zoom = next_zoom;
        let actual_scale = fit_scale * (self.zoom as f64);
        let wc = bounds.center();
        let tc = target.center();
        self.pan = Vec2::new(
            -((tc[0] - wc[0]) * actual_scale) as f32,
            -((tc[1] - wc[1]) * actual_scale) as f32,
        );
    }
}

pub fn paint_kicad_diff_interactive(
    ui: &mut Ui,
    diff: &KicadDiff,
    state: &mut KicadDiffViewState,
    height: f32,
) {
    let dark = ui.visuals().dark_mode;
    let p = theme::palette(ui);
    let is_pcb = matches!(diff, KicadDiff::Pcb(_));
    let on_dark = is_pcb || dark;

    let alloc_w = ui.available_width().max(120.0);
    let alloc_h = height.max(120.0);
    let (rect, mut response) =
        ui.allocate_exact_size(Vec2::new(alloc_w, alloc_h), Sense::click_and_drag());

    let bounds = diff.bounds();
    if let Some(target) = state.pending_focus_bbox.take() {
        state.apply_focus_bbox(target, bounds, rect);
    }

    let (pointer_pos, press_origin) =
        ui.input(|i| (i.pointer.hover_pos(), i.pointer.press_origin()));
    let interact_pos = response.interact_pointer_pos();
    let popup_open = egui::Popup::is_any_open(ui.ctx());
    let prev_hud = &state.prev_hud_rects[..state.prev_hud_count as usize];
    let in_hud = |pos: Pos2| prev_hud.iter().any(|r| r.contains(pos));
    let pointer_in_hud = popup_open || pointer_pos.is_some_and(in_hud);
    let press_in_hud =
        popup_open || press_origin.is_some_and(in_hud) || interact_pos.is_some_and(in_hud);

    // Wipe split handle drag vs canvas pan
    let split_x = rect.left() + rect.width() * state.wipe_ratio.clamp(0.05, 0.95);
    let near_wipe = state.mode == DiffOverlayMode::Wipe
        && !pointer_in_hud
        && pointer_pos.is_some_and(|pos| rect.contains(pos) && (pos.x - split_x).abs() <= 9.0);

    if near_wipe {
        response = response.on_hover_cursor(CursorIcon::ResizeHorizontal);
    }
    if response.drag_started() && near_wipe {
        state.dragging_wipe = true;
    }
    if response.drag_stopped() {
        state.dragging_wipe = false;
    }

    if state.dragging_wipe {
        if let Some(pos) = response.interact_pointer_pos().or(pointer_pos) {
            state.wipe_ratio = ((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.05, 0.95);
        }
        response = response.on_hover_cursor(CursorIcon::ResizeHorizontal);
    } else if response.dragged() && !press_in_hud {
        state.fit_mode = false;
        state.pan += ui.input(|i| i.pointer.delta());
        response = response.on_hover_cursor(CursorIcon::Grabbing);
    }

    // Pointer-anchored zoom
    if response.hovered() && !pointer_in_hud {
        let (zoom_delta, scroll_y) = ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta.y));
        let factor = if (zoom_delta - 1.0_f32).abs() > 1e-4_f32 {
            zoom_delta
        } else if scroll_y.abs() > 0.01_f32 {
            (scroll_y * 0.0028_f32).exp()
        } else {
            1.0_f32
        };
        if (factor - 1.0_f32).abs() > 1e-4_f32 {
            let prev = state.zoom;
            let next = (prev * factor).clamp(MIN_ZOOM, MAX_ZOOM);
            if let Some(cursor) = response.hover_pos() {
                let anchor = cursor - rect.center();
                let ratio = next / prev.max(1e-4_f32);
                state.pan = anchor * (1.0_f32 - ratio) + state.pan * ratio;
            }
            state.fit_mode = false;
            state.zoom = next;
        }
    }

    if response.double_clicked() && !press_in_hud {
        state.reset();
    }

    let (mut xf, _) = ViewportXform::compute(
        bounds,
        rect,
        if state.fit_mode { 1.0 } else { state.zoom },
        if state.fit_mode { Vec2::ZERO } else { state.pan },
        false,
        24.0,
    );
    if !state.fit_mode {
        let max_px = ((bounds.width() * xf.scale) as f32 * 0.72 + rect.width() * 0.42).max(100.0);
        let max_py =
            ((bounds.height() * xf.scale) as f32 * 0.72 + rect.height() * 0.42).max(100.0);
        let clamped = Vec2::new(
            state.pan.x.clamp(-max_px, max_px),
            state.pan.y.clamp(-max_py, max_py),
        );
        if clamped != state.pan {
            state.pan = clamped;
            let (recomputed, _) =
                ViewportXform::compute(bounds, rect, state.zoom, state.pan, false, 24.0);
            xf = recomputed;
        }
    }

    // Determine Blink phase (wake only at the next phase flip, never polling in Composite/Wipe/paused)
    let blink_after = if state.mode == DiffOverlayMode::Blink {
        if state.blink_paused {
            state.blink_show_after
        } else {
            let t = ui.ctx().input(|i| i.time);
            let period = state.blink_period_secs.max(0.25);
            let phase = (t / period).floor();
            let next_flip_t = (phase + 1.0) * period;
            let wait_secs = (next_flip_t - t).clamp(0.016, period);
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs_f64(wait_secs));
            (phase as i64).rem_euclid(2) == 1
        }
    } else {
        true
    };

    // Paint diff viewport according to active overlay mode
    let painter = ui.painter().with_clip_rect(rect);
    let bg = if is_pcb {
        palette::PCB_BG
    } else {
        SchPalette::for_theme(dark).bg
    };
    painter.rect_filled(rect, CornerRadius::same(6), bg);

    // Floating translucent HUD palette (shared by viewport side pills and overlays)
    let hud_bg = if on_dark {
        Color32::from_rgba_unmultiplied(18, 25, 31, 226)
    } else {
        Color32::from_rgba_unmultiplied(252, 250, 244, 234)
    };
    let hud_border = if on_dark {
        Color32::from_rgba_unmultiplied(84, 108, 124, 160)
    } else {
        Color32::from_rgba_unmultiplied(166, 158, 144, 185)
    };
    let hud_text = if on_dark {
        Color32::from_rgb(232, 240, 246)
    } else {
        Color32::from_rgb(30, 34, 38)
    };
    let hud_muted = if on_dark {
        Color32::from_rgb(148, 170, 184)
    } else {
        Color32::from_rgb(94, 98, 96)
    };

    let galley_arc = Arc::clone(&state.galley_cache.0);
    let mut galleys = match galley_arc.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    galleys.begin_frame(ui.ctx().pixels_per_point().to_bits());

    match state.mode {
        DiffOverlayMode::Composite => match diff {
            KicadDiff::Pcb(d) => paint_pcb_composite(&painter, &xf, d, &mut galleys),
            KicadDiff::Schematic(d) => paint_sch_composite(&painter, &xf, d, dark, &mut galleys),
        },
        DiffOverlayMode::Wipe => {
            let cur_split_x = rect.left() + rect.width() * state.wipe_ratio.clamp(0.05, 0.95);
            let left_rect = Rect::from_min_max(rect.min, Pos2::new(cur_split_x, rect.bottom()));
            let right_rect = Rect::from_min_max(Pos2::new(cur_split_x, rect.top()), rect.max);

            let left_p = painter.with_clip_rect(left_rect);
            let right_p = painter.with_clip_rect(right_rect);
            match diff {
                KicadDiff::Pcb(d) => {
                    let left_xf = sub_viewport_xform(&xf, left_rect, 8.0);
                    let right_xf = sub_viewport_xform(&xf, right_rect, 8.0);
                    let cache = d.paint_cache.get_or_init();
                    let before_side = cache.before_side(d);
                    let after_side = cache.after_side(d);
                    paint_pcb_single_side(&left_p, &left_xf, &d.before, before_side);
                    paint_pcb_single_side(&right_p, &right_xf, &d.after, after_side);
                }
                KicadDiff::Schematic(d) => {
                    let left_xf = sub_viewport_xform(&xf, left_rect, 24.0);
                    let right_xf = sub_viewport_xform(&xf, right_rect, 24.0);
                    let cache = d.paint_cache.get_or_init();
                    let before_side = cache.before_side(d);
                    let after_side = cache.after_side(d);
                    paint_sch_single_side(&left_p, &left_xf, &d.before, before_side, dark, &mut galleys);
                    paint_sch_single_side(&right_p, &right_xf, &d.after, after_side, dark, &mut galleys);
                }
            }

            // Crisp vertical wipe rail + drag grip
            let rail_col = if on_dark {
                Color32::from_rgb(232, 240, 248)
            } else {
                p.accent
            };
            painter.line_segment(
                [Pos2::new(cur_split_x, rect.top()), Pos2::new(cur_split_x, rect.bottom())],
                Stroke::new(1.5_f32, rail_col),
            );
            let handle = Rect::from_center_size(
                Pos2::new(cur_split_x, rect.center().y),
                Vec2::new(16.0, 28.0),
            );
            painter.rect(
                handle,
                CornerRadius::same(8),
                if on_dark {
                    Color32::from_rgba_unmultiplied(20, 28, 34, 235)
                } else {
                    Color32::from_rgba_unmultiplied(252, 250, 244, 240)
                },
                Stroke::new(1.1_f32, rail_col),
                StrokeKind::Inside,
            );
            let grip_g = galleys.layout_no_wrap(&painter, "⇄", false, 11.0_f32);
            painter.galley(
                Pos2::new(
                    handle.center().x - grip_g.size().x * 0.5,
                    handle.center().y - grip_g.size().y * 0.5,
                ),
                grip_g,
                rail_col,
            );

            // Compact BEFORE / AFTER side pills
            paint_side_pill(
                &painter,
                Pos2::new(rect.left() + HUD_INSET, rect.bottom() - HUD_INSET - 20.0),
                "BEFORE",
                p.ink_on(palette::DIFF_REMOVED, hud_bg),
                on_dark,
                p,
                &mut galleys,
            );
            paint_side_pill_right(
                &painter,
                Pos2::new(rect.right() - HUD_INSET, rect.bottom() - HUD_INSET - 20.0),
                "AFTER",
                p.ink_on(palette::DIFF_ADDED, hud_bg),
                on_dark,
                p,
                &mut galleys,
            );
        }
        DiffOverlayMode::Blink => {
            match diff {
                KicadDiff::Pcb(d) => {
                    let cache = d.paint_cache.get_or_init();
                    if blink_after {
                        paint_pcb_single_side(&painter, &xf, &d.after, cache.after_side(d));
                    } else {
                        paint_pcb_single_side(&painter, &xf, &d.before, cache.before_side(d));
                    }
                }
                KicadDiff::Schematic(d) => {
                    let cache = d.paint_cache.get_or_init();
                    if blink_after {
                        paint_sch_single_side(&painter, &xf, &d.after, cache.after_side(d), dark, &mut galleys);
                    } else {
                        paint_sch_single_side(&painter, &xf, &d.before, cache.before_side(d), dark, &mut galleys);
                    }
                }
            }
            paint_side_pill(
                &painter,
                Pos2::new(rect.left() + HUD_INSET, rect.bottom() - HUD_INSET - 20.0),
                if blink_after { "AFTER (B)" } else { "BEFORE (A)" },
                p.ink_on(
                    if blink_after {
                        palette::DIFF_ADDED
                    } else {
                        palette::DIFF_REMOVED
                    },
                    hud_bg,
                ),
                on_dark,
                p,
                &mut galleys,
            );
        }
    }

    // Highlight selected DiffChangeItem bbox if any
    if let Some(sel_idx) = state.selected_item {
        if let Some(item) = diff.items().get(sel_idx) {
            if item.bbox.valid {
                let sr = xf.rect_to_screen(item.bbox).expand(5.0);
                if rect.intersects(sr.expand(3.0)) {
                    let col = item.status.color();
                    painter.rect_filled(sr, CornerRadius::same(5), with_alpha(col, 32));
                    painter.rect_stroke(
                        sr,
                        CornerRadius::same(5),
                        Stroke::new(2.0_f32, col),
                        StrokeKind::Outside,
                    );
                }
            }
        }
    }

    // Outer frame stroke
    painter.rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(1.0_f32, p.border),
        StrokeKind::Inside,
    );

    // Floating translucent HUD overlays inside the diff viewport
    let mut next_hud_rects = [Rect::NOTHING; 4];
    let mut next_hud_count = 0usize;
    let mut push_hud = |r: Rect| {
        if next_hud_count < next_hud_rects.len() {
            next_hud_rects[next_hud_count] = r;
            next_hud_count += 1;
        }
    };

    // Top-left floating mode switcher + Zoom to changes + Fit
    let tl_max = Rect::from_min_max(
        Pos2::new(rect.left() + HUD_INSET, rect.top() + HUD_INSET),
        Pos2::new(
            (rect.right() - HUD_INSET).max(rect.left() + 140.0),
            (rect.top() + HUD_INSET + 32.0).min(rect.bottom()),
        ),
    );
    let tl_resp = ui.scope_builder(
        UiBuilder::new()
            .id_salt((rect.min.x.to_bits(), rect.min.y.to_bits(), "kicad-diff-tl"))
            .max_rect(tl_max)
            .layout(egui::Layout::left_to_right(Align::Center)),
        |ui| {
            egui::Frame::new()
                .fill(hud_bg)
                .stroke(Stroke::new(0.9_f32, hud_border))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(6, 3))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for (lbl, mode) in [
                        ("Overlay", DiffOverlayMode::Composite),
                        ("Wipe", DiffOverlayMode::Wipe),
                        ("Blink", DiffOverlayMode::Blink),
                    ] {
                        let active = state.mode == mode;
                        let col = if active {
                            if on_dark {
                                Color32::from_rgb(245, 196, 108)
                            } else {
                                p.accent
                            }
                        } else {
                            hud_muted
                        };
                        if diff_hud_btn(ui, lbl, col, active).clicked() {
                            state.mode = mode;
                        }
                    }

                    if state.mode == DiffOverlayMode::Blink {
                        let pause_lbl = if state.blink_paused { "▶" } else { "⏸" };
                        if diff_hud_btn(ui, pause_lbl, hud_text, false)
                            .on_hover_text(if state.blink_paused {
                                "Resume A↔B blink"
                            } else {
                                "Pause A↔B blink"
                            })
                            .clicked()
                        {
                            state.blink_paused = !state.blink_paused;
                        }
                        if state.blink_paused
                            && diff_hud_btn(ui, "A↔B", hud_text, false)
                                .on_hover_text("Toggle Before / After")
                                .clicked()
                        {
                            state.blink_show_after = !state.blink_show_after;
                        }
                    }

                    ui.label(RichText::new("·").size(11.0).color(scale_alpha(hud_muted, 0.6)));

                    if diff.changed_bbox().valid
                        && diff_hud_btn(
                            ui,
                            "Zoom to changes",
                            p.ink_on(palette::DIFF_ADDED, hud_bg),
                            false,
                        )
                        .on_hover_text("Frame all added, removed, and moved elements")
                        .clicked()
                    {
                        state.zoom_to_changes(diff);
                    }
                    if diff_hud_btn(ui, "Fit", hud_text, state.fit_mode)
                        .on_hover_text("Reset zoom to fit full board/sheet")
                        .clicked()
                    {
                        state.reset();
                    }
                })
                .response
                .rect
        },
    );
    push_hud(tl_resp.inner);

    // Top-right concise summary chips (+N -M ~K), measured pixel-tight (stack formatted + galley cached)
    if rect.width() >= 360.0 {
        let (added_n, removed_n, modified_n) = match diff {
            KicadDiff::Pcb(d) => (
                d.added_tracks + d.added_vias + d.added_footprints,
                d.removed_tracks + d.removed_vias + d.removed_footprints,
                d.moved_footprints + d.modified_zones,
            ),
            KicadDiff::Schematic(d) => (
                d.added_symbols + d.added_wires + d.added_labels,
                d.removed_symbols + d.removed_wires + d.removed_labels,
                d.modified_symbols,
            ),
        };
        let mut chip_galleys: [Option<(Arc<egui::Galley>, Color32)>; 3] = [None, None, None];
        let mut chip_count = 0usize;
        let mut buf = [0u8; 24];
        for (prefix, count, col) in [
            (b'+', added_n, p.ink_on(palette::DIFF_ADDED, hud_bg)),
            (b'-', removed_n, p.ink_on(palette::DIFF_REMOVED, hud_bg)),
            (b'~', modified_n, p.ink_on(palette::DIFF_MODIFIED, hud_bg)),
        ] {
            if count > 0 {
                let txt = format_chip_buf(prefix, count, &mut buf);
                let g = galleys.layout_no_wrap_mono_bold(&painter, txt, 11.0_f32);
                chip_galleys[chip_count] = Some((g, col));
                chip_count += 1;
            }
        }
        if chip_count > 0 {
            let gap = 7.0_f32;
            let pad_x = 8.0_f32;
            let mut content_w = gap * (chip_count.saturating_sub(1) as f32);
            for slot in chip_galleys.iter().take(chip_count) {
                if let Some((g, _)) = slot {
                    content_w += g.size().x;
                }
            }
            let pill_w = content_w + pad_x * 2.0;
            let pill_h = 22.0_f32;
            let tr_rect = Rect::from_min_size(
                Pos2::new(rect.right() - HUD_INSET - pill_w, rect.top() + HUD_INSET),
                Vec2::new(pill_w, pill_h),
            );
            if tr_rect.left() > tl_resp.inner.right() + 8.0 {
                painter.rect(
                    tr_rect,
                    CornerRadius::same(6),
                    hud_bg,
                    Stroke::new(0.9_f32, hud_border),
                    StrokeKind::Inside,
                );
                let mut cursor_x = tr_rect.left() + pad_x;
                for slot in chip_galleys.into_iter().take(chip_count) {
                    if let Some((g, col)) = slot {
                        let w = g.size().x;
                        let h = g.size().y;
                        painter.galley(
                            Pos2::new(cursor_x, tr_rect.center().y - h * 0.5),
                            g,
                            col,
                        );
                        cursor_x += w + gap;
                    }
                }
                push_hud(tr_rect);
            }
        }
    }

    // Bottom clickable change chips strip (when Composite mode or space permits)
    let items = diff.items();
    if !items.is_empty() && rect.height() >= 180.0 && rect.width() >= 280.0 {
        let side_reserve = if state.mode == DiffOverlayMode::Composite {
            HUD_INSET
        } else {
            86.0
        };
        let strip_left = rect.left() + side_reserve;
        let strip_right = (rect.right() - side_reserve).max(strip_left + 100.0);
        let strip_rect = Rect::from_min_max(
            Pos2::new(strip_left, rect.bottom() - HUD_INSET - 26.0),
            Pos2::new(strip_right, rect.bottom() - HUD_INSET),
        );
        let strip_resp = ui.scope_builder(
            UiBuilder::new()
                .id_salt((rect.min.x.to_bits(), rect.min.y.to_bits(), "kicad-diff-chips"))
                .max_rect(strip_rect)
                .layout(egui::Layout::left_to_right(Align::Center)),
            |ui| {
                egui::ScrollArea::horizontal()
                    .id_salt((rect.min.x.to_bits(), rect.min.y.to_bits(), "kicad-diff-chip-scroll"))
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        let base_hud = if on_dark {
                            Color32::from_rgb(18, 25, 31)
                        } else {
                            Color32::from_rgb(252, 250, 244)
                        };
                        for (idx, item) in items.iter().take(18).enumerate() {
                            let col = item.status.color();
                            let selected = state.selected_item == Some(idx);
                            let chip_fill = if selected {
                                base_hud.lerp_to_gamma(col, 0.18)
                            } else {
                                hud_bg
                            };
                            let chip_ink = p.ink_on(col, chip_fill);
                            let chip_txt = format!("{} {}", item.status.symbol(), item.label);
                            let chip_rt = if selected {
                                design::mono_bold(chip_txt, 10.5_f32).color(chip_ink)
                            } else {
                                RichText::new(chip_txt)
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(chip_ink)
                            };
                            let btn = ui
                                .add(
                                    egui::Button::new(chip_rt)
                                    .fill(chip_fill)
                                    .stroke(Stroke::new(
                                        if selected { 1.25_f32 } else { 0.85_f32 },
                                        if selected { chip_ink } else { hud_border },
                                    ))
                                    .corner_radius(CornerRadius::same(11))
                                    .min_size(Vec2::new(0.0, 22.0)),
                                )
                                .on_hover_ui(|ui| {
                                    ui.label(format!("{}: {}", item.category, item.detail));
                                });
                            if btn.clicked() {
                                state.selected_item = Some(idx);
                                if item.bbox.valid {
                                    state.pending_focus_bbox = Some(item.bbox.expand(2.5));
                                }
                            }
                        }
                        if items.len() > 18 {
                            let extra = items.len() - 18;
                            let more_txt = format!("+{extra} more");
                            let more_ink = p.ink_on(hud_muted, hud_bg);
                            ui.add(
                                egui::Button::new(
                                    RichText::new(more_txt)
                                        .monospace()
                                        .size(10.5_f32)
                                        .color(more_ink),
                                )
                                .fill(hud_bg)
                                .stroke(Stroke::new(0.85_f32, hud_border))
                                .corner_radius(CornerRadius::same(11))
                                .min_size(Vec2::new(0.0, 22.0))
                                .sense(Sense::hover()),
                            )
                            .on_hover_text(format!(
                                "{extra} additional change {} not shown in quick strip ({} total)",
                                plural(extra, "item", "items"),
                                items.len(),
                            ));
                        }
                    });
                strip_rect
            },
        );
        push_hud(strip_resp.inner);
    }

    // Subtle scale bar readout in bottom-right corner when Composite mode
    if state.mode == DiffOverlayMode::Composite && items.is_empty() {
        if let Some((step_mm, bar_px)) = nice_scale_bar_mm(xf.scale) {
            let lbl = canvas::format_scale_mm(step_mm);
            let g = galleys.layout_no_wrap(&painter, &lbl, true, 9.5_f32);
            let bx = rect.right() - HUD_INSET - bar_px.max(g.size().x) - 10.0;
            let by = rect.bottom() - HUD_INSET - 22.0;
            painter.galley(Pos2::new(bx, by), g, hud_muted);
            painter.line_segment(
                [Pos2::new(bx, by + 14.0), Pos2::new(bx + bar_px, by + 14.0)],
                Stroke::new(1.5_f32, hud_muted),
            );
        }
    }

    state.prev_hud_rects = next_hud_rects;
    state.prev_hud_count = next_hud_count as u8;
}

// ---------------------------------------------------------------------------
// Lazy Per-Diff Interactive Geometry & Culling Caches
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct LazyPcbPaintCache(Arc<OnceLock<PcbPaintCache>>);

impl std::fmt::Debug for LazyPcbPaintCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LazyPcbPaintCache(..)")
    }
}

impl LazyPcbPaintCache {
    fn get_or_init(&self) -> &PcbPaintCache {
        self.0.get_or_init(PcbPaintCache::default)
    }
}

#[derive(Default)]
struct PcbPaintCache {
    after: OnceLock<PcbSidePaintCache>,
    before: OnceLock<PcbSidePaintCache>,
    before_changed_fps: OnceLock<Vec<(usize, DiffStatus, CachedFootprint)>>,
    removed_tracks: OnceLock<ChunkedIndexList>,
    added_tracks: OnceLock<ChunkedIndexList>,
    removed_vias: OnceLock<ChunkedIndexList>,
    added_vias: OnceLock<ChunkedIndexList>,
}

impl PcbPaintCache {
    fn after_side(&self, d: &PcbDiff) -> &PcbSidePaintCache {
        self.after.get_or_init(|| {
            build_pcb_side_cache(
                &d.after,
                &d.track_status_after,
                &d.via_status_after,
                &d.fp_status_after,
            )
        })
    }

    fn before_side(&self, d: &PcbDiff) -> &PcbSidePaintCache {
        self.before.get_or_init(|| {
            build_pcb_side_cache(
                &d.before,
                &d.track_status_before,
                &d.via_status_before,
                &d.fp_status_before,
            )
        })
    }

    fn before_changed_fps(&self, d: &PcbDiff) -> &[(usize, DiffStatus, CachedFootprint)] {
        self.before_changed_fps.get_or_init(|| {
            d.changed_fp_before
                .iter()
                .map(|&(idx, st)| {
                    (
                        idx,
                        st,
                        build_cached_footprint(idx, &d.before.footprints[idx], Some(st), false),
                    )
                })
                .collect()
        })
    }

    fn removed_tracks(&self, d: &PcbDiff) -> &ChunkedIndexList {
        self.removed_tracks.get_or_init(|| {
            build_chunked_track_indices(&d.before.tracks, &d.removed_track_indices)
        })
    }

    fn added_tracks(&self, d: &PcbDiff) -> &ChunkedIndexList {
        self.added_tracks.get_or_init(|| {
            build_chunked_track_indices(&d.after.tracks, &d.added_track_indices)
        })
    }

    fn removed_vias(&self, d: &PcbDiff) -> &ChunkedIndexList {
        self.removed_vias
            .get_or_init(|| build_chunked_via_indices(&d.before.vias, &d.removed_via_indices))
    }

    fn added_vias(&self, d: &PcbDiff) -> &ChunkedIndexList {
        self.added_vias
            .get_or_init(|| build_chunked_via_indices(&d.after.vias, &d.added_via_indices))
    }
}

struct ChunkedIndexList {
    items: Vec<(usize, [f32; 4])>,
    chunks: Vec<[f32; 4]>,
}

struct CachedZone {
    idx: usize,
    cull_bbox: [f32; 4],
    base_color: Color32,
    poly_bboxes: Vec<[f32; 4]>,
}

struct CachedTrack {
    idx: u32,
    cull_bbox: [f32; 4],
    base_color: Color32,
    dim_color: Color32,
    status: Option<DiffStatus>,
}

struct CachedPad {
    pad_idx: usize,
    cull_bbox: [f32; 4],
    base_color: Color32,
    dim_color: Color32,
    axis_rect: Option<BBox>,
    world_poly: Option<Vec<[f64; 2]>>,
    drill_poly: Option<Vec<[f64; 2]>>,
}

struct CachedGraphic {
    g_idx: usize,
    cull_bbox: [f32; 4],
    filled_tris: Vec<[u32; 3]>,
}

struct CachedFootprint {
    fp_idx: usize,
    cull_bbox: [f32; 4],
    status: Option<DiffStatus>,
    pads: Vec<CachedPad>,
    silk_graphics: Vec<CachedGraphic>,
}

struct CachedVia {
    idx: u32,
    cull_bbox: [f32; 4],
    status: Option<DiffStatus>,
}

struct PcbSidePaintCache {
    zones: Vec<CachedZone>,
    tracks: Vec<CachedTrack>,
    track_chunks: Vec<[f32; 4]>,
    footprints: Vec<CachedFootprint>,
    fp_chunks: Vec<[f32; 4]>,
    vias: Vec<CachedVia>,
    via_chunks: Vec<[f32; 4]>,
    edge_graphics: Vec<CachedGraphic>,
}

#[derive(Clone, Default)]
struct LazySchPaintCache(Arc<OnceLock<SchPaintCache>>);

impl std::fmt::Debug for LazySchPaintCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LazySchPaintCache(..)")
    }
}

impl LazySchPaintCache {
    fn get_or_init(&self) -> &SchPaintCache {
        self.0.get_or_init(SchPaintCache::default)
    }
}

#[derive(Default)]
struct SchPaintCache {
    after: OnceLock<SchSidePaintCache>,
    before: OnceLock<SchSidePaintCache>,
    before_changed_syms: OnceLock<Vec<(usize, DiffStatus, CachedSchSymbol)>>,
    removed_wires: OnceLock<ChunkedIndexList>,
    added_wires: OnceLock<ChunkedIndexList>,
}

impl SchPaintCache {
    fn after_side(&self, d: &SchDiff) -> &SchSidePaintCache {
        self.after.get_or_init(|| {
            build_sch_side_cache(
                &d.after,
                &d.sym_status_after,
                &d.wire_status_after,
                &d.label_status_after,
            )
        })
    }

    fn before_side(&self, d: &SchDiff) -> &SchSidePaintCache {
        self.before.get_or_init(|| {
            build_sch_side_cache(
                &d.before,
                &d.sym_status_before,
                &d.wire_status_before,
                &d.label_status_before,
            )
        })
    }

    fn before_changed_syms(&self, d: &SchDiff) -> &[(usize, DiffStatus, CachedSchSymbol)] {
        self.before_changed_syms.get_or_init(|| {
            d.changed_sym_before
                .iter()
                .map(|&(idx, st)| {
                    (
                        idx,
                        st,
                        build_cached_sch_symbol(idx, &d.before.symbols[idx], Some(st)),
                    )
                })
                .collect()
        })
    }

    fn removed_wires(&self, d: &SchDiff) -> &ChunkedIndexList {
        self.removed_wires.get_or_init(|| {
            build_chunked_wire_indices(&d.before.wires, &d.removed_wire_indices)
        })
    }

    fn added_wires(&self, d: &SchDiff) -> &ChunkedIndexList {
        self.added_wires
            .get_or_init(|| build_chunked_wire_indices(&d.after.wires, &d.added_wire_indices))
    }
}

struct CachedSchPrim {
    cull_bbox: [f32; 4],
    filled_tris: Vec<[u32; 3]>,
}

struct CachedSchSymbol {
    sym_idx: usize,
    cull_bbox: [f32; 4],
    status: Option<DiffStatus>,
    prims: Vec<CachedSchPrim>,
}

struct CachedSchWire {
    idx: u32,
    cull_bbox: [f32; 4],
    is_bus: bool,
    status: Option<DiffStatus>,
}

struct SchSidePaintCache {
    symbols: Vec<CachedSchSymbol>,
    sym_chunks: Vec<[f32; 4]>,
    wires: Vec<CachedSchWire>,
    wire_chunks: Vec<[f32; 4]>,
    label_status: Vec<Option<DiffStatus>>,
}

const EMPTY_F32_BBOX: [f32; 4] = [
    f32::INFINITY,
    f32::INFINITY,
    f32::NEG_INFINITY,
    f32::NEG_INFINITY,
];

#[inline]
fn bbox_to_f32_conservative(bb: BBox) -> [f32; 4] {
    if !bb.valid {
        return EMPTY_F32_BBOX;
    }
    let eps = 1e-2_f64;
    [
        (bb.min[0] - eps) as f32,
        (bb.min[1] - eps) as f32,
        (bb.max[0] + eps) as f32,
        (bb.max[1] + eps) as f32,
    ]
}

#[inline]
fn vis_bbox_f32(vis: BBox) -> [f32; 4] {
    [
        vis.min[0] as f32,
        vis.min[1] as f32,
        vis.max[0] as f32,
        vis.max[1] as f32,
    ]
}

#[inline]
fn intersects_f32(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}

#[inline]
fn union_f32(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

#[inline]
fn screen_bbox_of_two(a: Pos2, b: Pos2) -> Rect {
    Rect::from_min_max(
        Pos2::new(a.x.min(b.x), a.y.min(b.y)),
        Pos2::new(a.x.max(b.x), a.y.max(b.y)),
    )
}

#[inline]
fn via_cull_bbox(v: &PcbVia) -> BBox {
    let r = v.size.max(v.drill) * 0.5 + 0.05;
    BBox {
        min: [v.at[0] - r, v.at[1] - r],
        max: [v.at[0] + r, v.at[1] + r],
        valid: true,
    }
}

#[inline]
fn wire_cull_bbox(w: &SchWire) -> BBox {
    let bb = if w.bbox.valid {
        w.bbox
    } else {
        bbox_of_pts(&w.pts)
    };
    bb.expand(1.0)
}

fn build_chunks_from_bboxes<T>(items: &[T], get_bb: impl Fn(&T) -> [f32; 4]) -> Vec<[f32; 4]> {
    let mut chunks = Vec::with_capacity(items.len().div_ceil(CULL_CHUNK_SIZE));
    for slice in items.chunks(CULL_CHUNK_SIZE) {
        let mut acc = EMPTY_F32_BBOX;
        for item in slice {
            acc = union_f32(acc, get_bb(item));
        }
        chunks.push(acc);
    }
    chunks
}

fn build_chunked_track_indices(tracks: &[PcbTrack], indices: &[usize]) -> ChunkedIndexList {
    let mut items = Vec::with_capacity(indices.len());
    for &idx in indices {
        if let Some(tr) = tracks.get(idx) {
            if tr.pts.len() >= 2 {
                let bb = bbox_to_f32_conservative(track_cull_bbox(tr));
                items.push((idx, bb));
            }
        }
    }
    let chunks = build_chunks_from_bboxes(&items, |&(_, bb)| bb);
    ChunkedIndexList { items, chunks }
}

fn build_chunked_via_indices(vias: &[PcbVia], indices: &[usize]) -> ChunkedIndexList {
    let mut items = Vec::with_capacity(indices.len());
    for &idx in indices {
        if let Some(v) = vias.get(idx) {
            items.push((idx, bbox_to_f32_conservative(via_cull_bbox(v))));
        }
    }
    let chunks = build_chunks_from_bboxes(&items, |&(_, bb)| bb);
    ChunkedIndexList { items, chunks }
}

fn build_chunked_wire_indices(wires: &[SchWire], indices: &[usize]) -> ChunkedIndexList {
    let mut items = Vec::with_capacity(indices.len());
    for &idx in indices {
        if let Some(w) = wires.get(idx) {
            if w.pts.len() >= 2 {
                items.push((idx, bbox_to_f32_conservative(wire_cull_bbox(w))));
            }
        }
    }
    let chunks = build_chunks_from_bboxes(&items, |&(_, bb)| bb);
    ChunkedIndexList { items, chunks }
}

fn build_cached_pad(pad_idx: usize, pad: &PcbPad, fp_layer: &str) -> CachedPad {
    let dim = palette::DIFF_UNCHANGED_ALPHA;
    let base_color = pad_layer_color(pad, fp_layer);
    let dim_color = scale_alpha(base_color, dim);
    let drill_r = pad
        .drill
        .map(|[dx, dy]| dx.max(dy) * 0.5)
        .unwrap_or(0.0);
    let max_r = (pad.size[0].max(pad.size[1]) * 0.5).max(drill_r);
    let pad_box = BBox {
        min: [pad.at_board[0] - max_r, pad.at_board[1] - max_r],
        max: [pad.at_board[0] + max_r, pad.at_board[1] + max_r],
        valid: true,
    };
    let axis_rect = if pad.kind != PadKind::NpThruHole && matches!(pad.shape, PadShape::Rect) {
        axis_aligned_rect_bbox(pad.at_board, pad.size, pad.abs_angle_deg)
    } else {
        None
    };
    let world_poly = if pad.kind != PadKind::NpThruHole
        && !matches!(pad.shape, PadShape::Circle)
        && axis_rect.is_none()
    {
        Some(pad_world_polygon(
            pad.at_board,
            pad.size,
            pad.abs_angle_deg,
            pad.shape,
        ))
    } else {
        None
    };
    let drill_poly = pad.drill.and_then(|[dx, dy]| {
        if (dx - dy).abs() >= 1e-3 {
            Some(pad_world_polygon(
                pad.at_board,
                [dx, dy],
                pad.abs_angle_deg,
                PadShape::Oval,
            ))
        } else {
            None
        }
    });
    CachedPad {
        pad_idx,
        cull_bbox: bbox_to_f32_conservative(pad_box),
        base_color,
        dim_color,
        axis_rect,
        world_poly,
        drill_poly,
    }
}

fn build_cached_graphic(g_idx: usize, g: &PcbGraphic) -> CachedGraphic {
    let filled_tris = match g {
        PcbGraphic::Poly {
            pts, fill: true, ..
        } if pts.len() >= 3 => geom::triangulate_polygon(pts),
        _ => Vec::new(),
    };
    CachedGraphic {
        g_idx,
        cull_bbox: bbox_to_f32_conservative(graphic_cull_bbox(g)),
        filled_tris,
    }
}

fn build_cached_footprint(
    fp_idx: usize,
    fp: &PcbFootprint,
    status: Option<DiffStatus>,
    include_silk: bool,
) -> CachedFootprint {
    let mut bb = footprint_bbox(fp).expand(2.0);
    let mut pads = Vec::with_capacity(fp.pads.len());
    for (pi, pad) in fp.pads.iter().enumerate() {
        let cp = build_cached_pad(pi, pad, &fp.layer);
        bb.include([cp.cull_bbox[0] as f64, cp.cull_bbox[1] as f64]);
        bb.include([cp.cull_bbox[2] as f64, cp.cull_bbox[3] as f64]);
        pads.push(cp);
    }
    let mut silk_graphics = Vec::new();
    if include_silk {
        for (gi, g) in fp.graphics.iter().enumerate() {
            if is_silk_graphic(g) {
                let cg = build_cached_graphic(gi, g);
                bb.include([cg.cull_bbox[0] as f64, cg.cull_bbox[1] as f64]);
                bb.include([cg.cull_bbox[2] as f64, cg.cull_bbox[3] as f64]);
                silk_graphics.push(cg);
            }
        }
    }
    CachedFootprint {
        fp_idx,
        cull_bbox: bbox_to_f32_conservative(bb),
        status,
        pads,
        silk_graphics,
    }
}

fn build_pcb_side_cache(
    pcb: &PcbDoc,
    track_status: &[Option<DiffStatus>],
    via_status: &[Option<DiffStatus>],
    fp_status: &[Option<DiffStatus>],
) -> PcbSidePaintCache {
    let dim = palette::DIFF_UNCHANGED_ALPHA;

    let mut zones = Vec::with_capacity(pcb.zones.len());
    for (zi, z) in pcb.zones.iter().enumerate() {
        let base_color = palette::pcb_layer_style(&z.layer).color;
        let mut poly_bboxes = Vec::with_capacity(z.filled_polys.len());
        let mut z_bb = z.bbox;
        for (verts, _) in &z.filled_polys {
            let pbb = bbox_of_pts(verts);
            if !z_bb.valid {
                z_bb.include_bbox(pbb);
            }
            poly_bboxes.push(bbox_to_f32_conservative(pbb));
        }
        if !z_bb.valid {
            z_bb.include_bbox(bbox_of_pts(&z.outline));
        }
        zones.push(CachedZone {
            idx: zi,
            cull_bbox: bbox_to_f32_conservative(z_bb),
            base_color,
            poly_bboxes,
        });
    }

    let mut tracks = Vec::with_capacity(pcb.tracks.len());
    for (ti, tr) in pcb.tracks.iter().enumerate() {
        if tr.pts.len() < 2 {
            continue;
        }
        let base_color = palette::pcb_layer_style(&tr.layer).color;
        tracks.push(CachedTrack {
            idx: ti as u32,
            cull_bbox: bbox_to_f32_conservative(track_cull_bbox(tr)),
            base_color,
            dim_color: scale_alpha(base_color, dim),
            status: track_status.get(ti).copied().flatten(),
        });
    }
    let track_chunks = build_chunks_from_bboxes(&tracks, |t| t.cull_bbox);

    let mut footprints = Vec::with_capacity(pcb.footprints.len());
    for (fi, fp) in pcb.footprints.iter().enumerate() {
        let st = fp_status.get(fi).copied().flatten();
        footprints.push(build_cached_footprint(fi, fp, st, st.is_none()));
    }
    let fp_chunks = build_chunks_from_bboxes(&footprints, |f| f.cull_bbox);

    let mut vias = Vec::with_capacity(pcb.vias.len());
    for (vi, v) in pcb.vias.iter().enumerate() {
        vias.push(CachedVia {
            idx: vi as u32,
            cull_bbox: bbox_to_f32_conservative(via_cull_bbox(v)),
            status: via_status.get(vi).copied().flatten(),
        });
    }
    let via_chunks = build_chunks_from_bboxes(&vias, |v| v.cull_bbox);

    let mut edge_graphics = Vec::new();
    for (gi, g) in pcb.graphics.iter().enumerate() {
        if is_edge_graphic(g) {
            edge_graphics.push(build_cached_graphic(gi, g));
        }
    }

    PcbSidePaintCache {
        zones,
        tracks,
        track_chunks,
        footprints,
        fp_chunks,
        vias,
        via_chunks,
        edge_graphics,
    }
}

fn build_cached_sch_symbol(
    sym_idx: usize,
    sym: &SchSymbol,
    status: Option<DiffStatus>,
) -> CachedSchSymbol {
    let mut bb = symbol_bbox(sym).expand(4.0);
    let mut prims = Vec::with_capacity(sym.prims.len());
    for prim in &sym.prims {
        let pbb = sch_prim_cull_bbox(prim);
        bb.include_bbox(pbb);
        let filled_tris = match prim {
            SchPrim::Polyline {
                pts, fill: true, ..
            } if pts.len() >= 3 => geom::triangulate_polygon(pts),
            _ => Vec::new(),
        };
        prims.push(CachedSchPrim {
            cull_bbox: bbox_to_f32_conservative(pbb),
            filled_tris,
        });
    }
    for pin in &sym.pins {
        if !pin.hidden {
            bb.include(pin.tip);
            bb.include(pin.body);
        }
    }
    CachedSchSymbol {
        sym_idx,
        cull_bbox: bbox_to_f32_conservative(bb),
        status,
        prims,
    }
}

fn build_sch_side_cache(
    sch: &SchematicDoc,
    sym_status: &[Option<DiffStatus>],
    wire_status: &[Option<DiffStatus>],
    label_status: &[Option<DiffStatus>],
) -> SchSidePaintCache {
    let mut symbols = Vec::with_capacity(sch.symbols.len());
    for (si, sym) in sch.symbols.iter().enumerate() {
        let st = sym_status.get(si).copied().flatten();
        symbols.push(build_cached_sch_symbol(si, sym, st));
    }
    let sym_chunks = build_chunks_from_bboxes(&symbols, |s| s.cull_bbox);

    let mut wires = Vec::with_capacity(sch.wires.len());
    for (wi, w) in sch.wires.iter().enumerate() {
        if w.pts.len() < 2 {
            continue;
        }
        wires.push(CachedSchWire {
            idx: wi as u32,
            cull_bbox: bbox_to_f32_conservative(wire_cull_bbox(w)),
            is_bus: w.is_bus,
            status: wire_status.get(wi).copied().flatten(),
        });
    }
    let wire_chunks = build_chunks_from_bboxes(&wires, |w| w.cull_bbox);

    SchSidePaintCache {
        symbols,
        sym_chunks,
        wires,
        wire_chunks,
        label_status: label_status.to_vec(),
    }
}

fn sub_viewport_xform(xf: &ViewportXform, sub_rect: Rect, margin_px: f32) -> ViewportXform {
    let expanded = sub_rect.expand(margin_px);
    let p0 = xf.to_world(expanded.min);
    let p1 = xf.to_world(expanded.max);
    let mut sub = *xf;
    sub.visible_world = BBox {
        min: [p0[0].min(p1[0]), p0[1].min(p1[1])],
        max: [p0[0].max(p1[0]), p0[1].max(p1[1])],
        valid: true,
    };
    sub
}

fn format_chip_buf(prefix: u8, n: usize, buf: &mut [u8; 24]) -> &str {
    buf[0] = prefix;
    let mut digits = [0u8; 20];
    let mut len = 0usize;
    let mut v = n;
    if v == 0 {
        digits[0] = b'0';
        len = 1;
    } else {
        while v > 0 {
            digits[len] = b'0' + (v % 10) as u8;
            v /= 10;
            len += 1;
        }
    }
    for i in 0..len {
        buf[1 + i] = digits[len - 1 - i];
    }
    std::str::from_utf8(&buf[..1 + len]).unwrap_or("")
}

// ---------------------------------------------------------------------------
// Diff Scene Painters (Composite, Single-Side for Wipe/Blink)
// ---------------------------------------------------------------------------

fn paint_pcb_composite(
    painter: &egui::Painter,
    xf: &ViewportXform,
    d: &PcbDiff,
    galleys: &mut DiffGalleyCache,
) {
    let dim = palette::DIFF_UNCHANGED_ALPHA;
    let vis_f32 = vis_bbox_f32(xf.visible_world);
    let cache = d.paint_cache.get_or_init();
    let after_side = cache.after_side(d);

    // Board substrate
    let edge_bb = if d.after.edge_cuts_bbox.valid {
        d.after.edge_cuts_bbox
    } else {
        d.before.edge_cuts_bbox
    };
    if edge_bb.valid && edge_bb.intersects(xf.visible_world) {
        painter.rect_filled(
            xf.rect_to_screen(edge_bb),
            CornerRadius::same(2),
            palette::PCB_SUBSTRATE,
        );
    }

    // Dim unchanged zones (culled per zone AND per copper pour island)
    for cz in &after_side.zones {
        if !intersects_f32(cz.cull_bbox, vis_f32) {
            continue;
        }
        paint_zone_cached(
            painter,
            xf,
            &d.after.zones[cz.idx],
            &cz.poly_bboxes,
            vis_f32,
            with_alpha(cz.base_color, 26),
            with_alpha(cz.base_color, 48),
        );
    }

    // Dim unchanged tracks (chunked + compact bbox culled, exact draw order)
    for (ci, chunk) in after_side.tracks.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(after_side.track_chunks[ci], vis_f32) {
            continue;
        }
        for ct in chunk {
            if ct.status.is_some() || !intersects_f32(ct.cull_bbox, vis_f32) {
                continue;
            }
            paint_pcb_track_unchecked(
                painter,
                xf,
                &d.after.tracks[ct.idx as usize],
                ct.dim_color,
                1.0,
            );
        }
    }

    // Dim unchanged footprints & pads (chunked + cached pad polygons + pre-filtered silk)
    let silk = scale_alpha(palette::pcb_layer_style("F.SilkS").color, dim * 0.75);
    for (ci, chunk) in after_side.footprints.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(after_side.fp_chunks[ci], vis_f32) {
            continue;
        }
        for cfp in chunk {
            if cfp.status.is_some() || !intersects_f32(cfp.cull_bbox, vis_f32) {
                continue;
            }
            let fp = &d.after.footprints[cfp.fp_idx];
            for cpad in &cfp.pads {
                if !intersects_f32(cpad.cull_bbox, vis_f32) {
                    continue;
                }
                paint_pcb_pad_cached(
                    painter,
                    xf,
                    &fp.pads[cpad.pad_idx],
                    cpad,
                    cpad.dim_color,
                    palette::PCB_BG,
                );
            }
            for cg in &cfp.silk_graphics {
                if !intersects_f32(cg.cull_bbox, vis_f32) {
                    continue;
                }
                paint_pcb_graphic_cached(
                    painter,
                    xf,
                    &fp.graphics[cg.g_idx],
                    &cg.filled_tris,
                    silk,
                    0.75,
                );
            }
        }
    }

    // Dim unchanged vias
    let dim_via = scale_alpha(Color32::from_rgb(206, 214, 222), dim);
    for (ci, chunk) in after_side.vias.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(after_side.via_chunks[ci], vis_f32) {
            continue;
        }
        for cv in chunk {
            if cv.status.is_some() || !intersects_f32(cv.cull_bbox, vis_f32) {
                continue;
            }
            paint_pcb_via(
                painter,
                xf,
                &d.after.vias[cv.idx as usize],
                dim_via,
                palette::PCB_BG,
                1.2,
            );
        }
    }

    // Board outline (pre-filtered Edge.Cuts only)
    let edge_col = scale_alpha(palette::pcb_layer_style("Edge.Cuts").color, 0.55);
    for cg in &after_side.edge_graphics {
        if !intersects_f32(cg.cull_bbox, vis_f32) {
            continue;
        }
        paint_pcb_graphic_cached(
            painter,
            xf,
            &d.after.graphics[cg.g_idx],
            &cg.filled_tris,
            edge_col,
            1.3,
        );
    }

    // REMOVED tracks, vias, footprints (coral) — iterate ONLY changed indices
    let rem_tracks = cache.removed_tracks(d);
    for (ci, chunk) in rem_tracks.items.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(rem_tracks.chunks[ci], vis_f32) {
            continue;
        }
        for &(idx, bb) in chunk {
            if !intersects_f32(bb, vis_f32) {
                continue;
            }
            paint_pcb_track_unchecked(
                painter,
                xf,
                &d.before.tracks[idx],
                palette::DIFF_REMOVED,
                2.0,
            );
        }
    }
    let rem_vias = cache.removed_vias(d);
    for (ci, chunk) in rem_vias.items.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(rem_vias.chunks[ci], vis_f32) {
            continue;
        }
        for &(idx, bb) in chunk {
            if !intersects_f32(bb, vis_f32) {
                continue;
            }
            paint_pcb_via(
                painter,
                xf,
                &d.before.vias[idx],
                palette::DIFF_REMOVED,
                palette::PCB_BG,
                2.2,
            );
        }
    }
    let mod_ghost_col = scale_alpha(palette::DIFF_MODIFIED, 0.45);
    for (idx, st, cfp) in cache.before_changed_fps(d) {
        let col = match st {
            DiffStatus::Removed => palette::DIFF_REMOVED,
            DiffStatus::Modified => mod_ghost_col,
            DiffStatus::Added => continue,
        };
        paint_diff_footprint_cached(
            painter,
            xf,
            &d.before.footprints[*idx],
            cfp,
            col,
            true,
            vis_f32,
            galleys,
        );
    }

    // ADDED & MODIFIED tracks, vias, footprints (emerald / amber) — iterate ONLY changed indices
    let add_tracks = cache.added_tracks(d);
    for (ci, chunk) in add_tracks.items.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(add_tracks.chunks[ci], vis_f32) {
            continue;
        }
        for &(idx, bb) in chunk {
            if !intersects_f32(bb, vis_f32) {
                continue;
            }
            paint_pcb_track_unchecked(painter, xf, &d.after.tracks[idx], palette::DIFF_ADDED, 2.0);
        }
    }
    let add_vias = cache.added_vias(d);
    for (ci, chunk) in add_vias.items.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(add_vias.chunks[ci], vis_f32) {
            continue;
        }
        for &(idx, bb) in chunk {
            if !intersects_f32(bb, vis_f32) {
                continue;
            }
            paint_pcb_via(
                painter,
                xf,
                &d.after.vias[idx],
                palette::DIFF_ADDED,
                palette::PCB_BG,
                2.2,
            );
        }
    }
    for &(idx, st) in &d.changed_fp_after {
        let col = match st {
            DiffStatus::Added => palette::DIFF_ADDED,
            DiffStatus::Modified => palette::DIFF_MODIFIED,
            DiffStatus::Removed => continue,
        };
        paint_diff_footprint_cached(
            painter,
            xf,
            &d.after.footprints[idx],
            &after_side.footprints[idx],
            col,
            false,
            vis_f32,
            galleys,
        );
    }

    // Displacement vectors for moved footprints
    for (from, to, lbl) in &d.fp_move_vectors {
        paint_move_arrow(painter, xf, *from, *to, lbl, palette::DIFF_MODIFIED, galleys);
    }
}

fn paint_pcb_single_side(
    painter: &egui::Painter,
    xf: &ViewportXform,
    pcb: &PcbDoc,
    side: &PcbSidePaintCache,
) {
    let vis_f32 = vis_bbox_f32(xf.visible_world);
    let clip = painter.clip_rect();

    if pcb.edge_cuts_bbox.valid && pcb.edge_cuts_bbox.intersects(xf.visible_world) {
        painter.rect_filled(
            xf.rect_to_screen(pcb.edge_cuts_bbox),
            CornerRadius::same(2),
            palette::PCB_SUBSTRATE,
        );
    }
    for cz in &side.zones {
        if !intersects_f32(cz.cull_bbox, vis_f32) {
            continue;
        }
        paint_zone_cached(
            painter,
            xf,
            &pcb.zones[cz.idx],
            &cz.poly_bboxes,
            vis_f32,
            with_alpha(cz.base_color, 54),
            with_alpha(cz.base_color, 92),
        );
    }
    for (ci, chunk) in side.tracks.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(side.track_chunks[ci], vis_f32) {
            continue;
        }
        for ct in chunk {
            if !intersects_f32(ct.cull_bbox, vis_f32) {
                continue;
            }
            let (col, min_px) = match ct.status {
                Some(s) => (s.color(), 1.8_f32),
                None => (ct.base_color, 1.15_f32),
            };
            paint_pcb_track_unchecked(painter, xf, &pcb.tracks[ct.idx as usize], col, min_px);
        }
    }
    for (ci, chunk) in side.footprints.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(side.fp_chunks[ci], vis_f32) {
            continue;
        }
        for cfp in chunk {
            if !intersects_f32(cfp.cull_bbox, vis_f32) {
                continue;
            }
            let fp = &pcb.footprints[cfp.fp_idx];
            let st_col = cfp.status.map(DiffStatus::color);
            for cpad in &cfp.pads {
                if !intersects_f32(cpad.cull_bbox, vis_f32) {
                    continue;
                }
                paint_pcb_pad_cached(
                    painter,
                    xf,
                    &fp.pads[cpad.pad_idx],
                    cpad,
                    st_col.unwrap_or(cpad.base_color),
                    palette::PCB_BG,
                );
            }
            if let Some(col) = st_col {
                if fp.bbox.valid {
                    let sr = xf.rect_to_screen(fp.bbox).expand(2.0);
                    if clip.intersects(sr.expand(2.0)) {
                        painter.rect_stroke(
                            sr,
                            CornerRadius::same(2),
                            Stroke::new(1.4_f32, col),
                            StrokeKind::Outside,
                        );
                    }
                }
            }
        }
    }
    let via_base = Color32::from_rgb(206, 214, 222);
    for (ci, chunk) in side.vias.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(side.via_chunks[ci], vis_f32) {
            continue;
        }
        for cv in chunk {
            if !intersects_f32(cv.cull_bbox, vis_f32) {
                continue;
            }
            let (col, min_r) = match cv.status {
                Some(s) => (s.color(), 2.0_f32),
                None => (via_base, 1.4_f32),
            };
            paint_pcb_via(
                painter,
                xf,
                &pcb.vias[cv.idx as usize],
                col,
                palette::PCB_BG,
                min_r,
            );
        }
    }
    let edge_col = palette::pcb_layer_style("Edge.Cuts").color;
    for cg in &side.edge_graphics {
        if !intersects_f32(cg.cull_bbox, vis_f32) {
            continue;
        }
        paint_pcb_graphic_cached(
            painter,
            xf,
            &pcb.graphics[cg.g_idx],
            &cg.filled_tris,
            edge_col,
            1.5,
        );
    }
}

fn paint_sch_composite(
    painter: &egui::Painter,
    xf: &ViewportXform,
    d: &SchDiff,
    dark: bool,
    galleys: &mut DiffGalleyCache,
) {
    let pal = SchPalette::for_theme(dark);
    let dim = palette::DIFF_UNCHANGED_ALPHA;
    let vis_f32 = vis_bbox_f32(xf.visible_world);
    let cache = d.paint_cache.get_or_init();
    let after_side = cache.after_side(d);

    // Dim paper frame
    if let Some([pw, ph]) = d.after.paper_size.or(d.before.paper_size) {
        let paper_bb = BBox {
            min: [0.0, 0.0],
            max: [pw, ph],
            valid: true,
        };
        if paper_bb.intersects(xf.visible_world) {
            let outer = xf.rect_to_screen(paper_bb);
            painter.rect_stroke(
                outer,
                CornerRadius::ZERO,
                Stroke::new(1.0_f32, scale_alpha(pal.paper_border, 0.45)),
                StrokeKind::Inside,
            );
        }
    }

    // Dim unchanged symbols (chunked + pre-triangulated)
    let dim_sym_stroke = scale_alpha(pal.symbol_stroke, dim);
    let dim_sym_fill = scale_alpha(pal.symbol_fill, dim);
    let dim_pin = scale_alpha(pal.pin, dim);
    for (ci, chunk) in after_side.symbols.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(after_side.sym_chunks[ci], vis_f32) {
            continue;
        }
        for csym in chunk {
            if csym.status.is_some() || !intersects_f32(csym.cull_bbox, vis_f32) {
                continue;
            }
            paint_diff_symbol_cached(
                painter,
                xf,
                &d.after.symbols[csym.sym_idx],
                csym,
                dim_sym_stroke,
                dim_sym_fill,
                dim_pin,
                false,
                vis_f32,
                galleys,
            );
        }
    }

    // Dim unchanged wires & labels
    let dim_wire_stroke = Stroke::new(1.1_f32, scale_alpha(pal.wire, dim));
    let dim_bus_stroke = Stroke::new(1.1_f32, scale_alpha(pal.bus, dim));
    for (ci, chunk) in after_side.wires.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(after_side.wire_chunks[ci], vis_f32) {
            continue;
        }
        for cw in chunk {
            if cw.status.is_some() || !intersects_f32(cw.cull_bbox, vis_f32) {
                continue;
            }
            paint_wire_pts(
                painter,
                xf,
                &d.after.wires[cw.idx as usize].pts,
                if cw.is_bus { dim_bus_stroke } else { dim_wire_stroke },
            );
        }
    }
    let dim_lbl_col = scale_alpha(pal.label_local, dim);
    for (idx, lbl) in d.after.labels.iter().enumerate() {
        if d.label_status_after.get(idx).copied().flatten().is_some() {
            continue;
        }
        paint_sch_label_flag_cached(
            painter,
            xf,
            lbl,
            dim_lbl_col,
            Color32::TRANSPARENT,
            true,
            galleys,
        );
    }

    // REMOVED symbols, wires, labels (coral) — iterate ONLY changed indices + frustum culled
    let rem_fill = with_alpha(palette::DIFF_REMOVED, 32);
    let mod_ghost_col = scale_alpha(palette::DIFF_MODIFIED, 0.42);
    let mod_ghost_fill = with_alpha(palette::DIFF_MODIFIED, 18);
    for (idx, st, csym) in cache.before_changed_syms(d) {
        if !intersects_f32(csym.cull_bbox, vis_f32) {
            continue;
        }
        match st {
            DiffStatus::Removed => {
                paint_diff_symbol_cached(
                    painter,
                    xf,
                    &d.before.symbols[*idx],
                    csym,
                    palette::DIFF_REMOVED,
                    rem_fill,
                    palette::DIFF_REMOVED,
                    true,
                    vis_f32,
                    galleys,
                );
            }
            DiffStatus::Modified => {
                paint_diff_symbol_cached(
                    painter,
                    xf,
                    &d.before.symbols[*idx],
                    csym,
                    mod_ghost_col,
                    mod_ghost_fill,
                    mod_ghost_col,
                    false,
                    vis_f32,
                    galleys,
                );
            }
            DiffStatus::Added => {}
        }
    }
    let rem_wire_stroke = Stroke::new(2.2_f32, palette::DIFF_REMOVED);
    let rem_wires = cache.removed_wires(d);
    for (ci, chunk) in rem_wires.items.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(rem_wires.chunks[ci], vis_f32) {
            continue;
        }
        for &(idx, bb) in chunk {
            if !intersects_f32(bb, vis_f32) {
                continue;
            }
            paint_wire_pts(painter, xf, &d.before.wires[idx].pts, rem_wire_stroke);
        }
    }
    let rem_lbl_bg = with_alpha(palette::DIFF_REMOVED, 36);
    for &idx in &d.removed_label_indices {
        paint_sch_label_flag_cached(
            painter,
            xf,
            &d.before.labels[idx],
            palette::DIFF_REMOVED,
            rem_lbl_bg,
            true,
            galleys,
        );
    }

    // ADDED & MODIFIED symbols, wires, labels (emerald / amber) — iterate ONLY changed indices
    let add_fill = with_alpha(palette::DIFF_ADDED, 36);
    let mod_fill = with_alpha(palette::DIFF_MODIFIED, 36);
    for &(idx, st) in &d.changed_sym_after {
        let csym = &after_side.symbols[idx];
        if !intersects_f32(csym.cull_bbox, vis_f32) {
            continue;
        }
        match st {
            DiffStatus::Added => {
                paint_diff_symbol_cached(
                    painter,
                    xf,
                    &d.after.symbols[idx],
                    csym,
                    palette::DIFF_ADDED,
                    add_fill,
                    palette::DIFF_ADDED,
                    true,
                    vis_f32,
                    galleys,
                );
            }
            DiffStatus::Modified => {
                paint_diff_symbol_cached(
                    painter,
                    xf,
                    &d.after.symbols[idx],
                    csym,
                    palette::DIFF_MODIFIED,
                    mod_fill,
                    palette::DIFF_MODIFIED,
                    true,
                    vis_f32,
                    galleys,
                );
            }
            DiffStatus::Removed => {}
        }
    }
    let add_wire_stroke = Stroke::new(2.2_f32, palette::DIFF_ADDED);
    let add_wires = cache.added_wires(d);
    for (ci, chunk) in add_wires.items.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(add_wires.chunks[ci], vis_f32) {
            continue;
        }
        for &(idx, bb) in chunk {
            if !intersects_f32(bb, vis_f32) {
                continue;
            }
            paint_wire_pts(painter, xf, &d.after.wires[idx].pts, add_wire_stroke);
        }
    }
    let add_lbl_bg = with_alpha(palette::DIFF_ADDED, 36);
    for &idx in &d.added_label_indices {
        paint_sch_label_flag_cached(
            painter,
            xf,
            &d.after.labels[idx],
            palette::DIFF_ADDED,
            add_lbl_bg,
            true,
            galleys,
        );
    }

    // Displacement vectors for moved symbols
    for (from, to, lbl) in &d.sym_move_vectors {
        paint_move_arrow(painter, xf, *from, *to, lbl, palette::DIFF_MODIFIED, galleys);
    }
}

fn paint_sch_single_side(
    painter: &egui::Painter,
    xf: &ViewportXform,
    sch: &SchematicDoc,
    side: &SchSidePaintCache,
    dark: bool,
    galleys: &mut DiffGalleyCache,
) {
    let pal = SchPalette::for_theme(dark);
    let vis_f32 = vis_bbox_f32(xf.visible_world);

    if let Some([pw, ph]) = sch.paper_size {
        let paper_bb = BBox {
            min: [0.0, 0.0],
            max: [pw, ph],
            valid: true,
        };
        if paper_bb.intersects(xf.visible_world) {
            let outer = xf.rect_to_screen(paper_bb);
            painter.rect_stroke(
                outer,
                CornerRadius::ZERO,
                Stroke::new(1.0_f32, pal.paper_border),
                StrokeKind::Inside,
            );
        }
    }
    for (ci, chunk) in side.symbols.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(side.sym_chunks[ci], vis_f32) {
            continue;
        }
        for csym in chunk {
            if !intersects_f32(csym.cull_bbox, vis_f32) {
                continue;
            }
            let (stroke, fill, pin) = match csym.status {
                Some(s) => {
                    let c = s.color();
                    (c, with_alpha(c, 36), c)
                }
                None => (pal.symbol_stroke, pal.symbol_fill, pal.pin),
            };
            paint_diff_symbol_cached(
                painter,
                xf,
                &sch.symbols[csym.sym_idx],
                csym,
                stroke,
                fill,
                pin,
                csym.status.is_some(),
                vis_f32,
                galleys,
            );
        }
    }
    let wire_stroke = Stroke::new(1.3_f32, pal.wire);
    let bus_stroke = Stroke::new(2.4_f32, pal.bus);
    for (ci, chunk) in side.wires.chunks(CULL_CHUNK_SIZE).enumerate() {
        if !intersects_f32(side.wire_chunks[ci], vis_f32) {
            continue;
        }
        for cw in chunk {
            if !intersects_f32(cw.cull_bbox, vis_f32) {
                continue;
            }
            let stroke = match cw.status {
                Some(s) => Stroke::new(2.2_f32, s.color()),
                None if cw.is_bus => bus_stroke,
                None => wire_stroke,
            };
            paint_wire_pts(painter, xf, &sch.wires[cw.idx as usize].pts, stroke);
        }
    }
    let j_r = xf.len_px(0.45).clamp(2.0, 5.5);
    for j in &sch.junctions {
        if xf.visible_world.contains(j.at) {
            painter.circle_filled(xf.to_screen(j.at), j_r, pal.junction);
        }
    }
    let flag_bg = if dark {
        Color32::from_rgba_unmultiplied(28, 36, 44, 210)
    } else {
        Color32::from_rgba_unmultiplied(253, 250, 238, 225)
    };
    for (idx, lbl) in sch.labels.iter().enumerate() {
        let st = side.label_status.get(idx).copied().flatten();
        let col = st.map(DiffStatus::color).unwrap_or_else(|| match lbl.kind {
            LabelKind::Local => pal.label_local,
            LabelKind::Global => pal.label_global,
            LabelKind::Hierarchical => pal.label_hier,
        });
        paint_sch_label_flag_cached(painter, xf, lbl, col, flag_bg, true, galleys);
    }
}

// ---------------------------------------------------------------------------
// Internal Helpers
// ---------------------------------------------------------------------------

fn diff_pcb_zones(
    before: &[PcbZone],
    after: &[PcbZone],
    changed_bbox: &mut BBox,
    items: &mut Vec<DiffChangeItem>,
) -> usize {
    let mut matched_before = vec![false; before.len()];
    let mut modified_count = 0usize;

    for az in after {
        let match_idx = before.iter().enumerate().find_map(|(bi, bz)| {
            if matched_before[bi] {
                return None;
            }
            let same_uuid = !az.uuid.is_empty() && az.uuid == bz.uuid;
            let same_sig = az.layer == bz.layer
                && az.net_name == bz.net_name
                && az.keepout == bz.keepout
                && (az.bbox.center()[0] - bz.bbox.center()[0]).hypot(az.bbox.center()[1] - bz.bbox.center()[1])
                    < 1.0;
            (same_uuid || same_sig).then_some(bi)
        });
        if let Some(bi) = match_idx {
            matched_before[bi] = true;
            let bz = &before[bi];
            if zone_fingerprint(bz) != zone_fingerprint(az) {
                modified_count += 1;
                let mut bb = bz.bbox;
                bb.include_bbox(az.bbox);
                changed_bbox.include_bbox(bb);
                items.push(DiffChangeItem {
                    category: "Zone".to_owned(),
                    label: if az.net_name.is_empty() {
                        az.layer.clone()
                    } else {
                        format!("{} ({})", az.net_name, az.layer)
                    },
                    detail: "Copper pour geometry changed".to_owned(),
                    status: DiffStatus::Modified,
                    bbox: bb,
                });
            }
        } else {
            modified_count += 1;
            changed_bbox.include_bbox(az.bbox);
            items.push(DiffChangeItem {
                category: "Zone".to_owned(),
                label: if az.net_name.is_empty() {
                    az.layer.clone()
                } else {
                    format!("{} ({})", az.net_name, az.layer)
                },
                detail: "Added copper zone".to_owned(),
                status: DiffStatus::Added,
                bbox: az.bbox,
            });
        }
    }

    for (bi, bz) in before.iter().enumerate() {
        if !matched_before[bi] {
            modified_count += 1;
            changed_bbox.include_bbox(bz.bbox);
            items.push(DiffChangeItem {
                category: "Zone".to_owned(),
                label: if bz.net_name.is_empty() {
                    bz.layer.clone()
                } else {
                    format!("{} ({})", bz.net_name, bz.layer)
                },
                detail: "Removed copper zone".to_owned(),
                status: DiffStatus::Removed,
                bbox: bz.bbox,
            });
        }
    }

    modified_count
}

fn zone_fingerprint(z: &PcbZone) -> (&str, &str, bool, usize, usize, i64, i64, i64, i64) {
    let filled_verts: usize = z.filled_polys.iter().map(|(v, _)| v.len()).sum();
    (
        z.layer.as_str(),
        z.net_name.as_str(),
        z.keepout,
        z.outline.len(),
        filled_verts,
        geom::quantize_um(z.bbox.min[0]) / 10,
        geom::quantize_um(z.bbox.min[1]) / 10,
        geom::quantize_um(z.bbox.max[0]) / 10,
        geom::quantize_um(z.bbox.max[1]) / 10,
    )
}

#[inline]
fn paint_wire_pts(painter: &egui::Painter, xf: &ViewportXform, pts: &[[f64; 2]], stroke: Stroke) {
    if pts.len() == 2 {
        let a = xf.to_screen(pts[0]);
        let b = xf.to_screen(pts[1]);
        let pad = stroke.width * 0.5 + 1.0;
        if painter.clip_rect().intersects(screen_bbox_of_two(a, b).expand(pad)) {
            painter.line_segment([a, b], stroke);
        }
    } else if pts.len() > 2 {
        let spts: Vec<Pos2> = pts.iter().map(|p| xf.to_screen(*p)).collect();
        painter.add(Shape::line(spts, stroke));
    }
}

fn paint_zone_cached(
    painter: &egui::Painter,
    xf: &ViewportXform,
    zone: &PcbZone,
    poly_bboxes: &[[f32; 4]],
    vis_f32: [f32; 4],
    fill_color: Color32,
    outline_color: Color32,
) {
    if zone.keepout || zone.filled_polys.len() <= 1 {
        paint_zone_fill(painter, xf, zone, fill_color, outline_color);
        return;
    }
    for (pi, (verts, tris)) in zone.filled_polys.iter().enumerate() {
        if let Some(&pbb) = poly_bboxes.get(pi) {
            if !intersects_f32(pbb, vis_f32) {
                continue;
            }
        }
        paint_triangulated_mesh(painter, xf, verts, tris, fill_color);
    }
}

fn paint_pcb_track_unchecked(
    painter: &egui::Painter,
    xf: &ViewportXform,
    track: &PcbTrack,
    color: Color32,
    min_px: f32,
) {
    if track.pts.len() < 2 {
        return;
    }
    let w_px = xf.len_px(track.width).max(min_px);
    let stroke = Stroke::new(w_px, color);
    let clip = painter.clip_rect();
    if track.pts.len() == 2 {
        let a = xf.to_screen(track.pts[0]);
        let b = xf.to_screen(track.pts[1]);
        let seg_rect = screen_bbox_of_two(a, b).expand(w_px * 0.5 + 1.0);
        if !clip.intersects(seg_rect) {
            return;
        }
        painter.line_segment([a, b], stroke);
        if w_px >= 2.6 {
            let r = w_px * 0.5;
            let cap_clip = clip.expand(r + 1.0);
            if cap_clip.contains(a) {
                painter.circle_filled(a, r, color);
            }
            if cap_clip.contains(b) {
                painter.circle_filled(b, r, color);
            }
        }
    } else {
        let mut pts = Vec::with_capacity(track.pts.len());
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for p in &track.pts {
            let sp = xf.to_screen(*p);
            min_x = min_x.min(sp.x);
            min_y = min_y.min(sp.y);
            max_x = max_x.max(sp.x);
            max_y = max_y.max(sp.y);
            pts.push(sp);
        }
        let pad = w_px * 0.5 + 1.0;
        if max_x + pad < clip.min.x
            || min_x - pad > clip.max.x
            || max_y + pad < clip.min.y
            || min_y - pad > clip.max.y
        {
            return;
        }
        let cap_r = w_px * 0.5;
        let first = pts[0];
        let last = *pts.last().unwrap_or(&first);
        if w_px >= 2.6 {
            let cap_clip = clip.expand(cap_r + 1.0);
            if cap_clip.contains(first) {
                painter.circle_filled(first, cap_r, color);
            }
            if cap_clip.contains(last) {
                painter.circle_filled(last, cap_r, color);
            }
            if !track.is_arc && w_px >= 3.2 && pts.len() <= 32 {
                for pt in pts.iter().skip(1).take(pts.len().saturating_sub(2)) {
                    if cap_clip.contains(*pt) {
                        painter.circle_filled(*pt, cap_r, color);
                    }
                }
            }
        }
        painter.add(Shape::line(pts, stroke));
    }
}

fn paint_pcb_pad_cached(
    painter: &egui::Painter,
    xf: &ViewportXform,
    pad: &PcbPad,
    cached: &CachedPad,
    color: Color32,
    hole_bg: Color32,
) {
    if cached.world_poly.is_none() && cached.drill_poly.is_none() {
        paint_pcb_pad(painter, xf, pad, color, hole_bg, None);
        return;
    }

    let center_px = xf.to_screen(pad.at_board);
    let w_px = xf.len_px(pad.size[0]);
    let h_px = xf.len_px(pad.size[1]);
    let screen_r = w_px.max(h_px) * 0.5 + 2.0;
    if !painter.clip_rect().expand(screen_r).contains(center_px) {
        return;
    }

    if pad.kind != PadKind::NpThruHole {
        if w_px < 1.8 && h_px < 1.8 {
            let r = w_px.max(h_px).max(1.2) * 0.5;
            painter.circle_filled(center_px, r, color);
        } else if matches!(pad.shape, PadShape::Circle) {
            let r = (w_px.max(h_px) * 0.5).max(1.0);
            painter.circle_filled(center_px, r, color);
        } else if let Some(bb) = cached.axis_rect {
            let sr = xf.rect_to_screen(bb);
            painter.rect(sr, CornerRadius::ZERO, color, Stroke::NONE, StrokeKind::Middle);
        } else if let Some(wpoly) = &cached.world_poly {
            let mut poly: Vec<Pos2> = wpoly.iter().map(|p| xf.to_screen(*p)).collect();
            if xf.flip_x {
                poly.reverse();
            }
            painter.add(Shape::convex_polygon(poly, color, Stroke::NONE));
        }
    }

    if let Some([dx, dy]) = pad.drill {
        let dx_px = xf.len_px(dx);
        let dy_px = xf.len_px(dy);
        if dx_px.max(dy_px) >= 1.2 {
            if let Some(dpoly) = &cached.drill_poly {
                let mut poly: Vec<Pos2> = dpoly.iter().map(|p| xf.to_screen(*p)).collect();
                if xf.flip_x {
                    poly.reverse();
                }
                let rim = if pad.kind == PadKind::NpThruHole {
                    Stroke::new(1.1_f32, Color32::from_rgb(186, 200, 214))
                } else {
                    Stroke::NONE
                };
                painter.add(Shape::convex_polygon(poly, hole_bg, rim));
            } else {
                let r = (dx_px * 0.5).max(0.8);
                painter.circle_filled(center_px, r, hole_bg);
                if pad.kind == PadKind::NpThruHole {
                    painter.circle_stroke(
                        center_px,
                        r,
                        Stroke::new(1.1_f32, Color32::from_rgb(186, 200, 214)),
                    );
                }
            }
        }
    }
}

fn paint_pcb_graphic_cached(
    painter: &egui::Painter,
    xf: &ViewportXform,
    g: &PcbGraphic,
    filled_tris: &[[u32; 3]],
    color: Color32,
    min_stroke_px: f32,
) {
    let clip = painter.clip_rect();
    match g {
        PcbGraphic::Line { a, b, width, .. } => {
            let sa = xf.to_screen(*a);
            let sb = xf.to_screen(*b);
            let w_px = xf.len_px(*width).max(min_stroke_px);
            if !clip.intersects(screen_bbox_of_two(sa, sb).expand(w_px * 0.5 + 1.0)) {
                return;
            }
            painter.line_segment([sa, sb], Stroke::new(w_px, color));
        }
        PcbGraphic::Rect {
            min,
            max,
            width,
            fill,
            ..
        } => {
            let mut bb = BBox::empty();
            bb.include(*min);
            bb.include(*max);
            let r = xf.rect_to_screen(bb);
            let w_px = xf.len_px(*width).max(min_stroke_px);
            if !clip.intersects(r.expand(w_px * 0.5 + 1.0)) {
                return;
            }
            if *fill {
                painter.rect_filled(r, CornerRadius::ZERO, with_alpha(color, color.a() / 3));
            }
            painter.rect_stroke(
                r,
                CornerRadius::ZERO,
                Stroke::new(w_px, color),
                StrokeKind::Middle,
            );
        }
        PcbGraphic::Circle {
            center,
            radius,
            width,
            fill,
            ..
        } => {
            let c = xf.to_screen(*center);
            let r = xf.len_px(*radius).max(0.75);
            let w_px = xf.len_px(*width).max(min_stroke_px);
            if !clip.expand(r + w_px * 0.5 + 1.0).contains(c) {
                return;
            }
            if *fill {
                painter.circle_filled(c, r, with_alpha(color, color.a() / 3));
            }
            painter.circle_stroke(c, r, Stroke::new(w_px, color));
        }
        PcbGraphic::Poly {
            pts, width, fill, ..
        } => {
            if pts.len() < 2 {
                return;
            }
            let w_px = xf.len_px(*width).max(min_stroke_px);
            if *fill && pts.len() >= 3 && !filled_tris.is_empty() {
                paint_triangulated_mesh(
                    painter,
                    xf,
                    pts,
                    filled_tris,
                    with_alpha(color, color.a() / 3),
                );
            }
            if pts.len() == 2 {
                let sa = xf.to_screen(pts[0]);
                let sb = xf.to_screen(pts[1]);
                if clip.intersects(screen_bbox_of_two(sa, sb).expand(w_px * 0.5 + 1.0)) {
                    painter.line_segment([sa, sb], Stroke::new(w_px, color));
                }
            } else {
                let spts: Vec<Pos2> = pts.iter().map(|p| xf.to_screen(*p)).collect();
                painter.add(Shape::line(spts, Stroke::new(w_px, color)));
            }
        }
    }
}

fn paint_sch_prim_cached(
    painter: &egui::Painter,
    xf: &ViewportXform,
    prim: &SchPrim,
    filled_tris: &[[u32; 3]],
    stroke_color: Color32,
    fill_color: Color32,
    min_stroke_px: f32,
) {
    let clip = painter.clip_rect();
    match prim {
        SchPrim::Rect {
            min,
            max,
            width,
            fill,
        } => {
            let mut bb = BBox::empty();
            bb.include(*min);
            bb.include(*max);
            let r = xf.rect_to_screen(bb);
            let w_px = xf.len_px((*width).max(0.18)).max(min_stroke_px);
            if !clip.intersects(r.expand(w_px * 0.5 + 1.0)) {
                return;
            }
            if *fill {
                painter.rect_filled(r, CornerRadius::ZERO, fill_color);
            }
            painter.rect_stroke(
                r,
                CornerRadius::ZERO,
                Stroke::new(w_px, stroke_color),
                StrokeKind::Middle,
            );
        }
        SchPrim::Circle {
            center,
            radius,
            width,
            fill,
        } => {
            let c = xf.to_screen(*center);
            let r = xf.len_px(*radius).max(0.8);
            let w_px = xf.len_px((*width).max(0.18)).max(min_stroke_px);
            if !clip.expand(r + w_px * 0.5 + 1.0).contains(c) {
                return;
            }
            if *fill {
                painter.circle_filled(c, r, fill_color);
            }
            painter.circle_stroke(c, r, Stroke::new(w_px, stroke_color));
        }
        SchPrim::Polyline { pts, width, fill } => {
            if pts.len() < 2 {
                return;
            }
            let w_px = xf.len_px((*width).max(0.18)).max(min_stroke_px);
            if *fill && pts.len() >= 3 && !filled_tris.is_empty() {
                paint_triangulated_mesh(painter, xf, pts, filled_tris, fill_color);
            }
            if pts.len() == 2 {
                let sa = xf.to_screen(pts[0]);
                let sb = xf.to_screen(pts[1]);
                if clip.intersects(screen_bbox_of_two(sa, sb).expand(w_px * 0.5 + 1.0)) {
                    painter.line_segment([sa, sb], Stroke::new(w_px, stroke_color));
                }
            } else {
                let spts: Vec<Pos2> = pts.iter().map(|p| xf.to_screen(*p)).collect();
                painter.add(Shape::line(spts, Stroke::new(w_px, stroke_color)));
            }
        }
    }
}

fn paint_sch_label_flag_cached(
    painter: &egui::Painter,
    xf: &ViewportXform,
    label: &SchLabel,
    color: Color32,
    bg_fill: Color32,
    draw_text: bool,
    galleys: &mut DiffGalleyCache,
) {
    if !draw_text || xf.scale < 1.35 {
        paint_sch_label_flag(painter, xf, label, color, bg_fill, false);
        return;
    }

    let pos = xf.to_screen(label.at);
    let clip = painter.clip_rect();
    if !clip.expand(260.0).contains(pos) {
        return;
    }

    let font_px = xf.len_px(2.0).clamp(7.5, 14.0);
    let pad_h = xf.len_px(0.85).clamp(2.5, 9.0);
    let tip_len = xf.len_px(0.95).clamp(2.5, 9.5);

    match label.kind {
        LabelKind::Local => {
            let dot_r = xf.len_px(0.28).clamp(1.2, 3.0);
            if clip.expand(dot_r + 1.0).contains(pos) {
                painter.circle_filled(pos, dot_r, color);
            }
            let galley = galleys.layout_no_wrap(painter, &label.text, true, font_px);
            let anchor = Pos2::new(pos.x + 3.0, pos.y - galley.size().y - 1.5);
            if clip.intersects(Rect::from_min_size(anchor, galley.size())) {
                painter.galley(anchor, galley, color);
            }
        }
        LabelKind::Global | LabelKind::Hierarchical => {
            let (sin, cos) = label.angle_deg.to_radians().sin_cos();
            let dir_x = cos as f32;
            let dir_y = -(sin as f32);
            let perp_x = -dir_y;
            let perp_y = dir_x;

            let text_galley = galleys.layout_no_wrap(painter, &label.text, true, font_px);
            let body_w = text_galley.size().x + 8.0;
            let hh = (text_galley.size().y * 0.5 + 2.0).max(pad_h);

            let pt = |u: f32, v: f32| -> Pos2 {
                Pos2::new(
                    pos.x + dir_x * u + perp_x * v,
                    pos.y + dir_y * u + perp_y * v,
                )
            };

            let poly = match label.shape.as_str() {
                "output" => vec![
                    pt(0.0, -hh),
                    pt(body_w, -hh),
                    pt(body_w + tip_len, 0.0),
                    pt(body_w, hh),
                    pt(0.0, hh),
                ],
                "bidirectional" | "tri_state" => vec![
                    pt(0.0, 0.0),
                    pt(tip_len, -hh),
                    pt(tip_len + body_w, -hh),
                    pt(tip_len * 2.0 + body_w, 0.0),
                    pt(tip_len + body_w, hh),
                    pt(tip_len, hh),
                ],
                _ => vec![
                    pt(0.0, 0.0),
                    pt(tip_len, -hh),
                    pt(tip_len + body_w, -hh),
                    pt(tip_len + body_w, hh),
                    pt(tip_len, hh),
                ],
            };
            painter.add(Shape::convex_polygon(
                poly,
                bg_fill,
                Stroke::new(1.1_f32, color),
            ));
            let text_center = pt(tip_len + body_w * 0.5, 0.0);
            let top_left = Pos2::new(
                text_center.x - text_galley.size().x * 0.5,
                text_center.y - text_galley.size().y * 0.5,
            );
            painter.galley(top_left, text_galley, color);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_diff_footprint_cached(
    painter: &egui::Painter,
    xf: &ViewportXform,
    fp: &PcbFootprint,
    cfp: &CachedFootprint,
    color: Color32,
    dashed_halo: bool,
    vis_f32: [f32; 4],
    galleys: &mut DiffGalleyCache,
) {
    if !intersects_f32(cfp.cull_bbox, vis_f32) {
        return;
    }
    for cpad in &cfp.pads {
        if !intersects_f32(cpad.cull_bbox, vis_f32) {
            continue;
        }
        paint_pcb_pad_cached(
            painter,
            xf,
            &fp.pads[cpad.pad_idx],
            cpad,
            color,
            palette::PCB_BG,
        );
    }
    let bb = footprint_bbox(fp);
    if bb.valid {
        let sr = xf.rect_to_screen(bb).expand(2.0);
        let clip = painter.clip_rect();
        if clip.intersects(sr.expand(2.0)) {
            painter.rect_filled(
                sr,
                CornerRadius::same(2),
                with_alpha(color, if dashed_halo { 20 } else { 32 }),
            );
            painter.rect_stroke(
                sr,
                CornerRadius::same(2),
                Stroke::new(if dashed_halo { 1.1_f32 } else { 1.6_f32 }, color),
                StrokeKind::Outside,
            );
        }
        let text_px = xf.len_px(1.1).min(13.0);
        if text_px >= 6.0 && !fp.reference.is_empty() {
            let approx_top = sr.top() - text_px - 3.0;
            if sr.top() >= clip.min.y - 2.0
                && approx_top <= clip.max.y
                && sr.center().x >= clip.min.x - 180.0
                && sr.center().x <= clip.max.x + 180.0
            {
                let g = galleys.layout_no_wrap(painter, &fp.reference, true, text_px);
                let pos = Pos2::new(sr.center().x - g.size().x * 0.5, sr.top() - g.size().y - 1.5);
                if clip.intersects(Rect::from_min_size(pos, g.size())) {
                    painter.galley(pos, g, color);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_diff_symbol_cached(
    painter: &egui::Painter,
    xf: &ViewportXform,
    sym: &SchSymbol,
    csym: &CachedSchSymbol,
    stroke: Color32,
    fill: Color32,
    pin_col: Color32,
    halo: bool,
    vis_f32: [f32; 4],
    galleys: &mut DiffGalleyCache,
) {
    let min_w = if halo { 1.5_f32 } else { 1.0_f32 };
    for (prim, cprim) in sym.prims.iter().zip(csym.prims.iter()) {
        if !intersects_f32(cprim.cull_bbox, vis_f32) {
            continue;
        }
        paint_sch_prim_cached(painter, xf, prim, &cprim.filled_tris, stroke, fill, min_w);
    }
    let clip = painter.clip_rect();
    let pin_stroke = Stroke::new(min_w, pin_col);
    let pin_pad = min_w * 0.5 + 1.0;
    for pin in &sym.pins {
        if pin.hidden {
            continue;
        }
        let sa = xf.to_screen(pin.tip);
        let sb = xf.to_screen(pin.body);
        if clip.intersects(screen_bbox_of_two(sa, sb).expand(pin_pad)) {
            painter.line_segment([sa, sb], pin_stroke);
        }
    }
    if halo && sym.bbox.valid {
        let sr = xf.rect_to_screen(sym.bbox).expand(3.0);
        if clip.intersects(sr.expand(2.0)) {
            painter.rect_stroke(
                sr,
                CornerRadius::same(3),
                Stroke::new(1.5_f32, stroke),
                StrokeKind::Outside,
            );
        }
        let ref_px = xf.len_px(1.25).clamp(5.5, 13.0);
        if !sym.reference.is_empty() && !sym.reference.starts_with('#') {
            let approx_top = sr.top() - ref_px - 4.0;
            if sr.top() >= clip.min.y - 2.0
                && approx_top <= clip.max.y
                && sr.center().x >= clip.min.x - 180.0
                && sr.center().x <= clip.max.x + 180.0
            {
                let g = galleys.layout_no_wrap(painter, &sym.reference, true, ref_px);
                let pos = Pos2::new(sr.center().x - g.size().x * 0.5, sr.top() - g.size().y - 2.0);
                if clip.intersects(Rect::from_min_size(pos, g.size())) {
                    painter.galley(pos, g, stroke);
                }
            }
        }
    }
}

fn paint_move_arrow(
    painter: &egui::Painter,
    xf: &ViewportXform,
    from: [f64; 2],
    to: [f64; 2],
    label: &str,
    color: Color32,
    galleys: &mut DiffGalleyCache,
) {
    let a = xf.to_screen(from);
    let b = xf.to_screen(to);
    let delta = b - a;
    let len = delta.length();
    if len < 3.0 {
        return;
    }
    let clip = painter.clip_rect();
    let seg_bb = screen_bbox_of_two(a, b);
    if !clip.intersects(seg_bb.expand(140.0)) {
        return;
    }
    if clip.intersects(seg_bb.expand(12.0)) {
        let dir = delta / len;
        let perp = Vec2::new(-dir.y, dir.x);
        if clip.expand(4.0).contains(a) {
            painter.circle_filled(a, 2.8, with_alpha(color, 180));
        }
        painter.line_segment([a, b], Stroke::new(1.8_f32, color));

        let head = len.min(9.0).max(5.0);
        if clip.expand(head + 2.0).contains(b) {
            let tip_back = b - dir * head;
            let left = tip_back + perp * (head * 0.45);
            let right = tip_back - perp * (head * 0.45);
            painter.add(Shape::convex_polygon(vec![b, left, right], color, Stroke::NONE));
        }
    }

    if len >= 22.0 && !label.is_empty() {
        let mid = Pos2::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
        if clip.expand(140.0).contains(mid) {
            let g = galleys.layout_no_wrap(painter, label, true, 9.5_f32);
            let pos = Pos2::new(mid.x + 3.0, mid.y - g.size().y - 2.0);
            if clip.intersects(Rect::from_min_size(pos, g.size())) {
                painter.galley(pos, g, color);
            }
        }
    }
}

fn paint_thumb_box(
    painter: &egui::Painter,
    xf: &ViewportXform,
    bb: BBox,
    color: Color32,
    stroke_w: f32,
) {
    if !bb.valid {
        return;
    }
    let sr = xf.rect_to_screen(bb);
    if sr.width() < 2.5 && sr.height() < 2.5 {
        painter.circle_filled(sr.center(), stroke_w.max(1.8), color);
    } else {
        painter.rect_filled(sr, CornerRadius::same(1), with_alpha(color, 64));
        painter.rect_stroke(
            sr,
            CornerRadius::same(1),
            Stroke::new(stroke_w, color),
            StrokeKind::Outside,
        );
    }
}

fn paint_changed_bbox_ring(
    painter: &egui::Painter,
    xf: &ViewportXform,
    changed_bbox: BBox,
    stroke_w: f32,
) {
    if !changed_bbox.valid {
        return;
    }
    let sr = xf.rect_to_screen(changed_bbox).expand(2.5);
    painter.rect_stroke(
        sr,
        CornerRadius::same(3),
        Stroke::new(stroke_w.max(1.0), with_alpha(palette::DIFF_MODIFIED, 185)),
        StrokeKind::Outside,
    );
}

fn paint_side_pill_galley(
    painter: &egui::Painter,
    min: Pos2,
    g: Arc<egui::Galley>,
    accent: Color32,
    on_dark: bool,
    p: theme::Palette,
) {
    let pill_bg = if on_dark {
        Color32::from_rgba_unmultiplied(18, 25, 31, 224)
    } else {
        Color32::from_rgba_unmultiplied(252, 250, 244, 232)
    };
    let ink = p.ink_on(accent, pill_bg);
    let r = Rect::from_min_size(min, Vec2::new(g.size().x + 12.0, 18.0));
    painter.rect(
        r,
        CornerRadius::same(9),
        pill_bg,
        Stroke::new(0.85_f32, with_alpha(ink, 170)),
        StrokeKind::Inside,
    );
    painter.galley(
        Pos2::new(r.left() + 6.0, r.center().y - g.size().y * 0.5),
        g,
        ink,
    );
}

fn paint_side_pill(
    painter: &egui::Painter,
    min: Pos2,
    text: &str,
    accent: Color32,
    on_dark: bool,
    p: theme::Palette,
    galleys: &mut DiffGalleyCache,
) {
    let g = galleys.layout_no_wrap_mono_bold(painter, text, 9.5_f32);
    paint_side_pill_galley(painter, min, g, accent, on_dark, p);
}

fn paint_side_pill_right(
    painter: &egui::Painter,
    right_top: Pos2,
    text: &str,
    accent: Color32,
    on_dark: bool,
    p: theme::Palette,
    galleys: &mut DiffGalleyCache,
) {
    let g = galleys.layout_no_wrap_mono_bold(painter, text, 9.5_f32);
    let w = g.size().x + 12.0;
    paint_side_pill_galley(
        painter,
        Pos2::new(right_top.x - w, right_top.y),
        g,
        accent,
        on_dark,
        p,
    );
}

fn diff_hud_btn(ui: &mut Ui, label: &str, color: Color32, active: bool) -> egui::Response {
    let rt = if active {
        design::semibold(label, 11.0_f32).color(color)
    } else {
        design::medium(label, 11.0_f32).color(color)
    };
    ui.add(
        egui::Button::new(rt)
            .fill(if active {
                scale_alpha(color, 0.16)
            } else {
                Color32::TRANSPARENT
            })
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(4))
            .min_size(Vec2::new(18.0, 20.0)),
    )
}

fn footprint_bbox(fp: &PcbFootprint) -> BBox {
    if fp.bbox.valid {
        fp.bbox
    } else {
        BBox {
            min: [fp.at[0] - 0.8, fp.at[1] - 0.8],
            max: [fp.at[0] + 0.8, fp.at[1] + 0.8],
            valid: true,
        }
    }
}

fn symbol_bbox(sym: &SchSymbol) -> BBox {
    if sym.bbox.valid {
        sym.bbox
    } else {
        BBox {
            min: [sym.at[0] - 2.0, sym.at[1] - 2.0],
            max: [sym.at[0] + 2.0, sym.at[1] + 2.0],
            valid: true,
        }
    }
}

fn footprint_label(fp: &PcbFootprint) -> String {
    if !fp.reference.is_empty() {
        fp.reference.clone()
    } else if !fp.lib_id.is_empty() {
        fp.lib_id.clone()
    } else {
        "Footprint".to_owned()
    }
}

fn symbol_label(sym: &SchSymbol) -> String {
    if !sym.reference.is_empty() && !sym.reference.starts_with('#') {
        sym.reference.clone()
    } else if !sym.value.is_empty() {
        sym.value.clone()
    } else {
        sym.lib_id.clone()
    }
}

fn pad_layer_color(pad: &super::model::PcbPad, fp_layer: &str) -> Color32 {
    match pad.kind {
        PadKind::ThruHole => Color32::from_rgb(228, 194, 102),
        PadKind::NpThruHole => Color32::from_rgb(168, 184, 198),
        PadKind::Smd | PadKind::Connect => {
            let cu = pad
                .layers
                .iter()
                .find(|l| l.ends_with(".Cu"))
                .map(String::as_str)
                .unwrap_or(fp_layer);
            palette::pcb_layer_style(cu).color
        }
    }
}

fn is_edge_graphic(g: &PcbGraphic) -> bool {
    graphic_layer(g) == "Edge.Cuts"
}

fn is_silk_graphic(g: &PcbGraphic) -> bool {
    graphic_layer(g).contains("Silk")
}

fn dist2(a: [f64; 2], b: [f64; 2]) -> f64 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    dx * dx + dy * dy
}

fn angle_diff_deg(a: f64, b: f64) -> f64 {
    ((b - a + 540.0).rem_euclid(360.0) - 180.0).abs()
}

fn plural<'a>(n: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if n == 1 {
        singular
    } else {
        plural
    }
}
