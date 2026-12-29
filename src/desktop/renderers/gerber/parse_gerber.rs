//! Pure-Rust RS-274X Gerber parser and arc tessellator.

use std::collections::HashMap;
use std::f64::consts::{PI, TAU};

use super::super::kicad::geom::{triangulate_polygon, BBox};
use super::model::{
    detect_layer_role, Aperture, CamDoc, CamKind, GerberPrim, Polarity, Units, MAX_PRIMITIVES,
    MAX_REGION_VERTS, MAX_TOTAL_POINTS,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ZeroOmission {
    Leading,
    Trailing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CoordMode {
    Absolute,
    Incremental,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InterpMode {
    Linear,
    ArcCw,
    ArcCcw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuadrantMode {
    Single,
    Multi,
}

struct GerberParserState {
    zero_omission: ZeroOmission,
    coord_mode: CoordMode,
    x_int: u8,
    x_dec: u8,
    y_int: u8,
    y_dec: u8,
    fs_explicit: bool,
    units: Units,
    polarity: Polarity,
    interp: InterpMode,
    quadrant: QuadrantMode,
    apertures: HashMap<u32, Aperture>,
    current_aperture: Option<u32>,
    cur_x: f64,
    cur_y: f64,
    modal_d_op: u32,
    in_region: bool,
    region_has_start: bool,
    region_contour: Vec<[f64; 2]>,
    file_function: Option<String>,
    recognized: bool,
    draw_count: usize,
    flash_count: usize,
    region_count: usize,
    total_points: usize,
    capped: bool,
    prims: Vec<GerberPrim>,
    bounds: BBox,
}

impl GerberParserState {
    fn new(read_truncated: bool) -> Self {
        Self {
            zero_omission: ZeroOmission::Leading,
            coord_mode: CoordMode::Absolute,
            x_int: 4,
            x_dec: 6,
            y_int: 4,
            y_dec: 6,
            fs_explicit: false,
            units: Units::Millimeters,
            polarity: Polarity::Dark,
            interp: InterpMode::Linear,
            quadrant: QuadrantMode::Multi,
            apertures: HashMap::new(),
            current_aperture: None,
            cur_x: 0.0,
            cur_y: 0.0,
            modal_d_op: 2,
            in_region: false,
            region_has_start: false,
            region_contour: Vec::new(),
            file_function: None,
            recognized: false,
            draw_count: 0,
            flash_count: 0,
            region_count: 0,
            total_points: 0,
            capped: read_truncated,
            prims: Vec::new(),
            bounds: BBox::empty(),
        }
    }

    fn at_cap(&self) -> bool {
        self.prims.len() >= MAX_PRIMITIVES || self.total_points >= MAX_TOTAL_POINTS
    }

    fn active_aperture(&self) -> Aperture {
        self.current_aperture
            .and_then(|code| self.apertures.get(&code).copied())
            .unwrap_or(Aperture::Circle {
                diameter: 0.15,
                hole: 0.0,
            })
    }

    fn flush_region(&mut self) {
        if self.region_contour.len() < 3 {
            self.region_contour.clear();
            self.region_has_start = false;
            return;
        }
        if self.at_cap() {
            self.capped = true;
            self.region_contour.clear();
            self.region_has_start = false;
            return;
        }
        let verts = std::mem::take(&mut self.region_contour);
        self.region_has_start = false;
        let mut bbox = BBox::empty();
        for pt in &verts {
            bbox.include(*pt);
        }
        let tris = triangulate_polygon(&verts);
        self.bounds.include_bbox(bbox);
        self.total_points = self.total_points.saturating_add(verts.len());
        self.region_count += 1;
        self.prims.push(GerberPrim::Region {
            verts,
            tris,
            polarity: self.polarity,
            bbox,
        });
    }

    fn push_stroke(&mut self, pts: Vec<[f64; 2]>) {
        if pts.is_empty() {
            return;
        }
        if self.at_cap() {
            self.capped = true;
            return;
        }
        let ap = self.active_aperture();
        let width = ap.stroke_width().max(0.0);
        let half = width * 0.5;
        let mut bbox = BBox::empty();
        for pt in &pts {
            bbox.include(*pt);
        }
        let bbox = bbox.expand(half);
        self.bounds.include_bbox(bbox);
        self.total_points = self.total_points.saturating_add(pts.len());
        self.draw_count += 1;
        self.prims.push(GerberPrim::Stroke {
            pts,
            width,
            polarity: self.polarity,
            round_cap: ap.round_cap(),
            bbox,
        });
    }

    fn push_flash(&mut self, pos: [f64; 2]) {
        if self.at_cap() {
            self.capped = true;
            return;
        }
        let ap = self.active_aperture();
        let [hx, hy] = ap.half_extents();
        let mut bbox = BBox::empty();
        bbox.include([pos[0] - hx, pos[1] - hy]);
        bbox.include([pos[0] + hx, pos[1] + hy]);
        self.bounds.include_bbox(bbox);
        self.total_points = self.total_points.saturating_add(1);
        self.flash_count += 1;
        self.prims.push(GerberPrim::Flash {
            pos,
            aperture: ap,
            polarity: self.polarity,
            bbox,
        });
    }

    fn handle_extended_block(&mut self, block: &str) {
        let trimmed = block.trim();
        if trimmed.is_empty() {
            return;
        }
        // Aperture macro `%AM<name>*...*%` — skip gracefully without failing.
        if trimmed.starts_with("AM") || trimmed.starts_with("am") {
            self.recognized = true;
            return;
        }
        for raw_dir in trimmed.split('*') {
            let dir = raw_dir.trim();
            if dir.is_empty() {
                continue;
            }
            self.handle_extended_directive(dir);
        }
    }

    fn handle_extended_directive(&mut self, dir: &str) {
        let bytes = dir.as_bytes();
        if bytes.len() < 2 || !bytes[0].is_ascii() || !bytes[1].is_ascii() {
            return;
        }
        let tag = [
            bytes[0].to_ascii_uppercase(),
            bytes[1].to_ascii_uppercase(),
        ];
        match &tag {
            b"FS" => {
                self.recognized = true;
                self.parse_format_spec(&dir[2..]);
            }
            b"MO" => {
                self.recognized = true;
                let rest = dir[2..].trim().to_ascii_uppercase();
                if rest.starts_with("MM") {
                    self.units = Units::Millimeters;
                    if !self.fs_explicit {
                        self.x_int = 4;
                        self.x_dec = 6;
                        self.y_int = 4;
                        self.y_dec = 6;
                    }
                } else if rest.starts_with("IN") {
                    self.units = Units::Inches;
                    if !self.fs_explicit {
                        self.x_int = 3;
                        self.x_dec = 4;
                        self.y_int = 3;
                        self.y_dec = 4;
                    }
                }
            }
            b"LP" => {
                self.recognized = true;
                let rest = dir[2..].trim().to_ascii_uppercase();
                if rest.starts_with('C') {
                    self.polarity = Polarity::Clear;
                } else if rest.starts_with('D') {
                    self.polarity = Polarity::Dark;
                }
            }
            b"AD" => {
                self.recognized = true;
                self.parse_aperture_def(&dir[2..]);
            }
            b"TF" => {
                self.recognized = true;
                if let Some(rest) = dir[2..].strip_prefix(".FileFunction,") {
                    self.file_function = Some(rest.trim().to_owned());
                }
            }
            b"TA" | b"TO" | b"TD" | b"SR" | b"OF" | b"SF" | b"IN" | b"IP" | b"MI" | b"AS"
            | b"LM" | b"LR" | b"LS" | b"AB" => {
                self.recognized = true;
            }
            _ => {}
        }
    }

    fn parse_format_spec(&mut self, spec: &str) {
        let bytes = spec.as_bytes();
        let mut i = 0usize;
        let mut parsed_xy = false;
        while i < bytes.len() {
            match bytes[i].to_ascii_uppercase() {
                b'L' => {
                    self.zero_omission = ZeroOmission::Leading;
                    i += 1;
                }
                b'T' => {
                    self.zero_omission = ZeroOmission::Trailing;
                    i += 1;
                }
                b'A' => {
                    self.coord_mode = CoordMode::Absolute;
                    i += 1;
                }
                b'I' => {
                    self.coord_mode = CoordMode::Incremental;
                    i += 1;
                }
                b'X' if i + 2 < bytes.len()
                    && bytes[i + 1].is_ascii_digit()
                    && bytes[i + 2].is_ascii_digit() =>
                {
                    self.x_int = (bytes[i + 1] - b'0').min(9);
                    self.x_dec = (bytes[i + 2] - b'0').min(9);
                    parsed_xy = true;
                    i += 3;
                }
                b'Y' if i + 2 < bytes.len()
                    && bytes[i + 1].is_ascii_digit()
                    && bytes[i + 2].is_ascii_digit() =>
                {
                    self.y_int = (bytes[i + 1] - b'0').min(9);
                    self.y_dec = (bytes[i + 2] - b'0').min(9);
                    parsed_xy = true;
                    i += 3;
                }
                _ => {
                    i += 1;
                }
            }
        }
        if parsed_xy {
            self.fs_explicit = true;
        }
    }

    fn parse_aperture_def(&mut self, body: &str) {
        // Expect `D<code><type>[,<params>]`
        let rest = body
            .strip_prefix('D')
            .or_else(|| body.strip_prefix('d'))
            .unwrap_or(body);
        let bytes = rest.as_bytes();
        let mut pos = 0usize;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == 0 {
            return;
        }
        let Ok(code) = rest[..pos].parse::<u32>() else {
            return;
        };
        if code < 10 {
            return;
        }
        let tail = rest[pos..].trim();
        let (tmpl_raw, params_raw) = match tail.split_once(',') {
            Some((t, p)) => (t.trim(), Some(p.trim())),
            None => (tail, None),
        };
        let scale = self.units.to_mm_scale();
        let params: Vec<f64> = params_raw
            .map(|p| {
                p.split(['X', 'x'])
                    .filter_map(|tok| {
                        let v = tok.trim().parse::<f64>().ok()?;
                        v.is_finite().then_some(v)
                    })
                    .collect()
            })
            .unwrap_or_default();

        let scale_dim = |v: f64, fallback: f64| -> f64 {
            let s = v.abs() * scale;
            if s.is_finite() { s } else { fallback }
        };
        let aperture = match tmpl_raw {
            "C" | "c" => {
                let diameter = scale_dim(params.first().copied().unwrap_or(0.2), 0.2 * scale);
                let hole = scale_dim(params.get(1).copied().unwrap_or(0.0), 0.0);
                Aperture::Circle { diameter, hole }
            }
            "R" | "r" => {
                let raw_w = params.first().copied().unwrap_or(0.2).abs();
                let raw_h = params.get(1).copied().unwrap_or(raw_w).abs();
                let width = scale_dim(raw_w, 0.2 * scale);
                let height = scale_dim(raw_h, width);
                let hole = scale_dim(params.get(2).copied().unwrap_or(0.0), 0.0);
                Aperture::Rect {
                    width,
                    height,
                    hole,
                }
            }
            "O" | "o" => {
                let raw_w = params.first().copied().unwrap_or(0.2).abs();
                let raw_h = params.get(1).copied().unwrap_or(raw_w).abs();
                let width = scale_dim(raw_w, 0.2 * scale);
                let height = scale_dim(raw_h, width);
                let hole = scale_dim(params.get(2).copied().unwrap_or(0.0), 0.0);
                Aperture::Obround {
                    width,
                    height,
                    hole,
                }
            }
            "P" | "p" => {
                let outer_diam = scale_dim(params.first().copied().unwrap_or(0.2), 0.2 * scale);
                let vertices = params
                    .get(1)
                    .copied()
                    .unwrap_or(6.0)
                    .round()
                    .clamp(3.0, 64.0) as usize;
                let rotation_deg = params
                    .get(2)
                    .copied()
                    .filter(|v| v.is_finite())
                    .unwrap_or(0.0);
                let hole = scale_dim(params.get(3).copied().unwrap_or(0.0), 0.0);
                Aperture::Polygon {
                    outer_diam,
                    vertices,
                    rotation_deg,
                    hole,
                }
            }
            _ => {
                // Unknown custom macro aperture: gracefully approximate with a circle so
                // flashes/draws referencing it still appear cleanly without failing.
                let approx_diam = params
                    .iter()
                    .copied()
                    .find(|v| *v > 0.0)
                    .and_then(|v| {
                        let s = v * scale;
                        s.is_finite().then_some(s.clamp(0.08, 25.0))
                    })
                    .unwrap_or(0.35);
                Aperture::Circle {
                    diameter: approx_diam,
                    hole: 0.0,
                }
            }
        };
        self.apertures.insert(code, aperture);
    }

    fn handle_word_command(&mut self, cmd: &str) -> bool {
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            return false;
        }
        // Fast path for `G04` comment blocks (may contain arbitrary UTF-8 or letters).
        if let Some(rest) = trimmed
            .strip_prefix("G04")
            .or_else(|| trimmed.strip_prefix("g04"))
        {
            let _ = rest;
            self.recognized = true;
            return false;
        }
        if let Some(rest) = trimmed
            .strip_prefix("G4")
            .or_else(|| trimmed.strip_prefix("g4"))
        {
            if rest.is_empty() || !rest.as_bytes()[0].is_ascii_digit() {
                self.recognized = true;
                return false;
            }
        }

        let bytes = trimmed.as_bytes();
        let mut i = 0usize;
        let mut parsed_x: Option<f64> = None;
        let mut parsed_y: Option<f64> = None;
        let mut parsed_i: Option<f64> = None;
        let mut parsed_j: Option<f64> = None;
        let mut d_op: Option<u32> = None;
        let mut end_region_after = false;
        let mut eof = false;

        while i < bytes.len() {
            if bytes[i].is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if !bytes[i].is_ascii() {
                i += 1;
                while i < bytes.len() && !trimmed.is_char_boundary(i) {
                    i += 1;
                }
                continue;
            }
            let code = bytes[i].to_ascii_uppercase();
            i += 1;
            let val_start = i;
            if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                i += 1;
            }
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            let val_str = &trimmed[val_start..i];
            let scale = self.units.to_mm_scale();

            match code {
                b'G' => {
                    if let Ok(g) = val_str.parse::<u32>() {
                        self.recognized = true;
                        match g {
                            1 => self.interp = InterpMode::Linear,
                            2 => self.interp = InterpMode::ArcCw,
                            3 => self.interp = InterpMode::ArcCcw,
                            4 => break,
                            36 => {
                                self.in_region = true;
                                self.region_contour.clear();
                                self.region_has_start = false;
                            }
                            37 => {
                                end_region_after = true;
                            }
                            70 => self.units = Units::Inches,
                            71 => self.units = Units::Millimeters,
                            74 => self.quadrant = QuadrantMode::Single,
                            75 => self.quadrant = QuadrantMode::Multi,
                            90 => self.coord_mode = CoordMode::Absolute,
                            91 => self.coord_mode = CoordMode::Incremental,
                            _ => {}
                        }
                    }
                }
                b'X' => {
                    parsed_x = parse_fixed_coord(
                        val_str,
                        self.x_int,
                        self.x_dec,
                        self.zero_omission,
                        scale,
                    );
                }
                b'Y' => {
                    parsed_y = parse_fixed_coord(
                        val_str,
                        self.y_int,
                        self.y_dec,
                        self.zero_omission,
                        scale,
                    );
                }
                b'I' => {
                    parsed_i = parse_fixed_coord(
                        val_str,
                        self.x_int,
                        self.x_dec,
                        self.zero_omission,
                        scale,
                    );
                }
                b'J' => {
                    parsed_j = parse_fixed_coord(
                        val_str,
                        self.y_int,
                        self.y_dec,
                        self.zero_omission,
                        scale,
                    );
                }
                b'D' => {
                    if let Ok(d) = val_str.parse::<u32>() {
                        self.recognized = true;
                        if matches!(d, 1..=3) {
                            d_op = Some(d);
                        } else if d >= 10 {
                            self.current_aperture = Some(d);
                        }
                    }
                }
                b'M' => {
                    if let Ok(m) = val_str.parse::<u32>() {
                        if matches!(m, 0..=2) {
                            self.recognized = true;
                            eof = true;
                            break;
                        }
                    }
                }
                _ => {}
            }
        }

        let has_coord =
            parsed_x.is_some() || parsed_y.is_some() || parsed_i.is_some() || parsed_j.is_some();
        let effective_op = match d_op {
            Some(op) => {
                self.modal_d_op = op;
                Some(op)
            }
            None if has_coord => Some(self.modal_d_op),
            None => None,
        };

        if let Some(op) = effective_op {
            let (raw_nx, raw_ny) = match self.coord_mode {
                CoordMode::Absolute => (
                    parsed_x.unwrap_or(self.cur_x),
                    parsed_y.unwrap_or(self.cur_y),
                ),
                CoordMode::Incremental => (
                    self.cur_x + parsed_x.unwrap_or(0.0),
                    self.cur_y + parsed_y.unwrap_or(0.0),
                ),
            };
            let nx = if raw_nx.is_finite() { raw_nx } else { self.cur_x };
            let ny = if raw_ny.is_finite() { raw_ny } else { self.cur_y };
            match op {
                2 => {
                    if self.in_region {
                        if self.region_contour.len() >= 3 {
                            self.flush_region();
                        } else {
                            self.region_contour.clear();
                        }
                        self.region_contour.push([nx, ny]);
                        self.region_has_start = true;
                    }
                    self.cur_x = nx;
                    self.cur_y = ny;
                }
                1 => {
                    let start = [self.cur_x, self.cur_y];
                    let end = [nx, ny];
                    let seg_pts = match self.interp {
                        InterpMode::Linear => vec![start, end],
                        InterpMode::ArcCw => tessellate_gerber_arc(
                            start,
                            end,
                            parsed_i.unwrap_or(0.0),
                            parsed_j.unwrap_or(0.0),
                            self.quadrant,
                            true,
                        ),
                        InterpMode::ArcCcw => tessellate_gerber_arc(
                            start,
                            end,
                            parsed_i.unwrap_or(0.0),
                            parsed_j.unwrap_or(0.0),
                            self.quadrant,
                            false,
                        ),
                    };
                    if self.in_region {
                        if !self.region_has_start {
                            self.region_contour.push(start);
                            self.region_has_start = true;
                        }
                        for pt in seg_pts.into_iter().skip(1) {
                            if self.region_contour.len() < MAX_REGION_VERTS {
                                self.region_contour.push(pt);
                            } else {
                                self.capped = true;
                                break;
                            }
                        }
                    } else {
                        self.push_stroke(seg_pts);
                    }
                    self.cur_x = nx;
                    self.cur_y = ny;
                }
                3 => {
                    self.cur_x = nx;
                    self.cur_y = ny;
                    if !self.in_region {
                        self.push_flash([nx, ny]);
                    }
                }
                _ => {}
            }
        }

        if end_region_after {
            self.flush_region();
            self.in_region = false;
        }

        eof
    }
}

pub(super) fn parse_gerber(
    src: &str,
    display_name: &str,
    ext: &str,
    read_truncated: bool,
) -> Result<CamDoc, String> {
    let mut st = GerberParserState::new(read_truncated);
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        if bytes[i] == b'%' {
            let start = i + 1;
            let mut end = start;
            while end < len && bytes[end] != b'%' {
                end += 1;
            }
            if end <= len {
                st.handle_extended_block(&src[start..end]);
            }
            i = if end < len { end + 1 } else { len };
        } else {
            let start = i;
            let mut end = start;
            while end < len && bytes[end] != b'*' {
                end += 1;
            }
            let eof = st.handle_word_command(&src[start..end]);
            i = if end < len { end + 1 } else { len };
            if eof {
                break;
            }
        }
    }

    if st.in_region {
        st.flush_region();
    }

    if !st.recognized && st.prims.is_empty() {
        return Err(format!(
            "`{display_name}` does not contain recognized RS-274X Gerber directives."
        ));
    }

    let role = detect_layer_role(
        display_name,
        ext,
        CamKind::Gerber,
        st.file_function.as_deref(),
        None,
    );

    Ok(CamDoc {
        filename: display_name.to_owned(),
        kind: CamKind::Gerber,
        role,
        units: st.units,
        bounds: st.bounds,
        aperture_or_tool_count: st.apertures.len(),
        draw_count: st.draw_count,
        flash_count: st.flash_count,
        region_count: st.region_count,
        hit_count: 0,
        slot_count: 0,
        capped: st.capped,
        gerber_prims: st.prims,
        drill_hits: Vec::new(),
        drill_slots: Vec::new(),
    })
}

pub(super) fn parse_fixed_coord(
    raw: &str,
    int_digits: u8,
    dec_digits: u8,
    omission: ZeroOmission,
    unit_scale: f64,
) -> Option<f64> {
    if raw.is_empty() {
        return None;
    }
    let (sign, body) = if let Some(rest) = raw.strip_prefix('-') {
        (-1.0_f64, rest)
    } else if let Some(rest) = raw.strip_prefix('+') {
        (1.0_f64, rest)
    } else {
        (1.0_f64, raw)
    };
    if body.is_empty() {
        return None;
    }
    if body.contains('.') {
        let v = body.parse::<f64>().ok()?;
        let scaled = sign * v * unit_scale;
        return scaled.is_finite().then_some(scaled);
    }
    if !body.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    let val = match omission {
        ZeroOmission::Leading => {
            let trimmed = body.trim_start_matches('0');
            if trimmed.is_empty() {
                0.0
            } else {
                let slice = if trimmed.len() > 18 {
                    &trimmed[..18]
                } else {
                    trimmed
                };
                let parsed = slice.parse::<f64>().ok()?;
                let extra_shift = (trimmed.len().saturating_sub(slice.len())) as i32;
                parsed * 10_f64.powi(extra_shift - i32::from(dec_digits))
            }
        }
        ZeroOmission::Trailing => {
            let slice = if body.len() > 18 { &body[..18] } else { body };
            let parsed = slice.parse::<f64>().ok()?;
            if parsed == 0.0 {
                0.0
            } else {
                parsed * 10_f64.powi(i32::from(int_digits) - (slice.len() as i32))
            }
        }
    };

    let scaled = sign * val * unit_scale;
    scaled.is_finite().then_some(scaled)
}

fn tessellate_gerber_arc(
    start: [f64; 2],
    end: [f64; 2],
    i_off: f64,
    j_off: f64,
    quadrant: QuadrantMode,
    cw: bool,
) -> Vec<[f64; 2]> {
    let chord = (end[0] - start[0]).hypot(end[1] - start[1]);

    let (center, radius, a0, sweep, is_full_circle) = match quadrant {
        QuadrantMode::Multi => {
            let cx = start[0] + i_off;
            let cy = start[1] + j_off;
            let r = (start[0] - cx).hypot(start[1] - cy);
            if !r.is_finite() || r < 1e-9 {
                return vec![start, end];
            }
            let a0 = (start[1] - cy).atan2(start[0] - cx);
            let a1 = (end[1] - cy).atan2(end[0] - cx);
            let full = chord <= 1e-6 * r.max(1.0);
            let sweep = if full {
                if cw {
                    -TAU
                } else {
                    TAU
                }
            } else if cw {
                let s = -((a0 - a1).rem_euclid(TAU));
                if s.abs() < 1e-9 {
                    -TAU
                } else {
                    s
                }
            } else {
                let s = (a1 - a0).rem_euclid(TAU);
                if s.abs() < 1e-9 {
                    TAU
                } else {
                    s
                }
            };
            ([cx, cy], r, a0, sweep, full)
        }
        QuadrantMode::Single => {
            if chord < 1e-9 {
                return vec![start];
            }
            let ai = i_off.abs();
            let aj = j_off.abs();
            let r_ref = ai.hypot(aj);
            if !r_ref.is_finite() || r_ref < 1e-9 {
                return vec![start, end];
            }
            let candidates = [
                [start[0] + ai, start[1] + aj],
                [start[0] + ai, start[1] - aj],
                [start[0] - ai, start[1] + aj],
                [start[0] - ai, start[1] - aj],
            ];
            let mut best: Option<(f64, [f64; 2], f64, f64)> = None;
            for c in candidates {
                let r_end = (end[0] - c[0]).hypot(end[1] - c[1]);
                let err = (r_end - r_ref).abs();
                let a0 = (start[1] - c[1]).atan2(start[0] - c[0]);
                let a1 = (end[1] - c[1]).atan2(end[0] - c[0]);
                let sweep = if cw {
                    -((a0 - a1).rem_euclid(TAU))
                } else {
                    (a1 - a0).rem_euclid(TAU)
                };
                if sweep.abs() > PI * 0.5 + 1e-2 {
                    continue;
                }
                let better = match best {
                    None => true,
                    Some((best_err, _, _, _)) => err < best_err,
                };
                if better {
                    best = Some((err, c, a0, sweep));
                }
            }
            let Some((_, c, a0, sweep)) = best else {
                return vec![start, end];
            };
            (c, r_ref, a0, sweep, false)
        }
    };

    if !sweep.is_finite() || sweep.abs() < 1e-9 {
        return vec![start, end];
    }

    let segs = ((sweep.abs() / (PI / 18.0)).ceil() as usize).clamp(2, 64);
    let mut out = Vec::with_capacity(segs + 1);
    out.push(start);
    for k in 1..segs {
        let ang = a0 + sweep * (k as f64 / segs as f64);
        let (sin, cos) = ang.sin_cos();
        out.push([center[0] + radius * cos, center[1] + radius * sin]);
    }
    out.push(if is_full_circle { start } else { end });
    out
}
