//! Pure-Rust Excellon CNC drill file parser.

use std::collections::HashMap;

use super::super::kicad::geom::BBox;
use super::model::{
    detect_layer_role, CamDoc, CamKind, DrillHit, DrillSlot, Units, MAX_PRIMITIVES,
};
use super::parse_gerber::{parse_fixed_coord, ZeroOmission};

pub(super) fn parse_excellon(
    src: &str,
    display_name: &str,
    ext: &str,
    read_truncated: bool,
) -> Result<CamDoc, String> {
    let mut units = Units::Inches;
    let mut units_explicit = false;
    let mut zero_omission = ZeroOmission::Leading; // Excellon TZ default: trailing kept -> leading omitted
    let mut int_digits: u8 = 2;
    let mut dec_digits: u8 = 4;
    let mut format_explicit = false;
    let mut incremental = false;
    let mut in_header = false;

    // Track tools defined before a unit declaration so we can scale them if units appear later in header.
    let mut tools: HashMap<u32, (f64, bool)> = HashMap::new();
    let mut current_tool: Option<u32> = None;
    let mut cur_x = 0.0_f64;
    let mut cur_y = 0.0_f64;

    let mut file_function: Option<String> = None;
    let mut plated_hint: Option<bool> = None;
    let mut recognized = false;
    let mut capped = read_truncated;

    let mut hits: Vec<DrillHit> = Vec::new();
    let mut slots: Vec<DrillSlot> = Vec::new();
    let mut bounds = BBox::empty();

    let apply_units = |new_units: Units,
                       units_ref: &mut Units,
                       explicit_ref: &mut bool,
                       fmt_explicit: bool,
                       i_dig: &mut u8,
                       d_dig: &mut u8,
                       tools_map: &mut HashMap<u32, (f64, bool)>| {
        let scale = new_units.to_mm_scale();
        *units_ref = new_units;
        if !*explicit_ref {
            // Re-scale any tools defined earlier in the header before the unit line.
            for (diam, scaled_flag) in tools_map.values_mut() {
                if !*scaled_flag {
                    let scaled = *diam * scale;
                    if scaled.is_finite() {
                        *diam = scaled;
                    }
                    *scaled_flag = true;
                }
            }
        }
        *explicit_ref = true;
        if !fmt_explicit {
            match new_units {
                Units::Millimeters => {
                    *i_dig = 3;
                    *d_dig = 3;
                }
                Units::Inches => {
                    *i_dig = 2;
                    *d_dig = 4;
                }
            }
        }
    };

    for raw_line in src.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        // Inspect `;` comment metadata before stripping comments.
        let (code_part, comment_part) = match line.split_once(';') {
            Some((c, cm)) => (c.trim(), Some(cm.trim())),
            None => (line, None),
        };
        if let Some(cm) = comment_part {
            parse_excellon_comment(
                cm,
                &mut file_function,
                &mut plated_hint,
                &mut int_digits,
                &mut dec_digits,
                &mut format_explicit,
                &mut zero_omission,
            );
        }

        if code_part.is_empty() {
            continue;
        }
        let upper = code_part.to_ascii_uppercase();

        if upper == "M48" {
            in_header = true;
            recognized = true;
            continue;
        }
        if upper == "%" || upper == "M95" {
            in_header = false;
            recognized = true;
            continue;
        }
        if upper == "M30" || upper == "M00" {
            recognized = true;
            break;
        }
        if upper == "G90" {
            incremental = false;
            recognized = true;
            continue;
        }
        if upper == "G91" {
            incremental = true;
            recognized = true;
            continue;
        }
        if upper == "M71" {
            apply_units(
                Units::Millimeters,
                &mut units,
                &mut units_explicit,
                format_explicit,
                &mut int_digits,
                &mut dec_digits,
                &mut tools,
            );
            recognized = true;
            continue;
        }
        if upper == "M72" {
            apply_units(
                Units::Inches,
                &mut units,
                &mut units_explicit,
                format_explicit,
                &mut int_digits,
                &mut dec_digits,
                &mut tools,
            );
            recognized = true;
            continue;
        }
        if upper.starts_with("METRIC") || upper.starts_with("INCH") {
            let new_units = if upper.starts_with("METRIC") {
                Units::Millimeters
            } else {
                Units::Inches
            };
            apply_units(
                new_units,
                &mut units,
                &mut units_explicit,
                format_explicit,
                &mut int_digits,
                &mut dec_digits,
                &mut tools,
            );
            for tok in upper.split(',').skip(1) {
                let tok = tok.trim();
                if tok == "TZ" {
                    zero_omission = ZeroOmission::Leading;
                } else if tok == "LZ" {
                    zero_omission = ZeroOmission::Trailing;
                } else if let Some((l, r)) = tok.split_once('.') {
                    if !l.is_empty()
                        && !r.is_empty()
                        && l.bytes().all(|b| b == b'0')
                        && r.bytes().all(|b| b == b'0')
                    {
                        int_digits = l.len().min(9) as u8;
                        dec_digits = r.len().min(9) as u8;
                        format_explicit = true;
                    }
                }
            }
            recognized = true;
            continue;
        }
        if upper.starts_with("FMAT")
            || upper.starts_with("ICI")
            || upper.starts_with("VER")
            || ((upper.starts_with("G05")
                || upper.starts_with("G00")
                || upper.starts_with("G01"))
                && !upper.contains('X')
                && !upper.contains('Y'))
        {
            recognized = true;
            continue;
        }

        // Tool definition or selection (`T01C1.500`, `T1C0.8F200S500`, `T01`, `T0`)
        if let Some(rest) = upper.strip_prefix('T') {
            let rbytes = rest.as_bytes();
            let mut pos = 0usize;
            while pos < rbytes.len() && rbytes[pos].is_ascii_digit() {
                pos += 1;
            }
            if pos > 0 {
                if let Ok(tool_id) = rest[..pos].parse::<u32>() {
                    recognized = true;
                    let after_id = &rest[pos..];
                    if let Some(diam_raw) = extract_excellon_tool_diam(after_id) {
                        let diam_mm = if units_explicit {
                            let scaled = diam_raw * units.to_mm_scale();
                            if scaled.is_finite() {
                                scaled
                            } else {
                                0.8
                            }
                        } else {
                            diam_raw
                        };
                        tools.insert(tool_id, (diam_mm, units_explicit));
                        if !in_header {
                            current_tool = Some(tool_id);
                        }
                    } else if tool_id == 0 {
                        current_tool = None;
                    } else {
                        current_tool = Some(tool_id);
                    }
                    continue;
                }
            }
        }

        if in_header {
            continue;
        }

        let unit_scale = units.to_mm_scale();
        let tool_diam = current_tool
            .and_then(|tid| tools.get(&tid).copied())
            .map(|(d, scaled)| if scaled { d } else { d * unit_scale })
            .filter(|d| d.is_finite() && *d > 0.0)
            .unwrap_or(0.8);

        // Slot command `X...Y...G85X...Y...`
        if let Some((lhs, rhs)) = upper.split_once("G85") {
            let (lx, ly) = parse_excellon_xy(lhs, int_digits, dec_digits, zero_omission, unit_scale);
            let (rx, ry) = parse_excellon_xy(rhs, int_digits, dec_digits, zero_omission, unit_scale);
            if lx.is_some() || ly.is_some() || rx.is_some() || ry.is_some() {
                recognized = true;
                let s0 = resolve_excellon_pt(cur_x, cur_y, lx, ly, incremental);
                cur_x = s0[0];
                cur_y = s0[1];
                let s1 = resolve_excellon_pt(cur_x, cur_y, rx, ry, incremental);
                cur_x = s1[0];
                cur_y = s1[1];
                if hits.len() + slots.len() >= MAX_PRIMITIVES {
                    capped = true;
                } else {
                    let mut sbb = BBox::empty();
                    sbb.include(s0);
                    sbb.include(s1);
                    let sbb = sbb.expand(tool_diam * 0.5);
                    bounds.include_bbox(sbb);
                    slots.push(DrillSlot {
                        start: s0,
                        end: s1,
                        diameter: tool_diam,
                        bbox: sbb,
                    });
                }
            }
            continue;
        }

        // Standard drill hit (`X...Y...`, `X...`, or `Y...`)
        let (px, py) = parse_excellon_xy(&upper, int_digits, dec_digits, zero_omission, unit_scale);
        if px.is_some() || py.is_some() {
            recognized = true;
            let pt = resolve_excellon_pt(cur_x, cur_y, px, py, incremental);
            cur_x = pt[0];
            cur_y = pt[1];
            if hits.len() + slots.len() >= MAX_PRIMITIVES {
                capped = true;
            } else {
                let r = tool_diam * 0.5;
                bounds.include([pt[0] - r, pt[1] - r]);
                bounds.include([pt[0] + r, pt[1] + r]);
                hits.push(DrillHit {
                    pos: pt,
                    diameter: tool_diam,
                });
            }
        }
    }

    if !recognized && hits.is_empty() && slots.is_empty() {
        return Err(format!(
            "`{display_name}` does not contain recognized Excellon drill directives."
        ));
    }

    let role = detect_layer_role(
        display_name,
        ext,
        CamKind::Excellon,
        file_function.as_deref(),
        plated_hint,
    );

    let hit_count = hits.len();
    let slot_count = slots.len();

    Ok(CamDoc {
        filename: display_name.to_owned(),
        kind: CamKind::Excellon,
        role,
        units,
        bounds,
        aperture_or_tool_count: tools.len(),
        draw_count: 0,
        flash_count: 0,
        region_count: 0,
        hit_count,
        slot_count,
        capped,
        gerber_prims: Vec::new(),
        drill_hits: hits,
        drill_slots: slots,
    })
}

fn parse_excellon_comment(
    cm: &str,
    file_function: &mut Option<String>,
    plated_hint: &mut Option<bool>,
    int_digits: &mut u8,
    dec_digits: &mut u8,
    format_explicit: &mut bool,
    zero_omission: &mut ZeroOmission,
) {
    let lower = cm.to_ascii_lowercase();
    if let Some(idx) = cm.find("TF.FileFunction,") {
        let rest = cm[idx + "TF.FileFunction,".len()..].trim();
        if !rest.is_empty() {
            *file_function = Some(rest.to_owned());
        }
    }
    if lower.contains("nonplated") || lower.contains("non-plated") || lower.contains("npth") {
        *plated_hint = Some(false);
    } else if lower.contains("plated") && plated_hint.is_none() {
        *plated_hint = Some(true);
    }
    if lower.contains("suppress trailing") {
        *zero_omission = ZeroOmission::Trailing;
    } else if lower.contains("suppress leading") {
        *zero_omission = ZeroOmission::Leading;
    }
    if let Some(pos) = cm.find("FILE_FORMAT=").or_else(|| cm.find("FORMAT={")) {
        let sub = &cm[pos..];
        if let Some((l, r)) = sub
            .split(['=', '{', '/', ' ', '}'])
            .find_map(|tok| tok.split_once(':'))
        {
            if let (Ok(a), Ok(b)) = (l.trim().parse::<u8>(), r.trim().parse::<u8>()) {
                if a <= 9 && b <= 9 && (a > 0 || b > 0) {
                    *int_digits = a;
                    *dec_digits = b;
                    *format_explicit = true;
                }
            }
        }
    }
}

fn extract_excellon_tool_diam(after_id: &str) -> Option<f64> {
    let bytes = after_id.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'C' {
            i += 1;
            let start = i;
            if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                i += 1;
            }
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            if i > start {
                let v = after_id[start..i].parse::<f64>().ok()?;
                if v.is_finite() && v > 0.0 {
                    return Some(v);
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

fn parse_excellon_xy(
    s: &str,
    int_digits: u8,
    dec_digits: u8,
    omission: ZeroOmission,
    unit_scale: f64,
) -> (Option<f64>, Option<f64>) {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut x = None;
    let mut y = None;
    while i < bytes.len() {
        let ch = bytes[i];
        if ch == b'X' || ch == b'Y' {
            i += 1;
            let start = i;
            if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                i += 1;
            }
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            if i > start {
                let val =
                    parse_fixed_coord(&s[start..i], int_digits, dec_digits, omission, unit_scale);
                if ch == b'X' {
                    x = val;
                } else {
                    y = val;
                }
            }
        } else {
            i += 1;
        }
    }
    (x, y)
}

fn resolve_excellon_pt(
    cur_x: f64,
    cur_y: f64,
    px: Option<f64>,
    py: Option<f64>,
    incremental: bool,
) -> [f64; 2] {
    if incremental {
        let nx = cur_x + px.unwrap_or(0.0);
        let ny = cur_y + py.unwrap_or(0.0);
        [
            if nx.is_finite() { nx } else { cur_x },
            if ny.is_finite() { ny } else { cur_y },
        ]
    } else {
        [
            px.filter(|v| v.is_finite()).unwrap_or(cur_x),
            py.filter(|v| v.is_finite()).unwrap_or(cur_y),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excellon_format_digit_count_clamps_before_u8_cast() {
        let zeros = "0".repeat(256);
        let src = format!("M48\nMETRIC,{zeros}.{zeros}\nT01C0.8\n%\nT01\nX000001000Y000002000\nM30\n");
        let doc = parse_excellon(&src, "test.drl", "drl", false).expect("should parse");
        assert_eq!(doc.hit_count, 1);
        assert!(doc.drill_hits[0].pos[0].is_finite());
        assert!(doc.drill_hits[0].pos[1].is_finite());
    }

    #[test]
    fn resolve_excellon_pt_guards_incremental_overflow() {
        let pt = resolve_excellon_pt(1e308, -1e308, Some(1e308), Some(-1e308), true);
        assert!(pt[0].is_finite() && pt[1].is_finite());
    }
}
