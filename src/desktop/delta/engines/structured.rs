//! Structured data & metrics delta engine (JSON, JSONL, CSV/TSV, YAML, TOML, RPT, XML).

use super::code::compute_code_result;
use super::super::{
    ChangeKind, DefaultInspectMode, DeltaResult, DeltaVisual, MetricDeltaRow, MetricsDeltaData,
};
use super::{
    binary_summary_result, decode_text, finish_result, make_preview_payload, media_base_lc,
    plural, truncate_str, DeltaComputeContext, DeltaEngine, CHIP_ADD, CHIP_DEL, CHIP_INFO,
    CHIP_MOD,
};
use crate::desktop::renderers::probe::FileProbe;
use eframe::egui::Color32;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Cursor;

const CAP_METRICS: u64 = 8 * 1024 * 1024;
const JSON_DEPTH_CAP: usize = 16;
const METRIC_MAX_ROWS: usize = 200;
const CSV_MAX_ROWS: usize = 100_000;
const CSV_CELL_DIFF_MAX_ROWS: usize = 4_000;
const CSV_CELL_DIFF_MAX_COLS: usize = 64;
const XML_MAX_LEAF_ENTRIES: usize = 8_000;
const JSONL_MAX_LINES: usize = 50_000;

pub struct StructuredDeltaEngine;

impl DeltaEngine for StructuredDeltaEngine {
    fn id(&self) -> &'static str {
        "delta.structured"
    }

    fn score(&self, probe: &FileProbe) -> Option<i16> {
        let fmt = probe.format_id.as_str();
        let ext = probe.ext.as_str();
        let mime = media_base_lc(&probe.declared_mime);
        if matches!(
            fmt,
            "json"
                | "jsonl"
                | "csv"
                | "tsv"
                | "yaml"
                | "toml"
                | "xml"
                | "rpt"
                | "kicad_pro"
                | "gbrjob"
        ) || matches!(
            ext,
            "json"
                | "jsonc"
                | "geojson"
                | "jsonl"
                | "ndjson"
                | "csv"
                | "tsv"
                | "yaml"
                | "yml"
                | "toml"
                | "xml"
                | "plist"
                | "xsd"
                | "xsl"
                | "xslt"
                | "rss"
                | "atom"
                | "csproj"
                | "pom"
                | "rpt"
                | "kicad_pro"
                | "gbrjob"
        ) || matches!(
            mime.as_str(),
            "application/json"
                | "text/json"
                | "application/x-ndjson"
                | "application/jsonl"
                | "text/csv"
                | "text/tab-separated-values"
                | "application/yaml"
                | "text/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "text/toml"
                | "application/xml"
                | "text/xml"
        ) {
            Some(88)
        } else {
            None
        }
    }

    fn max_bytes(&self, _probe: &FileProbe) -> u64 {
        CAP_METRICS
    }

    fn compute(&self, ctx: &DeltaComputeContext<'_>) -> DeltaResult {
        let fmt = ctx.probe.format_id.as_str();
        let ext = ctx.probe.ext.as_str();
        let mime = media_base_lc(ctx.media);
        if matches!(fmt, "json" | "kicad_pro" | "gbrjob")
            || matches!(ext, "json" | "jsonc" | "geojson" | "kicad_pro" | "gbrjob")
            || matches!(mime.as_str(), "application/json" | "text/json")
        {
            compute_json_result(ctx)
        } else if fmt == "jsonl"
            || matches!(ext, "jsonl" | "ndjson")
            || matches!(mime.as_str(), "application/x-ndjson" | "application/jsonl")
        {
            compute_jsonl_result(ctx)
        } else if fmt == "tsv" || ext == "tsv" || mime == "text/tab-separated-values" {
            compute_csv_result(ctx, b'\t')
        } else if fmt == "csv" || ext == "csv" || mime == "text/csv" {
            compute_csv_result(ctx, b',')
        } else if fmt == "yaml"
            || matches!(ext, "yaml" | "yml")
            || matches!(
                mime.as_str(),
                "application/yaml" | "text/yaml" | "application/x-yaml"
            )
        {
            compute_kv_structured_result(ctx, "YAML", KvSyntax::Yaml)
        } else if fmt == "toml"
            || ext == "toml"
            || matches!(mime.as_str(), "application/toml" | "text/toml")
        {
            compute_kv_structured_result(ctx, "TOML", KvSyntax::Toml)
        } else if fmt == "rpt" || ext == "rpt" {
            compute_report_result(ctx)
        } else {
            compute_xml_result(ctx)
        }
    }
}

fn make_metric_row(
    key: String,
    before: String,
    after: String,
    numeric_before: Option<f64>,
    numeric_after: Option<f64>,
    kind: ChangeKind,
) -> MetricDeltaRow {
    let (numeric_delta, pct_delta) = match (numeric_before, numeric_after) {
        (Some(a), Some(b)) if a.is_finite() && b.is_finite() => {
            let delta = b - a;
            let pct = if a.abs() > 1e-12 {
                Some((delta / a.abs()) * 100.0)
            } else {
                None
            };
            (Some(delta), pct)
        }
        _ => (None, None),
    };
    MetricDeltaRow {
        key,
        before,
        after,
        numeric_before,
        numeric_after,
        numeric_delta,
        pct_delta,
        kind,
    }
}

fn format_num(v: f64) -> String {
    if !v.is_finite() {
        return v.to_string();
    }
    if v.abs() < 1e-12 {
        return "0".to_owned();
    }
    let rounded = v.round();
    if (v - rounded).abs() < 1e-9 && v.abs() < 1e13 {
        return format!("{:.0}", rounded);
    }
    let abs = v.abs();
    let s = if abs >= 1000.0 {
        format!("{v:.2}")
    } else if abs >= 1.0 {
        format!("{v:.3}")
    } else if abs >= 0.001 {
        format!("{v:.4}")
    } else {
        format!("{v:.3e}")
    };
    if s.contains('e') || s.contains('E') {
        s
    } else {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

fn format_signed_num(v: f64) -> String {
    if v > 0.0 {
        format!("+{}", format_num(v))
    } else {
        format_num(v)
    }
}

fn format_json_scalar(val: &Value) -> (String, Option<f64>) {
    match val {
        Value::Null => ("null".to_owned(), None),
        Value::Bool(b) => (b.to_string(), None),
        Value::Number(n) => {
            let num = n.as_f64();
            let text = num.map(format_num).unwrap_or_else(|| n.to_string());
            (text, num)
        }
        Value::String(s) => (truncate_str(s, 72), None),
        Value::Array(arr) => (format!("[{} items]", arr.len()), None),
        Value::Object(map) => (format!("{{{} keys}}", map.len()), None),
    }
}

fn metric_key_priority(key: &str) -> u8 {
    let lc = key.to_ascii_lowercase();
    if lc.contains("error")
        || lc.contains("violation")
        || lc.contains("drc")
        || lc.contains("erc")
        || lc.contains("unconnected")
        || lc.contains("fail")
    {
        0
    } else if lc.contains("warn")
        || lc.contains("efficiency")
        || lc.contains("margin")
        || lc.contains("temp")
        || lc.contains("loss")
        || lc.contains("power")
        || lc.contains("clearance")
        || lc.contains("score")
        || lc.contains("pass")
        || lc.contains("accuracy")
        || lc.contains("yield")
    {
        1
    } else {
        2
    }
}

fn prioritize_metric_rows(rows: &mut Vec<MetricDeltaRow>) {
    rows.sort_by(|a, b| {
        let rank = |r: &MetricDeltaRow| -> (u8, u8) {
            let has_num_delta = r.numeric_delta.is_some();
            let has_num = r.numeric_before.is_some() || r.numeric_after.is_some();
            let tier = match (has_num_delta, has_num, r.kind) {
                (true, _, ChangeKind::Modified) => 0,
                (true, _, _) => 1,
                (false, true, _) => 2,
                (false, false, ChangeKind::Modified) => 3,
                (false, false, ChangeKind::Created) => 4,
                _ => 5,
            };
            (tier, metric_key_priority(&r.key))
        };
        let ra = rank(a);
        let rb = rank(b);
        ra.cmp(&rb)
            .then_with(|| {
                let mag_a = a
                    .pct_delta
                    .map(f64::abs)
                    .or_else(|| a.numeric_delta.map(f64::abs))
                    .unwrap_or(0.0);
                let mag_b = b
                    .pct_delta
                    .map(f64::abs)
                    .or_else(|| b.numeric_delta.map(f64::abs))
                    .unwrap_or(0.0);
                mag_b
                    .partial_cmp(&mag_a)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.key.cmp(&b.key))
    });
    rows.truncate(METRIC_MAX_ROWS);
}

fn build_metrics_headline_and_chips(
    data: &MetricsDeltaData,
    is_created: bool,
) -> (String, Vec<(String, Color32)>) {
    let mut parts: Vec<String> = Vec::new();
    let mut chips: Vec<(String, Color32)> = Vec::new();

    if let Some((before_n, after_n)) = data.row_delta {
        if is_created {
            parts.push(format!("{after_n} rows"));
            chips.push((format!("{after_n} rows"), CHIP_ADD));
        } else if before_n != after_n {
            let diff = after_n as isize - before_n as isize;
            let txt = if diff > 0 {
                format!("+{diff} rows")
            } else {
                format!("\u{2212}{} rows", diff.unsigned_abs())
            };
            parts.push(txt.clone());
            chips.push((txt, if diff > 0 { CHIP_ADD } else { CHIP_DEL }));
        }
    }

    if let Some(top) = data
        .rows
        .iter()
        .find(|r| r.numeric_delta.is_some() && r.kind == ChangeKind::Modified)
    {
        if let (Some(b), Some(a), Some(d)) =
            (top.numeric_before, top.numeric_after, top.numeric_delta)
        {
            let short_key = top.key.rsplit('.').next().unwrap_or(&top.key);
            parts.push(format!(
                "{short_key}: {} \u{2192} {} ({})",
                format_num(b),
                format_num(a),
                format_signed_num(d)
            ));
        }
    } else if is_created {
        if let Some(top) = data.rows.iter().find(|r| r.numeric_after.is_some()) {
            let short_key = top.key.rsplit('.').next().unwrap_or(&top.key);
            parts.push(format!("{short_key}: {}", top.after));
        }
    }

    let mut key_summary = Vec::new();
    if data.added_keys > 0 {
        let s = format!("+{} {}", data.added_keys, plural(data.added_keys, "key", "keys"));
        key_summary.push(s);
        chips.push((format!("+{}", data.added_keys), CHIP_ADD));
    }
    if data.modified_keys > 0 {
        let s = format!(
            "~{} {}",
            data.modified_keys,
            plural(data.modified_keys, "key", "keys")
        );
        key_summary.push(s);
        chips.push((format!("~{}", data.modified_keys), CHIP_MOD));
    }
    if data.removed_keys > 0 {
        let s = format!(
            "\u{2212}{} {}",
            data.removed_keys,
            plural(data.removed_keys, "key", "keys")
        );
        key_summary.push(s);
        chips.push((format!("\u{2212}{}", data.removed_keys), CHIP_DEL));
    }
    if !key_summary.is_empty() && parts.len() < 2 {
        parts.push(key_summary.join(" \u{00b7} "));
    }

    if chips.len() < 3 {
        chips.push((data.format_label.clone(), CHIP_INFO));
    }

    let headline = if parts.is_empty() {
        if is_created {
            format!("New {} data", data.format_label)
        } else {
            format!("{} updated", data.format_label)
        }
    } else {
        parts.join(" \u{00b7} ")
    };

    (headline, chips)
}

#[allow(clippy::too_many_arguments)]
fn diff_json_values(
    prefix: &str,
    before: Option<&Value>,
    after: Option<&Value>,
    depth: usize,
    rows: &mut Vec<MetricDeltaRow>,
    added_keys: &mut usize,
    removed_keys: &mut usize,
    modified_keys: &mut usize,
) {
    if depth > JSON_DEPTH_CAP || rows.len() >= METRIC_MAX_ROWS * 4 {
        return;
    }

    let label = if prefix.is_empty() {
        "(root)".to_owned()
    } else {
        prefix.to_owned()
    };

    match (before, after) {
        (None, Some(a)) => match a {
            Value::Object(map) if depth < JSON_DEPTH_CAP => {
                for (k, v) in map {
                    let next = join_path(prefix, k);
                    if matches!(v, Value::Object(_) | Value::Array(_)) && depth + 1 < JSON_DEPTH_CAP
                    {
                        diff_json_values(
                            &next,
                            None,
                            Some(v),
                            depth + 1,
                            rows,
                            added_keys,
                            removed_keys,
                            modified_keys,
                        );
                    } else {
                        *added_keys += 1;
                        let (s, num) = format_json_scalar(v);
                        rows.push(make_metric_row(
                            next,
                            String::new(),
                            s,
                            None,
                            num,
                            ChangeKind::Created,
                        ));
                    }
                }
            }
            _ => {
                *added_keys += 1;
                let (s, num) = format_json_scalar(a);
                rows.push(make_metric_row(
                    label,
                    String::new(),
                    s,
                    None,
                    num,
                    ChangeKind::Created,
                ));
            }
        },
        (Some(b), None) => match b {
            Value::Object(map) if depth < JSON_DEPTH_CAP => {
                for (k, v) in map {
                    let next = join_path(prefix, k);
                    if matches!(v, Value::Object(_)) && depth + 1 < JSON_DEPTH_CAP {
                        diff_json_values(
                            &next,
                            Some(v),
                            None,
                            depth + 1,
                            rows,
                            added_keys,
                            removed_keys,
                            modified_keys,
                        );
                    } else {
                        *removed_keys += 1;
                        let (s, num) = format_json_scalar(v);
                        rows.push(make_metric_row(
                            next,
                            s,
                            String::new(),
                            num,
                            None,
                            ChangeKind::Retired,
                        ));
                    }
                }
            }
            _ => {
                *removed_keys += 1;
                let (s, num) = format_json_scalar(b);
                rows.push(make_metric_row(
                    label,
                    s,
                    String::new(),
                    num,
                    None,
                    ChangeKind::Retired,
                ));
            }
        },
        (Some(b), Some(a)) => {
            if b == a {
                return;
            }
            match (b, a) {
                (Value::Object(bm), Value::Object(am)) => {
                    let mut all_keys: BTreeSet<&str> = BTreeSet::new();
                    for k in bm.keys() {
                        all_keys.insert(k.as_str());
                    }
                    for k in am.keys() {
                        all_keys.insert(k.as_str());
                    }
                    for k in all_keys {
                        let next = join_path(prefix, k);
                        diff_json_values(
                            &next,
                            bm.get(k),
                            am.get(k),
                            depth + 1,
                            rows,
                            added_keys,
                            removed_keys,
                            modified_keys,
                        );
                    }
                }
                (Value::Array(ba), Value::Array(aa)) => {
                    if ba.len() != aa.len() {
                        *modified_keys += 1;
                        let len_key = if prefix.is_empty() {
                            "items".to_owned()
                        } else {
                            format!("{prefix}.length")
                        };
                        rows.push(make_metric_row(
                            len_key,
                            ba.len().to_string(),
                            aa.len().to_string(),
                            Some(ba.len() as f64),
                            Some(aa.len() as f64),
                            ChangeKind::Modified,
                        ));
                    }
                    // Try aligning object arrays by common ID key, otherwise compare by index.
                    if let Some(id_key) = find_array_id_key(ba, aa) {
                        let mut b_map: BTreeMap<String, &Value> = BTreeMap::new();
                        let mut a_map: BTreeMap<String, &Value> = BTreeMap::new();
                        for item in ba {
                            if let Some(id) = item.get(id_key).and_then(Value::as_str) {
                                b_map.insert(id.to_owned(), item);
                            }
                        }
                        for item in aa {
                            if let Some(id) = item.get(id_key).and_then(Value::as_str) {
                                a_map.insert(id.to_owned(), item);
                            }
                        }
                        let mut ids: BTreeSet<&str> = BTreeSet::new();
                        for k in b_map.keys() {
                            ids.insert(k.as_str());
                        }
                        for k in a_map.keys() {
                            ids.insert(k.as_str());
                        }
                        for id in ids.into_iter().take(64) {
                            let next = if prefix.is_empty() {
                                format!("[{id}]")
                            } else {
                                format!("{prefix}[{id}]")
                            };
                            diff_json_values(
                                &next,
                                b_map.get(id).copied(),
                                a_map.get(id).copied(),
                                depth + 1,
                                rows,
                                added_keys,
                                removed_keys,
                                modified_keys,
                            );
                        }
                    } else {
                        let max_idx = ba.len().max(aa.len()).min(32);
                        for i in 0..max_idx {
                            let next = if prefix.is_empty() {
                                format!("[{i}]")
                            } else {
                                format!("{prefix}[{i}]")
                            };
                            diff_json_values(
                                &next,
                                ba.get(i),
                                aa.get(i),
                                depth + 1,
                                rows,
                                added_keys,
                                removed_keys,
                                modified_keys,
                            );
                        }
                    }
                }
                (Value::Number(bn), Value::Number(an)) => {
                    let nb = bn.as_f64();
                    let na = an.as_f64();
                    if let (Some(fb), Some(fa)) = (nb, na) {
                        if (fa - fb).abs() <= 1e-12 {
                            return;
                        }
                    }
                    *modified_keys += 1;
                    let sb = nb.map(format_num).unwrap_or_else(|| bn.to_string());
                    let sa = na.map(format_num).unwrap_or_else(|| an.to_string());
                    rows.push(make_metric_row(
                        label,
                        sb,
                        sa,
                        nb,
                        na,
                        ChangeKind::Modified,
                    ));
                }
                _ => {
                    *modified_keys += 1;
                    let (sb, nb) = format_json_scalar(b);
                    let (sa, na) = format_json_scalar(a);
                    rows.push(make_metric_row(
                        label,
                        sb,
                        sa,
                        nb,
                        na,
                        ChangeKind::Modified,
                    ));
                }
            }
        }
        (None, None) => {}
    }
}

fn find_array_id_key(ba: &[Value], aa: &[Value]) -> Option<&'static str> {
    if ba.is_empty() && aa.is_empty() {
        return None;
    }
    for candidate in ["id", "name", "ref", "designator", "key"] {
        let mut seen = HashSet::new();
        let ok_b = ba.iter().all(|v| {
            v.get(candidate)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty() && seen.insert(s))
        });
        if !ok_b {
            continue;
        }
        seen.clear();
        let ok_a = aa.iter().all(|v| {
            v.get(candidate)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty() && seen.insert(s))
        });
        if ok_a {
            return Some(candidate);
        }
    }
    None
}

fn join_path(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

pub(super) fn compute_json_result(ctx: &DeltaComputeContext<'_>) -> DeltaResult {
    let key = ctx.key;
    let prev_bytes = ctx.prev_bytes.as_deref();
    let curr_bytes = &ctx.curr_bytes;
    let curr_val: Value = match serde_json::from_slice(curr_bytes) {
        Ok(v) => v,
        Err(_) => {
            return compute_code_result(key, prev_bytes, curr_bytes, ctx.prev_len, ctx.curr_len);
        }
    };
    let prev_val: Option<Value> = match prev_bytes {
        Some(bytes) => match serde_json::from_slice(bytes) {
            Ok(v) => Some(v),
            Err(_) => {
                return compute_code_result(
                    key,
                    prev_bytes,
                    curr_bytes,
                    ctx.prev_len,
                    ctx.curr_len,
                );
            }
        },
        None => None,
    };

    let mut rows = Vec::new();
    let mut added_keys = 0usize;
    let mut removed_keys = 0usize;
    let mut modified_keys = 0usize;

    let row_delta = match (&prev_val, &curr_val) {
        (Some(Value::Array(ba)), Value::Array(aa)) => Some((ba.len(), aa.len())),
        (None, Value::Array(aa)) => Some((0, aa.len())),
        _ => None,
    };

    diff_json_values(
        "",
        prev_val.as_ref(),
        Some(&curr_val),
        0,
        &mut rows,
        &mut added_keys,
        &mut removed_keys,
        &mut modified_keys,
    );
    prioritize_metric_rows(&mut rows);

    let data = MetricsDeltaData {
        format_label: "JSON".to_owned(),
        added_keys,
        removed_keys,
        modified_keys,
        row_delta,
        rows,
        preview: Some(make_preview_payload(
            ctx,
            DefaultInspectMode::DiffFirst,
            Some("builtin.json_tree"),
            None,
        )),
    };
    let (headline, chips) = build_metrics_headline_and_chips(&data, prev_val.is_none());
    finish_result(key.clone(), headline, chips, DeltaVisual::Metrics(data))
}

#[derive(Default)]
struct RunningStat {
    count: usize,
    sum: f64,
    max: f64,
    last: f64,
}

impl RunningStat {
    fn push(&mut self, v: f64) {
        if !v.is_finite() {
            return;
        }
        if self.count == 0 || v > self.max {
            self.max = v;
        }
        self.count += 1;
        self.sum += v;
        self.last = v;
    }

    fn mean(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.sum / self.count as f64
        }
    }
}

fn scan_jsonl_stats(text: &str) -> (usize, BTreeMap<String, RunningStat>, Option<Value>) {
    let mut count = 0usize;
    let mut stats: BTreeMap<String, RunningStat> = BTreeMap::new();
    let mut last_obj: Option<Value> = None;
    for raw in text.lines().take(JSONL_MAX_LINES) {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        count += 1;
        if let Value::Object(map) = &val {
            for (k, v) in map {
                if let Some(num) = v.as_f64() {
                    stats.entry(k.clone()).or_default().push(num);
                }
            }
        }
        last_obj = Some(val);
    }
    (count, stats, last_obj)
}

fn compute_jsonl_result(ctx: &DeltaComputeContext<'_>) -> DeltaResult {
    let key = ctx.key;
    let prev_bytes = ctx.prev_bytes.as_deref();
    let curr_bytes = &ctx.curr_bytes;
    let Some(curr_text) = decode_text(curr_bytes) else {
        return binary_summary_result(key, ctx.prev_len, ctx.curr_len, None);
    };
    let prev_text = prev_bytes.and_then(decode_text);

    let (curr_n, curr_stats, curr_last) = scan_jsonl_stats(&curr_text);
    let (prev_n, prev_stats, prev_last) = match prev_text.as_deref() {
        Some(t) => scan_jsonl_stats(t),
        None => (0, BTreeMap::new(), None),
    };

    if curr_n == 0 && prev_n == 0 {
        return compute_code_result(key, prev_bytes, curr_bytes, ctx.prev_len, ctx.curr_len);
    }

    let mut rows = Vec::new();
    let mut added_keys = 0usize;
    let mut removed_keys = 0usize;
    let mut modified_keys = 0usize;

    let mut all_cols: BTreeSet<&str> = BTreeSet::new();
    for k in prev_stats.keys() {
        all_cols.insert(k.as_str());
    }
    for k in curr_stats.keys() {
        all_cols.insert(k.as_str());
    }

    for col in all_cols {
        match (prev_stats.get(col), curr_stats.get(col)) {
            (Some(ps), Some(cs)) => {
                if (cs.last - ps.last).abs() > 1e-9 {
                    modified_keys += 1;
                    rows.push(make_metric_row(
                        format!("{col} (last)"),
                        format_num(ps.last),
                        format_num(cs.last),
                        Some(ps.last),
                        Some(cs.last),
                        ChangeKind::Modified,
                    ));
                }
                let pm = ps.mean();
                let cm = cs.mean();
                if (cm - pm).abs() > 1e-9 && (cm - cs.last).abs() > 1e-9 {
                    rows.push(make_metric_row(
                        format!("{col} (mean)"),
                        format_num(pm),
                        format_num(cm),
                        Some(pm),
                        Some(cm),
                        ChangeKind::Modified,
                    ));
                }
            }
            (None, Some(cs)) => {
                added_keys += 1;
                rows.push(make_metric_row(
                    col.to_owned(),
                    String::new(),
                    format_num(cs.last),
                    None,
                    Some(cs.last),
                    ChangeKind::Created,
                ));
            }
            (Some(ps), None) => {
                removed_keys += 1;
                rows.push(make_metric_row(
                    col.to_owned(),
                    format_num(ps.last),
                    String::new(),
                    Some(ps.last),
                    None,
                    ChangeKind::Retired,
                ));
            }
            (None, None) => {}
        }
    }

    if rows.is_empty() {
        if let (Some(pl), Some(cl)) = (prev_last.as_ref(), curr_last.as_ref()) {
            diff_json_values(
                "last",
                Some(pl),
                Some(cl),
                0,
                &mut rows,
                &mut added_keys,
                &mut removed_keys,
                &mut modified_keys,
            );
        }
    }

    prioritize_metric_rows(&mut rows);
    let data = MetricsDeltaData {
        format_label: "JSONL".to_owned(),
        added_keys,
        removed_keys,
        modified_keys,
        row_delta: Some((prev_n, curr_n)),
        rows,
        preview: Some(make_preview_payload(
            ctx,
            DefaultInspectMode::DiffFirst,
            Some("builtin.jsonl"),
            None,
        )),
    };
    let (headline, chips) = build_metrics_headline_and_chips(&data, prev_text.is_none());
    finish_result(key.clone(), headline, chips, DeltaVisual::Metrics(data))
}

struct CsvProfile {
    headers: Vec<String>,
    row_count: usize,
    numeric: BTreeMap<String, RunningStat>,
    non_empty: BTreeMap<String, usize>,
    col_hash: BTreeMap<String, u64>,
    sample_rows: Option<Vec<Vec<String>>>,
}

fn fnv1a64_mix(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn detect_csv_delimiter(bytes: &[u8], default_delim: u8) -> u8 {
    if default_delim == b'\t' {
        return b'\t';
    }
    let first_line = bytes
        .split(|&b| b == b'\n')
        .next()
        .unwrap_or(bytes);
    let commas = first_line.iter().filter(|&&b| b == b',').count();
    let semis = first_line.iter().filter(|&&b| b == b';').count();
    let tabs = first_line.iter().filter(|&&b| b == b'\t').count();
    if tabs > commas && tabs > semis && tabs > 0 {
        b'\t'
    } else if semis > commas && semis > 0 {
        b';'
    } else {
        b','
    }
}

fn profile_csv(bytes: &[u8], default_delim: u8) -> Result<CsvProfile, String> {
    let delim = detect_csv_delimiter(bytes, default_delim);
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let mut rdr = csv::ReaderBuilder::new()
        .delimiter(delim)
        .flexible(true)
        .has_headers(true)
        .from_reader(Cursor::new(body));

    let raw_headers = rdr.headers().map_err(|e| e.to_string())?.clone();
    let mut headers: Vec<String> = Vec::with_capacity(raw_headers.len());
    for (idx, h) in raw_headers.iter().enumerate() {
        let t = h.trim();
        if t.is_empty() {
            headers.push(format!("col_{}", idx + 1));
        } else {
            headers.push(t.to_owned());
        }
    }

    let mut row_count = 0usize;
    let mut numeric: BTreeMap<String, RunningStat> = BTreeMap::new();
    let mut non_empty: BTreeMap<String, usize> = BTreeMap::new();
    let mut col_hash: BTreeMap<String, u64> = BTreeMap::new();
    let mut sample_rows: Option<Vec<Vec<String>>> = Some(Vec::new());

    for rec in rdr.records().take(CSV_MAX_ROWS) {
        let Ok(record) = rec else {
            continue;
        };
        let row_idx = row_count;
        row_count += 1;
        for (i, field) in record.iter().enumerate() {
            let col_name = if let Some(name) = headers.get(i) {
                name.as_str()
            } else {
                continue;
            };
            let trimmed = field.trim();
            let entry = col_hash
                .entry(col_name.to_owned())
                .or_insert(0xcbf2_9ce4_8422_2325);
            *entry = fnv1a64_mix(*entry, &(row_idx as u64).to_le_bytes());
            *entry = fnv1a64_mix(*entry, &[0x1f]);
            *entry = fnv1a64_mix(*entry, trimmed.as_bytes());
            *entry = fnv1a64_mix(*entry, &[0x1e]);

            if trimmed.is_empty() {
                continue;
            }
            *non_empty.entry(col_name.to_owned()).or_insert(0) += 1;
            if let Some(val) = parse_loose_number(trimmed) {
                numeric.entry(col_name.to_owned()).or_default().push(val);
            }
        }
        if let Some(samples) = &mut sample_rows {
            if row_count <= CSV_CELL_DIFF_MAX_ROWS {
                let captured: Vec<String> = record
                    .iter()
                    .take(CSV_CELL_DIFF_MAX_COLS)
                    .map(|f| truncate_str(f.trim(), 120))
                    .collect();
                samples.push(captured);
            } else {
                sample_rows = None;
            }
        }
    }

    // Keep only columns where >= 50% of non-empty values parsed as numeric.
    numeric.retain(|col, stat| {
        let total = non_empty.get(col).copied().unwrap_or(0);
        total > 0 && stat.count * 2 >= total
    });

    Ok(CsvProfile {
        headers,
        row_count,
        numeric,
        non_empty,
        col_hash,
        sample_rows,
    })
}

fn summarize_csv_row(headers: &[String], row: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (idx, val) in row.iter().enumerate() {
        let v = val.trim();
        if v.is_empty() {
            continue;
        }
        if let Some(h) = headers.get(idx) {
            parts.push(format!("{h}={}", truncate_str(v, 28)));
        } else {
            parts.push(truncate_str(v, 28));
        }
        if parts.len() >= 4 {
            break;
        }
    }
    if parts.is_empty() {
        "(empty row)".to_owned()
    } else {
        truncate_str(&parts.join(", "), 96)
    }
}

fn find_csv_key_col(
    aligned_cols: &[(usize, usize, &str, &str)],
    prev_rows: &[Vec<String>],
    curr_rows: &[Vec<String>],
) -> Option<(usize, usize)> {
    const CANDIDATES: &[&str] = &[
        "id",
        "key",
        "ref",
        "designator",
        "refdes",
        "part",
        "mpn",
        "sku",
        "name",
        "symbol",
    ];
    if prev_rows.is_empty() && curr_rows.is_empty() {
        return None;
    }
    for &(pi, ci, _, curr_name) in aligned_cols {
        if pi >= CSV_CELL_DIFF_MAX_COLS || ci >= CSV_CELL_DIFF_MAX_COLS {
            continue;
        }
        if !CANDIDATES
            .iter()
            .any(|cand| curr_name.eq_ignore_ascii_case(cand))
        {
            continue;
        }
        let mut seen: HashSet<&str> = HashSet::with_capacity(prev_rows.len());
        let ok_prev = prev_rows.iter().all(|r| {
            r.get(pi)
                .map(String::as_str)
                .is_some_and(|s| !s.is_empty() && seen.insert(s))
        });
        if !ok_prev {
            continue;
        }
        seen.clear();
        let ok_curr = curr_rows.iter().all(|r| {
            r.get(ci)
                .map(String::as_str)
                .is_some_and(|s| !s.is_empty() && seen.insert(s))
        });
        if ok_curr {
            return Some((pi, ci));
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn compare_csv_row_pair(
    row_label: &str,
    p_row: &[String],
    c_row: &[String],
    aligned_cols: &[(usize, usize, &str, &str)],
    numeric_emitted_cols: &HashSet<String>,
    small_table: bool,
    max_cell_rows: usize,
    modified_cells: &mut usize,
    modified_keys: &mut usize,
    shifted_col_set: &mut HashSet<String>,
    cell_rows_emitted: &mut usize,
    rows: &mut Vec<MetricDeltaRow>,
) {
    for &(pi, ci, _, c_name) in aligned_cols {
        if pi >= CSV_CELL_DIFF_MAX_COLS || ci >= CSV_CELL_DIFF_MAX_COLS {
            continue;
        }
        let bval = p_row.get(pi).map(String::as_str).unwrap_or("");
        let aval = c_row.get(ci).map(String::as_str).unwrap_or("");
        if bval != aval {
            *modified_cells += 1;
            shifted_col_set.insert(c_name.to_owned());
            let covered_by_numeric = numeric_emitted_cols.contains(c_name);
            if !covered_by_numeric {
                *modified_keys += 1;
            }
            if *cell_rows_emitted < max_cell_rows && (!covered_by_numeric || small_table) {
                let nb = parse_loose_number(bval);
                let na = parse_loose_number(aval);
                rows.push(make_metric_row(
                    format!("{row_label}.{c_name}"),
                    bval.to_owned(),
                    aval.to_owned(),
                    nb,
                    na,
                    ChangeKind::Modified,
                ));
                *cell_rows_emitted += 1;
            }
        }
    }
}

fn parse_loose_number(s: &str) -> Option<f64> {
    let trimmed = s.trim().trim_matches('"').trim_matches('\'');
    if trimmed.is_empty() {
        return None;
    }
    let cleaned = trimmed.strip_suffix('%').unwrap_or(trimmed).trim();
    let no_sep: String = if cleaned.contains('_') {
        cleaned.chars().filter(|&c| c != '_').collect()
    } else {
        cleaned.to_owned()
    };
    no_sep.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn compute_csv_result(ctx: &DeltaComputeContext<'_>, delimiter: u8) -> DeltaResult {
    let key = ctx.key;
    let prev_bytes = ctx.prev_bytes.as_deref();
    let curr_bytes = &ctx.curr_bytes;
    let curr = match profile_csv(curr_bytes, delimiter) {
        Ok(p) => p,
        Err(_) => {
            return compute_code_result(key, prev_bytes, curr_bytes, ctx.prev_len, ctx.curr_len);
        }
    };
    let prev = match prev_bytes {
        Some(bytes) => profile_csv(bytes, delimiter).ok(),
        None => None,
    };

    let format_label = if ctx.probe.ext == "tsv" || delimiter == b'\t' {
        "TSV"
    } else {
        "CSV"
    };

    let mut rows = Vec::new();
    let mut added_keys = 0usize;
    let mut removed_keys = 0usize;
    let mut modified_keys = 0usize;
    let mut added_cols = 0usize;
    let mut removed_cols = 0usize;
    let mut renamed_cols = 0usize;
    let mut modified_cells = 0usize;
    let mut shifted_col_set: HashSet<String> = HashSet::new();

    match &prev {
        Some(p) => {
            let prev_set: HashSet<&str> = p.headers.iter().map(String::as_str).collect();
            let curr_set: HashSet<&str> = curr.headers.iter().map(String::as_str).collect();

            // Detect header renames (same column index or identical column content hash).
            let mut renamed_pairs: Vec<(usize, usize, String, String)> = Vec::new();
            let mut renamed_prev_idx: HashSet<usize> = HashSet::new();
            let mut renamed_curr_idx: HashSet<usize> = HashSet::new();

            let shared_hdr_len = p.headers.len().min(curr.headers.len());
            for i in 0..shared_hdr_len {
                let old_h = &p.headers[i];
                let new_h = &curr.headers[i];
                if old_h != new_h
                    && !curr_set.contains(old_h.as_str())
                    && !prev_set.contains(new_h.as_str())
                {
                    renamed_prev_idx.insert(i);
                    renamed_curr_idx.insert(i);
                    renamed_pairs.push((i, i, old_h.clone(), new_h.clone()));
                }
            }
            for (pi, old_h) in p.headers.iter().enumerate() {
                if renamed_prev_idx.contains(&pi) || curr_set.contains(old_h.as_str()) {
                    continue;
                }
                let Some(&ph) = p.col_hash.get(old_h) else {
                    continue;
                };
                if p.non_empty.get(old_h).copied().unwrap_or(0) == 0 {
                    continue;
                }
                if let Some((ci, new_h)) = curr.headers.iter().enumerate().find(|(ci, nh)| {
                    !renamed_curr_idx.contains(ci)
                        && !prev_set.contains(nh.as_str())
                        && curr.col_hash.get(*nh) == Some(&ph)
                        && curr.non_empty.get(*nh).copied().unwrap_or(0) > 0
                }) {
                    renamed_prev_idx.insert(pi);
                    renamed_curr_idx.insert(ci);
                    renamed_pairs.push((pi, ci, old_h.clone(), new_h.clone()));
                }
            }

            for (_, _, old_h, new_h) in &renamed_pairs {
                renamed_cols += 1;
                modified_keys += 1;
                rows.push(make_metric_row(
                    format!("column:{old_h} \u{2192} {new_h}"),
                    old_h.clone(),
                    new_h.clone(),
                    None,
                    None,
                    ChangeKind::Modified,
                ));
            }

            for (ci, h) in curr.headers.iter().enumerate() {
                if !prev_set.contains(h.as_str()) && !renamed_curr_idx.contains(&ci) {
                    added_cols += 1;
                    added_keys += 1;
                    let after_txt = curr
                        .numeric
                        .get(h)
                        .map(|s| format!("mean {}", format_num(s.mean())))
                        .unwrap_or_else(|| {
                            format!("{} values", curr.non_empty.get(h).copied().unwrap_or(0))
                        });
                    rows.push(make_metric_row(
                        format!("column:{h}"),
                        String::new(),
                        after_txt,
                        None,
                        curr.numeric.get(h).map(RunningStat::mean),
                        ChangeKind::Created,
                    ));
                }
            }
            for (pi, h) in p.headers.iter().enumerate() {
                if !curr_set.contains(h.as_str()) && !renamed_prev_idx.contains(&pi) {
                    removed_cols += 1;
                    removed_keys += 1;
                    let before_txt = p
                        .numeric
                        .get(h)
                        .map(|s| format!("mean {}", format_num(s.mean())))
                        .unwrap_or_else(|| {
                            format!("{} values", p.non_empty.get(h).copied().unwrap_or(0))
                        });
                    rows.push(make_metric_row(
                        format!("column:{h}"),
                        before_txt,
                        String::new(),
                        p.numeric.get(h).map(RunningStat::mean),
                        None,
                        ChangeKind::Retired,
                    ));
                }
            }

            // Build aligned (prev_idx, curr_idx, prev_name, curr_name) list across shared + renamed cols.
            let mut prev_first_idx: HashMap<&str, usize> = HashMap::new();
            for (pi, h) in p.headers.iter().enumerate() {
                prev_first_idx.entry(h.as_str()).or_insert(pi);
            }
            let mut seen_curr_aligned: HashSet<&str> = HashSet::new();
            let mut aligned_cols: Vec<(usize, usize, &str, &str)> = Vec::new();
            for (ci, h) in curr.headers.iter().enumerate() {
                if let Some(&pi) = prev_first_idx.get(h.as_str()) {
                    if seen_curr_aligned.insert(h.as_str()) {
                        aligned_cols.push((pi, ci, h.as_str(), h.as_str()));
                    }
                }
            }
            for (pi, ci, old_h, new_h) in &renamed_pairs {
                if seen_curr_aligned.insert(new_h.as_str()) {
                    aligned_cols.push((*pi, *ci, old_h.as_str(), new_h.as_str()));
                }
            }

            // Numeric summary deltas for numeric columns.
            let mut numeric_emitted_cols: HashSet<String> = HashSet::new();
            for &(_, _, p_name, c_name) in &aligned_cols {
                if let (Some(ps), Some(cs)) = (p.numeric.get(p_name), curr.numeric.get(c_name)) {
                    let pm = ps.mean();
                    let cm = cs.mean();
                    let mean_changed = (cm - pm).abs() > 1e-9;
                    let max_changed = (cs.max - ps.max).abs() > 1e-9;
                    if mean_changed || max_changed {
                        shifted_col_set.insert(c_name.to_owned());
                        numeric_emitted_cols.insert(c_name.to_owned());
                        modified_keys += 1;
                    }
                    if mean_changed {
                        rows.push(make_metric_row(
                            format!("{c_name} (mean)"),
                            format_num(pm),
                            format_num(cm),
                            Some(pm),
                            Some(cm),
                            ChangeKind::Modified,
                        ));
                    }
                    if max_changed && (cs.max - cm).abs() > 1e-9 {
                        rows.push(make_metric_row(
                            format!("{c_name} (max)"),
                            format_num(ps.max),
                            format_num(cs.max),
                            Some(ps.max),
                            Some(cs.max),
                            ChangeKind::Modified,
                        ));
                    }
                }
            }

            // Exact row/cell diff when bounded sample rows are available on both sides.
            if let (Some(p_rows), Some(c_rows)) =
                (p.sample_rows.as_ref(), curr.sample_rows.as_ref())
            {
                let mut cell_rows_emitted = 0usize;
                let max_cell_rows = METRIC_MAX_ROWS * 2;
                let small_table = curr.row_count <= 200 && p.row_count <= 200;

                if let Some((p_ki, c_ki)) = find_csv_key_col(&aligned_cols, p_rows, c_rows) {
                    let prev_by_key: HashMap<&str, &[String]> = p_rows
                        .iter()
                        .filter_map(|r| r.get(p_ki).map(|k| (k.as_str(), r.as_slice())))
                        .collect();
                    let curr_keys: HashSet<&str> = c_rows
                        .iter()
                        .filter_map(|r| r.get(c_ki).map(String::as_str))
                        .collect();

                    for c_row in c_rows {
                        let k = c_row.get(c_ki).map(String::as_str).unwrap_or("");
                        if let Some(&p_row) = prev_by_key.get(k) {
                            compare_csv_row_pair(
                                k,
                                p_row,
                                c_row,
                                &aligned_cols,
                                &numeric_emitted_cols,
                                small_table,
                                max_cell_rows,
                                &mut modified_cells,
                                &mut modified_keys,
                                &mut shifted_col_set,
                                &mut cell_rows_emitted,
                                &mut rows,
                            );
                        } else {
                            added_keys += 1;
                            if cell_rows_emitted < max_cell_rows {
                                rows.push(make_metric_row(
                                    format!("row:{k}"),
                                    String::new(),
                                    summarize_csv_row(&curr.headers, c_row),
                                    None,
                                    None,
                                    ChangeKind::Created,
                                ));
                                cell_rows_emitted += 1;
                            }
                        }
                    }
                    for p_row in p_rows {
                        let k = p_row.get(p_ki).map(String::as_str).unwrap_or("");
                        if !curr_keys.contains(k) {
                            removed_keys += 1;
                            if cell_rows_emitted < max_cell_rows {
                                rows.push(make_metric_row(
                                    format!("row:{k}"),
                                    summarize_csv_row(&p.headers, p_row),
                                    String::new(),
                                    None,
                                    None,
                                    ChangeKind::Retired,
                                ));
                                cell_rows_emitted += 1;
                            }
                        }
                    }
                } else {
                    let shared_rows = p_rows.len().min(c_rows.len());
                    for r in 0..shared_rows {
                        let row_label = format!("row #{}", r + 1);
                        compare_csv_row_pair(
                            &row_label,
                            &p_rows[r],
                            &c_rows[r],
                            &aligned_cols,
                            &numeric_emitted_cols,
                            small_table,
                            max_cell_rows,
                            &mut modified_cells,
                            &mut modified_keys,
                            &mut shifted_col_set,
                            &mut cell_rows_emitted,
                            &mut rows,
                        );
                    }
                    for (idx, c_row) in c_rows.iter().enumerate().skip(shared_rows) {
                        added_keys += 1;
                        if cell_rows_emitted < max_cell_rows {
                            rows.push(make_metric_row(
                                format!("row #{}", idx + 1),
                                String::new(),
                                summarize_csv_row(&curr.headers, c_row),
                                None,
                                None,
                                ChangeKind::Created,
                            ));
                            cell_rows_emitted += 1;
                        }
                    }
                    for (idx, p_row) in p_rows.iter().enumerate().skip(shared_rows) {
                        removed_keys += 1;
                        if cell_rows_emitted < max_cell_rows {
                            rows.push(make_metric_row(
                                format!("row #{}", idx + 1),
                                summarize_csv_row(&p.headers, p_row),
                                String::new(),
                                None,
                                None,
                                ChangeKind::Retired,
                            ));
                            cell_rows_emitted += 1;
                        }
                    }
                }
            } else {
                // Large-CSV fallback (> 4,000 rows): detect any string/text edits via per-column hash.
                for &(_, _, p_name, c_name) in &aligned_cols {
                    if numeric_emitted_cols.contains(c_name) {
                        continue;
                    }
                    if p.col_hash.get(p_name) != curr.col_hash.get(c_name) {
                        shifted_col_set.insert(c_name.to_owned());
                        modified_keys += 1;
                        let p_ne = p.non_empty.get(p_name).copied().unwrap_or(0);
                        let c_ne = curr.non_empty.get(c_name).copied().unwrap_or(0);
                        rows.push(make_metric_row(
                            format!("column:{c_name} (text values)"),
                            format!("{p_ne} values"),
                            format!("{c_ne} values"),
                            None,
                            None,
                            ChangeKind::Modified,
                        ));
                    }
                }
            }
        }
        None => {
            for h in &curr.headers {
                added_cols += 1;
                added_keys += 1;
                if let Some(cs) = curr.numeric.get(h) {
                    rows.push(make_metric_row(
                        format!("{h} (mean)"),
                        String::new(),
                        format_num(cs.mean()),
                        None,
                        Some(cs.mean()),
                        ChangeKind::Created,
                    ));
                } else {
                    rows.push(make_metric_row(
                        format!("column:{h}"),
                        String::new(),
                        format!("{} values", curr.non_empty.get(h).copied().unwrap_or(0)),
                        None,
                        None,
                        ChangeKind::Created,
                    ));
                }
            }
        }
    }

    let shifted_cols = shifted_col_set.len();
    prioritize_metric_rows(&mut rows);
    let prev_rows = prev.as_ref().map(|p| p.row_count).unwrap_or(0);
    let data = MetricsDeltaData {
        format_label: format_label.to_owned(),
        added_keys,
        removed_keys,
        modified_keys,
        row_delta: Some((prev_rows, curr.row_count)),
        rows,
        preview: Some(make_preview_payload(
            ctx,
            DefaultInspectMode::DiffFirst,
            Some("builtin.csv_table"),
            None,
        )),
    };

    let mut chips = Vec::new();
    let headline = if prev.is_none() {
        chips.push((format!("{} rows", curr.row_count), CHIP_ADD));
        chips.push((format!("{} cols", curr.headers.len()), CHIP_INFO));
        format!(
            "New {format_label} \u{00b7} {} rows \u{00b7} {} columns",
            curr.row_count,
            curr.headers.len()
        )
    } else {
        let mut parts = Vec::new();
        let row_diff = curr.row_count as isize - prev_rows as isize;
        if row_diff != 0 {
            let txt = if row_diff > 0 {
                format!(
                    "+{row_diff} {}",
                    plural(row_diff.unsigned_abs(), "row", "rows")
                )
            } else {
                format!(
                    "\u{2212}{} {}",
                    row_diff.unsigned_abs(),
                    plural(row_diff.unsigned_abs(), "row", "rows")
                )
            };
            chips.push((txt.clone(), if row_diff > 0 { CHIP_ADD } else { CHIP_DEL }));
            parts.push(txt);
        }
        if modified_cells > 0 {
            let txt = format!(
                "~{modified_cells} {}",
                plural(modified_cells, "cell", "cells")
            );
            chips.push((txt.clone(), CHIP_MOD));
            parts.push(txt);
        } else if shifted_cols > 0 {
            let txt = format!(
                "{shifted_cols} {} shifted",
                plural(shifted_cols, "column", "columns")
            );
            chips.push((format!("~{shifted_cols} cols"), CHIP_MOD));
            parts.push(txt);
        }
        if renamed_cols > 0 {
            let txt = format!(
                "~{renamed_cols} renamed {}",
                plural(renamed_cols, "col", "cols")
            );
            chips.push((format!("~{renamed_cols} renamed"), CHIP_MOD));
            parts.push(txt);
        }
        if added_cols > 0 {
            let txt = format!("+{added_cols} {}", plural(added_cols, "col", "cols"));
            chips.push((txt.clone(), CHIP_ADD));
            parts.push(txt);
        }
        if removed_cols > 0 {
            let txt = format!(
                "\u{2212}{removed_cols} {}",
                plural(removed_cols, "col", "cols")
            );
            chips.push((txt.clone(), CHIP_DEL));
            parts.push(txt);
        }
        if chips.is_empty() {
            chips.push((format_label.to_owned(), CHIP_INFO));
        }
        if parts.is_empty() {
            format!("{format_label} values updated \u{00b7} {} rows", curr.row_count)
        } else {
            parts.join(" \u{00b7} ")
        }
    };

    finish_result(key.clone(), headline, chips, DeltaVisual::Metrics(data))
}

#[derive(Clone, Copy)]
enum KvSyntax {
    Yaml,
    Toml,
}

const MAX_YAML_DEPTH: usize = 32;
const MAX_KV_ENTRIES: usize = 16_000;

fn join_yaml_stack(stack: &[(usize, String)], extra: Option<&str>) -> String {
    let mut cap: usize = stack.iter().map(|(_, s)| s.len() + 1).sum();
    if let Some(e) = extra {
        cap = cap.saturating_add(e.len() + 1);
    }
    let mut buf = String::with_capacity(cap);
    for (_, seg) in stack {
        if !buf.is_empty() {
            buf.push('.');
        }
        buf.push_str(seg);
    }
    if let Some(e) = extra {
        if !buf.is_empty() {
            buf.push('.');
        }
        buf.push_str(e);
    }
    buf
}

fn parse_kv_map(text: &str, syntax: KvSyntax) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    match syntax {
        KvSyntax::Toml => {
            let mut section = String::new();
            for raw in text.lines() {
                if out.len() >= MAX_KV_ENTRIES {
                    break;
                }
                let line = strip_hash_comment(raw).trim();
                if line.is_empty() {
                    continue;
                }
                if line.starts_with("[[") && line.ends_with("]]") {
                    section = line[2..line.len() - 2].trim().to_owned();
                    continue;
                }
                if line.starts_with('[') && line.ends_with(']') {
                    section = line[1..line.len() - 1].trim().to_owned();
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    let key_part = k.trim().trim_matches('"').trim_matches('\'');
                    let val_part = v.trim().trim_matches('"').trim_matches('\'');
                    if !key_part.is_empty() {
                        let full = join_path(&section, key_part);
                        out.insert(full, val_part.to_owned());
                    }
                }
            }
        }
        KvSyntax::Yaml => {
            let mut stack: Vec<(usize, String)> = Vec::new();
            let mut list_counts: HashMap<String, usize> = HashMap::new();
            for raw in text.lines() {
                if out.len() >= MAX_KV_ENTRIES {
                    break;
                }
                let stripped = strip_hash_comment(raw);
                let trimmed = stripped.trim();
                if trimmed.is_empty() || trimmed == "---" || trimmed == "..." {
                    continue;
                }
                let indent = stripped.bytes().take_while(|&b| b == b' ').count();
                if let Some(item_rest) = trimmed.strip_prefix("- ") {
                    while stack.last().is_some_and(|(ind, _)| *ind >= indent) {
                        stack.pop();
                    }
                    let prefix = join_yaml_stack(&stack, None);
                    let idx = {
                        let c = list_counts.entry(prefix.clone()).or_insert(0);
                        let cur = *c;
                        *c += 1;
                        cur
                    };
                    let item_seg = format!("[{idx}]");
                    let item_path = if prefix.is_empty() {
                        item_seg.clone()
                    } else {
                        let mut p = String::with_capacity(prefix.len() + item_seg.len());
                        p.push_str(&prefix);
                        p.push_str(&item_seg);
                        p
                    };
                    let item_trimmed = item_rest.trim();
                    if let Some((k, v)) = item_trimmed.split_once(':') {
                        let key_part = k.trim().trim_matches('"').trim_matches('\'');
                        if !key_part.is_empty() && !key_part.contains(' ') {
                            let val_part = v.trim().trim_matches('"').trim_matches('\'');
                            if stack.len() < MAX_YAML_DEPTH {
                                stack.push((indent, item_seg));
                            }
                            if val_part.is_empty() {
                                if stack.len() < MAX_YAML_DEPTH {
                                    stack.push((indent.saturating_add(2), key_part.to_owned()));
                                }
                            } else {
                                let full = join_path(&item_path, key_part);
                                out.insert(full, val_part.to_owned());
                            }
                            continue;
                        }
                    }
                    let scalar = item_trimmed.trim_matches('"').trim_matches('\'');
                    if !scalar.is_empty() {
                        out.insert(item_path, scalar.to_owned());
                    }
                    continue;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    let key_part = k.trim().trim_matches('"').trim_matches('\'');
                    if key_part.is_empty() || key_part.contains(' ') {
                        continue;
                    }
                    let val_part = v.trim().trim_matches('"').trim_matches('\'');
                    while stack.last().is_some_and(|(ind, _)| *ind >= indent) {
                        stack.pop();
                    }
                    if val_part.is_empty() {
                        if stack.len() < MAX_YAML_DEPTH {
                            stack.push((indent, key_part.to_owned()));
                        }
                    } else {
                        let full = join_yaml_stack(&stack, Some(key_part));
                        out.insert(full, val_part.to_owned());
                    }
                }
            }
        }
    }
    out
}

fn strip_hash_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn diff_kv_maps(
    format_label: &str,
    prev: Option<&BTreeMap<String, String>>,
    curr: &BTreeMap<String, String>,
) -> MetricsDeltaData {
    let mut rows = Vec::new();
    let mut added_keys = 0usize;
    let mut removed_keys = 0usize;
    let mut modified_keys = 0usize;

    let mut all_keys: BTreeSet<&str> = BTreeSet::new();
    if let Some(pm) = prev {
        for k in pm.keys() {
            all_keys.insert(k.as_str());
        }
    }
    for k in curr.keys() {
        all_keys.insert(k.as_str());
    }

    let max_collected_rows = METRIC_MAX_ROWS * 4;
    for k in all_keys {
        let bv = prev.and_then(|m| m.get(k));
        let av = curr.get(k);
        match (bv, av) {
            (None, Some(a)) => {
                added_keys += 1;
                if rows.len() < max_collected_rows {
                    let na = parse_loose_number(a);
                    rows.push(make_metric_row(
                        k.to_owned(),
                        String::new(),
                        truncate_str(a, 72),
                        None,
                        na,
                        ChangeKind::Created,
                    ));
                }
            }
            (Some(b), None) => {
                removed_keys += 1;
                if rows.len() < max_collected_rows {
                    let nb = parse_loose_number(b);
                    rows.push(make_metric_row(
                        k.to_owned(),
                        truncate_str(b, 72),
                        String::new(),
                        nb,
                        None,
                        ChangeKind::Retired,
                    ));
                }
            }
            (Some(b), Some(a)) if b != a => {
                let nb = parse_loose_number(b);
                let na = parse_loose_number(a);
                if let (Some(fb), Some(fa)) = (nb, na) {
                    if (fa - fb).abs() <= 1e-12 {
                        continue;
                    }
                }
                modified_keys += 1;
                if rows.len() < max_collected_rows {
                    rows.push(make_metric_row(
                        k.to_owned(),
                        truncate_str(b, 72),
                        truncate_str(a, 72),
                        nb,
                        na,
                        ChangeKind::Modified,
                    ));
                }
            }
            _ => {}
        }
    }

    prioritize_metric_rows(&mut rows);
    MetricsDeltaData {
        format_label: format_label.to_owned(),
        added_keys,
        removed_keys,
        modified_keys,
        row_delta: None,
        rows,
        preview: None,
    }
}

fn compute_kv_structured_result(
    ctx: &DeltaComputeContext<'_>,
    format_label: &str,
    syntax: KvSyntax,
) -> DeltaResult {
    let key = ctx.key;
    let prev_bytes = ctx.prev_bytes.as_deref();
    let curr_bytes = &ctx.curr_bytes;
    let Some(curr_text) = decode_text(curr_bytes) else {
        return binary_summary_result(key, ctx.prev_len, ctx.curr_len, None);
    };
    let prev_text = prev_bytes.and_then(decode_text);

    let curr_map = parse_kv_map(&curr_text, syntax);
    let prev_map = prev_text.as_deref().map(|t| parse_kv_map(t, syntax));

    if curr_map.is_empty() && prev_map.as_ref().is_none_or(BTreeMap::is_empty) {
        return compute_code_result(key, prev_bytes, curr_bytes, ctx.prev_len, ctx.curr_len);
    }

    let mut data = diff_kv_maps(format_label, prev_map.as_ref(), &curr_map);
    data.preview = Some(make_preview_payload(
        ctx,
        DefaultInspectMode::DiffFirst,
        Some("builtin.config_outline"),
        None,
    ));
    let (headline, chips) = build_metrics_headline_and_chips(&data, prev_map.is_none());
    finish_result(key.clone(), headline, chips, DeltaVisual::Metrics(data))
}

fn parse_kicad_report_metrics(text: &str) -> BTreeMap<String, f64> {
    let mut metrics: BTreeMap<String, f64> = BTreeMap::new();
    let mut errors: usize = 0;
    let mut warnings: usize = 0;
    let mut unconnected: usize = 0;
    let mut rule_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut saw_drc_header = false;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let lc = line.to_ascii_lowercase();

        // KiCad summary banners like "** Found 18 DRC violations **" or "** Found 4 unconnected pads **"
        if lc.starts_with("** found ") {
            saw_drc_header = true;
            if let Some(n) = extract_first_u64(line) {
                if lc.contains("unconnected") {
                    metrics.insert("unconnected".to_owned(), n as f64);
                } else if lc.contains("footprint") {
                    metrics.insert("footprint_errors".to_owned(), n as f64);
                } else if lc.contains("drc") {
                    metrics.insert("drc_violations".to_owned(), n as f64);
                } else if lc.contains("erc") {
                    metrics.insert("erc_violations".to_owned(), n as f64);
                } else if lc.contains("violation") || lc.contains("error") {
                    metrics.insert("violations".to_owned(), n as f64);
                }
            }
            continue;
        }

        // KiCad ERC/DRC summary lines like "Errors 3" / "Warnings 5" / "Total 8"
        if lc.starts_with("errors ") || lc.starts_with("errors:") {
            if let Some(n) = extract_first_u64(line) {
                saw_drc_header = true;
                metrics.insert("errors".to_owned(), n as f64);
                continue;
            }
        }
        if lc.starts_with("warnings ") || lc.starts_with("warnings:") {
            if let Some(n) = extract_first_u64(line) {
                saw_drc_header = true;
                metrics.insert("warnings".to_owned(), n as f64);
                continue;
            }
        }

        // Individual violation entries: "[clearance]: Clearance violation ..." / "Severity: error"
        if line.starts_with('[') {
            if let Some(end) = line.find(']') {
                let rule = line[1..end].trim();
                if !rule.is_empty() && rule.len() <= 48 && !rule.contains(' ') {
                    saw_drc_header = true;
                    *rule_counts.entry(rule.to_owned()).or_insert(0) += 1;
                    if rule.to_ascii_lowercase().contains("unconnected") {
                        unconnected += 1;
                    }
                }
            }
        }

        if lc.contains("severity: error") || lc.starts_with("errtype(") {
            saw_drc_header = true;
            errors += 1;
        } else if lc.contains("severity: warning") {
            saw_drc_header = true;
            warnings += 1;
        } else if lc.contains("unconnected") && !lc.starts_with("**") {
            unconnected += 1;
        }
    }

    if saw_drc_header {
        metrics.entry("errors".to_owned()).or_insert(errors as f64);
        metrics
            .entry("warnings".to_owned())
            .or_insert(warnings as f64);
        if unconnected > 0 || metrics.contains_key("unconnected") {
            metrics
                .entry("unconnected".to_owned())
                .or_insert(unconnected as f64);
        }
        for (rule, cnt) in rule_counts {
            metrics.insert(format!("rule.{rule}"), cnt as f64);
        }
    } else {
        // Fallback: count Error/Warning/Unconnected occurrences or key: value numeric lines.
        for raw in text.lines() {
            let line = raw.trim();
            let lc = line.to_ascii_lowercase();
            if lc.contains("error") {
                errors += 1;
            }
            if lc.contains("warning") {
                warnings += 1;
            }
            if lc.contains("unconnected") {
                unconnected += 1;
            }
            if let Some((k, v)) = line.split_once(':').or_else(|| line.split_once('=')) {
                let kt = k.trim();
                if !kt.is_empty() && kt.len() <= 48 {
                    if let Some(num) = parse_loose_number(v) {
                        metrics.insert(kt.to_owned(), num);
                    }
                }
            }
        }
        if errors > 0 || warnings > 0 || unconnected > 0 {
            metrics.insert("errors".to_owned(), errors as f64);
            metrics.insert("warnings".to_owned(), warnings as f64);
            if unconnected > 0 {
                metrics.insert("unconnected".to_owned(), unconnected as f64);
            }
        }
    }

    metrics
}

fn extract_first_u64(s: &str) -> Option<u64> {
    let mut start = None;
    for (i, ch) in s.char_indices() {
        if ch.is_ascii_digit() {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(st) = start {
            return s[st..i].parse::<u64>().ok();
        }
    }
    start.and_then(|st| s[st..].parse::<u64>().ok())
}

fn compute_report_result(ctx: &DeltaComputeContext<'_>) -> DeltaResult {
    let key = ctx.key;
    let prev_bytes = ctx.prev_bytes.as_deref();
    let curr_bytes = &ctx.curr_bytes;
    let Some(curr_text) = decode_text(curr_bytes) else {
        return binary_summary_result(key, ctx.prev_len, ctx.curr_len, None);
    };
    let prev_text = prev_bytes.and_then(decode_text);

    let curr_metrics = parse_kicad_report_metrics(&curr_text);
    let prev_metrics = prev_text.as_deref().map(parse_kicad_report_metrics);

    if curr_metrics.is_empty() && prev_metrics.as_ref().is_none_or(BTreeMap::is_empty) {
        return compute_code_result(key, prev_bytes, curr_bytes, ctx.prev_len, ctx.curr_len);
    }

    let mut rows = Vec::new();
    let mut added_keys = 0usize;
    let mut removed_keys = 0usize;
    let mut modified_keys = 0usize;

    let mut all_keys: BTreeSet<&str> = BTreeSet::new();
    if let Some(pm) = &prev_metrics {
        for k in pm.keys() {
            all_keys.insert(k.as_str());
        }
    }
    for k in curr_metrics.keys() {
        all_keys.insert(k.as_str());
    }

    for k in all_keys {
        let bv = prev_metrics.as_ref().and_then(|m| m.get(k).copied());
        let av = curr_metrics.get(k).copied();
        match (bv, av) {
            (Some(b), Some(a)) if (a - b).abs() > 1e-9 => {
                modified_keys += 1;
                rows.push(make_metric_row(
                    k.to_owned(),
                    format_num(b),
                    format_num(a),
                    Some(b),
                    Some(a),
                    ChangeKind::Modified,
                ));
            }
            (None, Some(a)) => {
                if prev_metrics.is_some() && a.abs() > 1e-9 {
                    modified_keys += 1;
                    rows.push(make_metric_row(
                        k.to_owned(),
                        "0".to_owned(),
                        format_num(a),
                        Some(0.0),
                        Some(a),
                        ChangeKind::Modified,
                    ));
                } else if prev_metrics.is_none() {
                    added_keys += 1;
                    rows.push(make_metric_row(
                        k.to_owned(),
                        String::new(),
                        format_num(a),
                        None,
                        Some(a),
                        ChangeKind::Created,
                    ));
                }
            }
            (Some(b), None) if b.abs() > 1e-9 => {
                removed_keys += 1;
                rows.push(make_metric_row(
                    k.to_owned(),
                    format_num(b),
                    "0".to_owned(),
                    Some(b),
                    Some(0.0),
                    ChangeKind::Modified,
                ));
            }
            _ => {}
        }
    }

    prioritize_metric_rows(&mut rows);
    let data = MetricsDeltaData {
        format_label: "Report".to_owned(),
        added_keys,
        removed_keys,
        modified_keys,
        row_delta: None,
        rows,
        preview: Some(make_preview_payload(
            ctx,
            DefaultInspectMode::DiffFirst,
            Some("builtin.config_outline"),
            None,
        )),
    };
    let (headline, chips) = build_metrics_headline_and_chips(&data, prev_metrics.is_none());
    finish_result(key.clone(), headline, chips, DeltaVisual::Metrics(data))
}

struct XmlSummary {
    elements: usize,
    attributes: usize,
    tag_counts: BTreeMap<String, usize>,
    values: BTreeMap<String, String>,
    values_truncated: bool,
}

fn xml_identity_attr<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
) -> Option<(&'static str, &'a str)> {
    for candidate in ["id", "name", "key", "ref", "code"] {
        if let Some(val) = node.attribute(candidate) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && trimmed.len() <= 48 {
                return Some((candidate, trimmed));
            }
        }
    }
    None
}

fn collect_xml_values(
    parent: roxmltree::Node<'_, '_>,
    prefix: &str,
    depth: usize,
    out: &mut BTreeMap<String, String>,
    truncated: &mut bool,
) {
    if depth > JSON_DEPTH_CAP {
        return;
    }
    let mut tag_totals: HashMap<&str, usize> = HashMap::new();
    for child in parent.children().filter(|n| n.is_element()) {
        *tag_totals.entry(child.tag_name().name()).or_insert(0) += 1;
    }
    let mut tag_seen: HashMap<&str, usize> = HashMap::new();
    let mut seg_seen: HashMap<String, usize> = HashMap::new();

    for child in parent.children().filter(|n| n.is_element()) {
        if out.len() >= XML_MAX_LEAF_ENTRIES {
            *truncated = true;
            return;
        }
        let tag = child.tag_name().name();
        let ord = {
            let c = tag_seen.entry(tag).or_insert(0);
            *c += 1;
            *c
        };
        let base_seg = if let Some((attr_k, attr_v)) = xml_identity_attr(child) {
            format!("{tag}[@{attr_k}=\"{attr_v}\"]")
        } else if tag_totals.get(tag).copied().unwrap_or(0) > 1 {
            format!("{tag}[{ord}]")
        } else {
            tag.to_owned()
        };
        let seg_cnt = {
            let c = seg_seen.entry(base_seg.clone()).or_insert(0);
            *c += 1;
            *c
        };
        let seg = if seg_cnt == 1 {
            base_seg
        } else {
            format!("{base_seg}[{seg_cnt}]")
        };

        let path = if prefix.is_empty() {
            seg
        } else {
            format!("{prefix}/{seg}")
        };

        for attr in child.attributes() {
            if out.len() >= XML_MAX_LEAF_ENTRIES {
                *truncated = true;
                return;
            }
            let key = format!("{path}/@{}", attr.name());
            out.insert(key, truncate_str(attr.value().trim(), 160));
        }

        let mut text_parts: Vec<&str> = Vec::new();
        for sub in child.children() {
            if sub.is_text() {
                if let Some(t) = sub.text() {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        text_parts.push(trimmed);
                    }
                }
            }
        }
        if !text_parts.is_empty() {
            if out.len() >= XML_MAX_LEAF_ENTRIES {
                *truncated = true;
                return;
            }
            let joined = text_parts.join(" ");
            out.insert(path.clone(), truncate_str(&joined, 160));
        }

        collect_xml_values(child, &path, depth + 1, out, truncated);
    }
}

fn summarize_xml(text: &str) -> Result<XmlSummary, String> {
    let doc = roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: 500_000,
        },
    )
    .map_err(|e| e.to_string())?;

    let mut elements = 0usize;
    let mut attributes = 0usize;
    let mut tag_counts: BTreeMap<String, usize> = BTreeMap::new();

    for node in doc.descendants() {
        if node.is_element() {
            elements += 1;
            attributes += node.attributes().len();
            *tag_counts
                .entry(node.tag_name().name().to_owned())
                .or_insert(0) += 1;
        }
    }

    let mut values: BTreeMap<String, String> = BTreeMap::new();
    let mut values_truncated = false;
    collect_xml_values(doc.root(), "", 0, &mut values, &mut values_truncated);

    Ok(XmlSummary {
        elements,
        attributes,
        tag_counts,
        values,
        values_truncated,
    })
}

fn compute_xml_result(ctx: &DeltaComputeContext<'_>) -> DeltaResult {
    let key = ctx.key;
    let prev_bytes = ctx.prev_bytes.as_deref();
    let curr_bytes = &ctx.curr_bytes;
    let Some(curr_text) = decode_text(curr_bytes) else {
        return binary_summary_result(key, ctx.prev_len, ctx.curr_len, None);
    };
    let Ok(curr) = summarize_xml(&curr_text) else {
        return compute_code_result(key, prev_bytes, curr_bytes, ctx.prev_len, ctx.curr_len);
    };
    let prev = prev_bytes
        .and_then(decode_text)
        .and_then(|t| summarize_xml(&t).ok());

    let mut rows = Vec::new();
    let mut added_keys = 0usize;
    let mut removed_keys = 0usize;
    let mut modified_keys = 0usize;

    let prev_elems = prev.as_ref().map(|p| p.elements).unwrap_or(0);
    let prev_attrs = prev.as_ref().map(|p| p.attributes).unwrap_or(0);

    // Diff flattened element text & attribute values first so text/attribute edits are never missed.
    let mut all_paths: BTreeSet<&str> = BTreeSet::new();
    if let Some(p) = &prev {
        for path in p.values.keys() {
            all_paths.insert(path.as_str());
        }
    }
    for path in curr.values.keys() {
        all_paths.insert(path.as_str());
    }

    for path in all_paths {
        let bv = prev.as_ref().and_then(|p| p.values.get(path));
        let av = curr.values.get(path);
        match (bv, av) {
            (None, Some(a)) => {
                added_keys += 1;
                let na = parse_loose_number(a);
                rows.push(make_metric_row(
                    path.to_owned(),
                    String::new(),
                    truncate_str(a, 72),
                    None,
                    na,
                    ChangeKind::Created,
                ));
            }
            (Some(b), None) => {
                removed_keys += 1;
                let nb = parse_loose_number(b);
                rows.push(make_metric_row(
                    path.to_owned(),
                    truncate_str(b, 72),
                    String::new(),
                    nb,
                    None,
                    ChangeKind::Retired,
                ));
            }
            (Some(b), Some(a)) if b != a => {
                let nb = parse_loose_number(b);
                let na = parse_loose_number(a);
                if let (Some(fb), Some(fa)) = (nb, na) {
                    if (fa - fb).abs() <= 1e-12 {
                        continue;
                    }
                }
                modified_keys += 1;
                rows.push(make_metric_row(
                    path.to_owned(),
                    truncate_str(b, 72),
                    truncate_str(a, 72),
                    nb,
                    na,
                    ChangeKind::Modified,
                ));
            }
            _ => {}
        }
    }

    // Include structural element/attribute/tag counts when leaf capture truncated or produced no rows.
    let need_structural = rows.is_empty()
        || curr.values_truncated
        || prev.as_ref().is_some_and(|p| p.values_truncated);
    if need_structural {
        if prev.is_none() || prev_elems != curr.elements {
            rows.push(make_metric_row(
                "elements".to_owned(),
                if prev.is_some() {
                    prev_elems.to_string()
                } else {
                    String::new()
                },
                curr.elements.to_string(),
                prev.as_ref().map(|_| prev_elems as f64),
                Some(curr.elements as f64),
                if prev.is_some() {
                    ChangeKind::Modified
                } else {
                    ChangeKind::Created
                },
            ));
        }
        if prev.is_none() || prev_attrs != curr.attributes {
            rows.push(make_metric_row(
                "attributes".to_owned(),
                if prev.is_some() {
                    prev_attrs.to_string()
                } else {
                    String::new()
                },
                curr.attributes.to_string(),
                prev.as_ref().map(|_| prev_attrs as f64),
                Some(curr.attributes as f64),
                if prev.is_some() {
                    ChangeKind::Modified
                } else {
                    ChangeKind::Created
                },
            ));
        }

        let mut all_tags: BTreeSet<&str> = BTreeSet::new();
        if let Some(p) = &prev {
            for t in p.tag_counts.keys() {
                all_tags.insert(t.as_str());
            }
        }
        for t in curr.tag_counts.keys() {
            all_tags.insert(t.as_str());
        }

        for tag in all_tags {
            let b = prev.as_ref().and_then(|p| p.tag_counts.get(tag).copied());
            let a = curr.tag_counts.get(tag).copied();
            match (b, a) {
                (None, Some(n)) => {
                    if rows.len() < METRIC_MAX_ROWS * 2 {
                        rows.push(make_metric_row(
                            format!("<{tag}>"),
                            String::new(),
                            n.to_string(),
                            None,
                            Some(n as f64),
                            ChangeKind::Created,
                        ));
                    }
                    if added_keys == 0 {
                        added_keys += 1;
                    }
                }
                (Some(n), None) => {
                    if rows.len() < METRIC_MAX_ROWS * 2 {
                        rows.push(make_metric_row(
                            format!("<{tag}>"),
                            n.to_string(),
                            String::new(),
                            Some(n as f64),
                            None,
                            ChangeKind::Retired,
                        ));
                    }
                    if removed_keys == 0 {
                        removed_keys += 1;
                    }
                }
                (Some(bn), Some(an)) if bn != an => {
                    if rows.len() < METRIC_MAX_ROWS * 2 {
                        rows.push(make_metric_row(
                            format!("<{tag}>"),
                            bn.to_string(),
                            an.to_string(),
                            Some(bn as f64),
                            Some(an as f64),
                            ChangeKind::Modified,
                        ));
                    }
                    if modified_keys == 0 {
                        modified_keys += 1;
                    }
                }
                _ => {}
            }
        }
    }

    prioritize_metric_rows(&mut rows);
    let data = MetricsDeltaData {
        format_label: "XML".to_owned(),
        added_keys,
        removed_keys,
        modified_keys,
        row_delta: Some((prev_elems, curr.elements)),
        rows,
        preview: Some(make_preview_payload(
            ctx,
            DefaultInspectMode::DiffFirst,
            Some("builtin.xml_tree"),
            None,
        )),
    };
    let (headline, chips) = build_metrics_headline_and_chips(&data, prev.is_none());
    finish_result(key.clone(), headline, chips, DeltaVisual::Metrics(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_kv_map_caps_deep_yaml_and_entry_count() {
        let mut yaml = String::new();
        for depth in 0..400 {
            for _ in 0..depth {
                yaml.push_str("  ");
            }
            yaml.push_str(&format!("k{depth}:\n"));
        }
        yaml.push_str(&format!("{}leaf: 42\n", "  ".repeat(400)));
        let map = parse_kv_map(&yaml, KvSyntax::Yaml);
        assert_eq!(map.len(), 1);
        let (path, val) = map.iter().next().expect("leaf entry present");
        assert_eq!(val, "42");
        assert!(
            path.split('.').count() <= MAX_YAML_DEPTH + 1,
            "path depth should respect MAX_YAML_DEPTH"
        );

        let mut huge = String::new();
        for i in 0..(MAX_KV_ENTRIES + 500) {
            huge.push_str(&format!("key_{i}: {i}\n"));
        }
        let capped = parse_kv_map(&huge, KvSyntax::Yaml);
        assert_eq!(capped.len(), MAX_KV_ENTRIES);
    }

    #[test]
    fn summarize_xml_rejects_dtd() {
        let dtd_xml = r#"<?xml version="1.0"?>
<!DOCTYPE lolz [
 <!ENTITY lol "lol">
]>
<root>&lol;</root>"#;
        assert!(
            summarize_xml(dtd_xml).is_err(),
            "DTD declarations must be rejected by summarize_xml"
        );
        let ok = summarize_xml("<root><item id=\"1\">ok</item></root>")
            .expect("plain XML should summarize");
        assert_eq!(ok.elements, 2);
    }
}
