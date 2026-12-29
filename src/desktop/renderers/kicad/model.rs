//! Intermediate representation (IR) for KiCad schematics, PCBs, footprints,
//! and symbol libraries, plus a uniform-grid spatial index for hit-testing.

use std::collections::{BTreeMap, HashSet};

use super::geom::BBox;

#[derive(Clone, Debug)]
pub enum KicadDoc {
    Schematic(SchematicDoc),
    Pcb(PcbDoc),
    Footprint(PcbDoc),
    SymbolLib(SchematicDoc),
}

impl KicadDoc {
    pub fn bounds(&self) -> BBox {
        match self {
            Self::Schematic(doc) | Self::SymbolLib(doc) => doc.bounds,
            Self::Pcb(doc) | Self::Footprint(doc) => doc.bounds,
        }
    }

    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Schematic(_) => "KiCad Schematic",
            Self::Pcb(_) => "KiCad PCB",
            Self::Footprint(_) => "KiCad Footprint",
            Self::SymbolLib(_) => "KiCad Symbol Library",
        }
    }

    pub fn summary_counts(&self) -> Vec<(String, String)> {
        match self {
            Self::Schematic(doc) => {
                let mut counts = vec![
                    ("Symbols".to_owned(), doc.symbols.len().to_string()),
                    ("Wires".to_owned(), doc.wires.len().to_string()),
                    ("Labels".to_owned(), doc.labels.len().to_string()),
                ];
                if !doc.net_names.is_empty() {
                    counts.push(("Nets".to_owned(), doc.net_names.len().to_string()));
                }
                if !doc.sheets.is_empty() {
                    counts.push(("Sheets".to_owned(), doc.sheets.len().to_string()));
                }
                counts
            }
            Self::SymbolLib(doc) => {
                let total_pins: usize = doc.symbols.iter().map(|s| s.pins.len()).sum();
                vec![
                    ("Symbols".to_owned(), doc.symbols.len().to_string()),
                    ("Pins".to_owned(), total_pins.to_string()),
                ]
            }
            Self::Pcb(doc) => {
                let mut counts = vec![
                    ("Footprints".to_owned(), doc.footprints.len().to_string()),
                    ("Tracks".to_owned(), doc.tracks.len().to_string()),
                    ("Vias".to_owned(), doc.vias.len().to_string()),
                ];
                if !doc.zones.is_empty() {
                    counts.push(("Zones".to_owned(), doc.zones.len().to_string()));
                }
                if !doc.nets.is_empty() {
                    counts.push(("Nets".to_owned(), doc.nets.len().to_string()));
                }
                counts.push(("Layers".to_owned(), doc.layers.len().to_string()));
                counts
            }
            Self::Footprint(doc) => {
                let total_pads: usize = doc.footprints.iter().map(|f| f.pads.len()).sum();
                let total_graphics: usize = doc.graphics.len()
                    + doc
                        .footprints
                        .iter()
                        .map(|f| f.graphics.len())
                        .sum::<usize>();
                let mut counts = vec![
                    ("Pads".to_owned(), total_pads.to_string()),
                    ("Graphics".to_owned(), total_graphics.to_string()),
                ];
                if doc.bounds.valid {
                    counts.push((
                        "Size".to_owned(),
                        format!("{:.2} x {:.2} mm", doc.bounds.width(), doc.bounds.height()),
                    ));
                }
                counts
            }
        }
    }

    pub fn parse_warning_summary(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        match self {
            Self::Schematic(doc) | Self::SymbolLib(doc) => {
                if doc.depth_capped {
                    parts.push("S-expression nesting exceeded depth limit (512); trailing content omitted".to_owned());
                }
                if doc.had_unclosed_lists {
                    parts.push("Unclosed S-expression lists at EOF — file may be incomplete".to_owned());
                }
            }
            Self::Pcb(doc) | Self::Footprint(doc) => {
                if doc.depth_capped {
                    parts.push("S-expression nesting exceeded depth limit (512); trailing content omitted".to_owned());
                }
                if doc.had_unclosed_lists {
                    parts.push("Unclosed S-expression lists at EOF — file may be incomplete".to_owned());
                }
                if doc.omitted_zone_polys > 0 {
                    let noun = if doc.omitted_zone_polys == 1 {
                        "polygon"
                    } else {
                        "polygons"
                    };
                    parts.push(format!(
                        "{} filled copper zone {noun} omitted (2,000-polygon render cap)",
                        doc.omitted_zone_polys
                    ));
                }
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" · "))
        }
    }
}

// ---------------------------------------------------------------------------
// Schematic IR
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum SchPrim {
    Polyline {
        pts: Vec<[f64; 2]>,
        width: f64,
        fill: bool,
    },
    Rect {
        min: [f64; 2],
        max: [f64; 2],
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

#[derive(Clone, Debug)]
pub struct SchPin {
    pub number: String,
    pub name: String,
    pub elec_type: String,
    pub tip: [f64; 2],
    pub body: [f64; 2],
    pub hidden: bool,
    pub net_id: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct SchSymbol {
    pub uuid: String,
    pub reference: String,
    pub value: String,
    pub lib_id: String,
    pub footprint: String,
    pub at: [f64; 2],
    pub angle_deg: f64,
    pub mirror_x: bool,
    pub mirror_y: bool,
    pub unit: u32,
    pub dnp: bool,
    pub prims: Vec<SchPrim>,
    pub pins: Vec<SchPin>,
    pub bbox: BBox,
}

#[derive(Clone, Debug)]
pub struct SchWire {
    pub pts: Vec<[f64; 2]>,
    pub is_bus: bool,
    pub width: f64,
    pub net_id: Option<u32>,
    pub bbox: BBox,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LabelKind {
    Local,
    Global,
    Hierarchical,
}

#[derive(Clone, Debug)]
pub struct SchLabel {
    pub kind: LabelKind,
    pub text: String,
    pub at: [f64; 2],
    pub angle_deg: f64,
    pub shape: String,
    pub net_id: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
pub struct SchJunction {
    pub at: [f64; 2],
    pub net_id: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
pub struct SchNoConnect {
    pub at: [f64; 2],
}

#[derive(Clone, Debug)]
pub struct SchSheet {
    pub name: String,
    pub file: String,
    pub at: [f64; 2],
    pub size: [f64; 2],
    pub pins: Vec<(String, [f64; 2])>,
}

#[derive(Clone, Debug)]
pub struct SchText {
    pub text: String,
    pub at: [f64; 2],
    pub size: f64,
}

#[derive(Clone, Debug, Default)]
pub struct SchematicDoc {
    pub title: String,
    pub paper_size: Option<[f64; 2]>,
    pub symbols: Vec<SchSymbol>,
    pub wires: Vec<SchWire>,
    pub junctions: Vec<SchJunction>,
    pub no_connects: Vec<SchNoConnect>,
    pub labels: Vec<SchLabel>,
    pub sheets: Vec<SchSheet>,
    pub texts: Vec<SchText>,
    pub net_names: Vec<String>,
    pub bounds: BBox,
    pub had_unclosed_lists: bool,
    pub depth_capped: bool,
}

// ---------------------------------------------------------------------------
// PCB IR
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct PcbLayerInfo {
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PadShape {
    Circle,
    Rect,
    Oval,
    RoundRect(f64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PadKind {
    Smd,
    ThruHole,
    NpThruHole,
    Connect,
}

#[derive(Clone, Debug)]
pub struct PcbPad {
    pub number: String,
    pub kind: PadKind,
    pub shape: PadShape,
    pub at_board: [f64; 2],
    pub abs_angle_deg: f64,
    pub size: [f64; 2],
    pub drill: Option<[f64; 2]>,
    pub layers: Vec<String>,
    pub net_id: i32,
    pub net_name: String,
}

#[derive(Clone, Debug)]
pub enum PcbGraphic {
    Line {
        a: [f64; 2],
        b: [f64; 2],
        width: f64,
        layer: String,
    },
    Rect {
        min: [f64; 2],
        max: [f64; 2],
        width: f64,
        layer: String,
        fill: bool,
    },
    Circle {
        center: [f64; 2],
        radius: f64,
        width: f64,
        layer: String,
        fill: bool,
    },
    Poly {
        pts: Vec<[f64; 2]>,
        width: f64,
        layer: String,
        fill: bool,
    },
}

#[derive(Clone, Debug)]
pub struct PcbFootprint {
    pub uuid: String,
    pub reference: String,
    pub value: String,
    pub lib_id: String,
    pub layer: String,
    pub at: [f64; 2],
    pub angle_deg: f64,
    pub dnp: bool,
    pub pads: Vec<PcbPad>,
    pub graphics: Vec<PcbGraphic>,
    pub bbox: BBox,
}

#[derive(Clone, Debug)]
pub struct PcbTrack {
    pub pts: Vec<[f64; 2]>,
    pub width: f64,
    pub layer: String,
    pub net_id: i32,
    pub is_arc: bool,
    pub bbox: BBox,
}

#[derive(Clone, Debug)]
pub struct PcbVia {
    pub at: [f64; 2],
    pub size: f64,
    pub drill: f64,
    pub layers: (String, String),
    pub net_id: i32,
}

pub type TriangulatedPoly = (Vec<[f64; 2]>, Vec<[u32; 3]>);

#[derive(Clone, Debug)]
pub struct PcbZone {
    pub uuid: String,
    pub net_id: i32,
    pub net_name: String,
    pub layer: String,
    pub keepout: bool,
    pub outline: Vec<[f64; 2]>,
    pub filled_polys: Vec<TriangulatedPoly>,
    pub bbox: BBox,
}

#[derive(Clone, Debug, Default)]
pub struct PcbDoc {
    pub layers: Vec<PcbLayerInfo>,
    pub nets: BTreeMap<i32, String>,
    pub footprints: Vec<PcbFootprint>,
    pub tracks: Vec<PcbTrack>,
    pub vias: Vec<PcbVia>,
    pub zones: Vec<PcbZone>,
    pub graphics: Vec<PcbGraphic>,
    pub edge_cuts_bbox: BBox,
    pub bounds: BBox,
    pub had_unclosed_lists: bool,
    pub depth_capped: bool,
    pub omitted_zone_polys: usize,
}

// ---------------------------------------------------------------------------
// Spatial Grid Index
// ---------------------------------------------------------------------------

const MAX_GRID_DIM: usize = 64;
const MAX_CELLS_PER_ITEM: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HitId {
    SchSymbol(usize),
    SchWire(usize),
    SchLabel(usize),
    SchSheet(usize),
    PcbFootprint(usize),
    PcbPad(usize, usize),
    PcbTrack(usize),
    PcbVia(usize),
    PcbZone(usize),
}

#[derive(Clone, Debug, Default)]
pub struct SpatialGrid {
    bounds: BBox,
    cols: usize,
    rows: usize,
    cell_w: f64,
    cell_h: f64,
    cells: Vec<Vec<(HitId, BBox)>>,
    overflow: Vec<(HitId, BBox)>,
}

impl SpatialGrid {
    pub fn build(bounds: BBox, items: impl Iterator<Item = (HitId, BBox)>) -> Self {
        if !bounds.valid {
            let overflow: Vec<(HitId, BBox)> = items.filter(|(_, b)| b.valid).collect();
            return Self {
                bounds: BBox::empty(),
                cols: 0,
                rows: 0,
                cell_w: 1.0,
                cell_h: 1.0,
                cells: Vec::new(),
                overflow,
            };
        }

        let w = bounds.width().max(1e-3);
        let h = bounds.height().max(1e-3);
        let cell_size = (w.max(h) / MAX_GRID_DIM as f64).max(1e-3);
        let cols = ((w / cell_size).ceil() as usize).clamp(1, MAX_GRID_DIM);
        let rows = ((h / cell_size).ceil() as usize).clamp(1, MAX_GRID_DIM);
        let cell_w = w / cols as f64;
        let cell_h = h / rows as f64;

        let mut grid = Self {
            bounds,
            cols,
            rows,
            cell_w,
            cell_h,
            cells: vec![Vec::new(); cols * rows],
            overflow: Vec::new(),
        };

        for (id, bbox) in items {
            if !bbox.valid {
                continue;
            }
            let (cx0, cx1, cy0, cy1) = grid.cell_range(bbox);
            let span = (cx1 - cx0 + 1) * (cy1 - cy0 + 1);
            if span > MAX_CELLS_PER_ITEM {
                grid.overflow.push((id, bbox));
            } else {
                for cy in cy0..=cy1 {
                    let row_off = cy * grid.cols;
                    for cx in cx0..=cx1 {
                        grid.cells[row_off + cx].push((id, bbox));
                    }
                }
            }
        }

        grid
    }

    pub fn query_point(&self, pt: [f64; 2], radius: f64) -> Vec<HitId> {
        if !pt[0].is_finite() || !pt[1].is_finite() {
            return Vec::new();
        }
        let r = if radius.is_finite() {
            radius.max(0.0)
        } else {
            0.0
        };
        let query = BBox {
            min: [pt[0] - r, pt[1] - r],
            max: [pt[0] + r, pt[1] + r],
            valid: true,
        };

        let mut results = Vec::new();
        let mut seen = HashSet::new();

        for &(id, bbox) in &self.overflow {
            if bbox.intersects(query) && seen.insert(id) {
                results.push(id);
            }
        }

        if self.cols == 0 || self.rows == 0 || self.cells.is_empty() {
            return results;
        }

        let (cx0, cx1, cy0, cy1) = self.cell_range(query);
        for cy in cy0..=cy1 {
            let row_off = cy * self.cols;
            for cx in cx0..=cx1 {
                for &(id, bbox) in &self.cells[row_off + cx] {
                    if bbox.intersects(query) && seen.insert(id) {
                        results.push(id);
                    }
                }
            }
        }

        results
    }

    fn cell_range(&self, bbox: BBox) -> (usize, usize, usize, usize) {
        let max_c = self.cols.saturating_sub(1) as isize;
        let max_r = self.rows.saturating_sub(1) as isize;
        let cx0 = (((bbox.min[0] - self.bounds.min[0]) / self.cell_w).floor() as isize)
            .clamp(0, max_c) as usize;
        let cx1 = (((bbox.max[0] - self.bounds.min[0]) / self.cell_w).floor() as isize)
            .clamp(0, max_c) as usize;
        let cy0 = (((bbox.min[1] - self.bounds.min[1]) / self.cell_h).floor() as isize)
            .clamp(0, max_r) as usize;
        let cy1 = (((bbox.max[1] - self.bounds.min[1]) / self.cell_h).floor() as isize)
            .clamp(0, max_r) as usize;
        (cx0, cx1, cy0, cy1)
    }
}
