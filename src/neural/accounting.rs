//! Operator measurements from immutable requests, provider receipts and local tool results.
mod receipts;
use super::{context, failure, store, tray, Result};
use receipts::Call;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const USAGE: &[&str] = &[
    "input_tokens",
    "cached_input_tokens",
    "cache_write_input_tokens",
    "cache_write_30m_input_tokens",
    "cache_write_12h_input_tokens",
    "output_tokens",
    "reasoning_tokens",
    "total_tokens",
    "actual_cost_microusd",
];

/// Canonical normalized token and charge counters extracted from a provider receipt's
/// `usage` JSON object, unifying legacy `anthropic_messages_v1` handling across CLI,
/// forensic usage inspection, and the Live LLM API Tracker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NormalizedReceiptUsage {
    pub input_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub cache_write_input_tokens: Option<u64>,
    pub cache_write_30m_input_tokens: Option<u64>,
    pub cache_write_12h_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub actual_cost_microusd: Option<u64>,
    pub is_legacy_anthropic: bool,
}

impl NormalizedReceiptUsage {
    /// Effective cache-write token count: max of explicit `cache_write_input_tokens`
    /// and the sum of tiered 30m + 12h cache-write fields.
    pub fn effective_cache_write_tokens(&self) -> u64 {
        let ttl_sum = self
            .cache_write_30m_input_tokens
            .unwrap_or(0)
            .saturating_add(self.cache_write_12h_input_tokens.unwrap_or(0));
        self.cache_write_input_tokens
            .map(|w| w.max(ttl_sum))
            .unwrap_or(ttl_sum)
    }

    pub fn tokens_reported(&self) -> bool {
        self.input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.total_tokens.is_some()
            || (self.is_legacy_anthropic
                && (self.cached_input_tokens.is_some()
                    || self.cache_write_input_tokens.is_some()))
    }

    pub fn cache_reported(&self) -> bool {
        self.cached_input_tokens.is_some()
            || self.cache_write_input_tokens.is_some()
            || self.cache_write_30m_input_tokens.is_some()
            || self.cache_write_12h_input_tokens.is_some()
    }
}

/// Normalize a receipt `usage` JSON object under canonical transport rules.
///
/// Legacy `anthropic_messages_v1` additive input-token expansion is gated on
/// `total_tokens.is_null() && output_tokens.is_u64()` so partial streams and
/// already-normalized receipts are never double-counted.
pub fn normalize_receipt_usage(
    transport_profile: &str,
    usage: &Value,
) -> NormalizedReceiptUsage {
    if !usage.is_object() {
        return NormalizedReceiptUsage::default();
    }
    let raw_input = usage["input_tokens"].as_u64();
    let raw_cached = usage["cached_input_tokens"].as_u64();
    let raw_write = usage["cache_write_input_tokens"].as_u64();
    let write_30m = usage["cache_write_30m_input_tokens"].as_u64();
    let write_12h = usage["cache_write_12h_input_tokens"].as_u64();
    let output_tokens = usage["output_tokens"].as_u64();
    let raw_reasoning = usage["reasoning_tokens"].as_u64();
    let raw_total = usage["total_tokens"].as_u64();
    let actual_cost_microusd = usage["actual_cost_microusd"].as_u64();

    let ttl_sum = write_30m
        .unwrap_or(0)
        .saturating_add(write_12h.unwrap_or(0));
    let effective_write = raw_write.map(|w| w.max(ttl_sum)).unwrap_or(ttl_sum);

    let is_legacy_anthropic = transport_profile == "anthropic_messages_v1"
        && usage["total_tokens"].is_null()
        && usage["output_tokens"].is_u64();

    let (input_tokens, total_tokens) = if is_legacy_anthropic {
        let cached = raw_cached.unwrap_or(0);
        let total_in = match raw_input {
            Some(inp) => Some(inp.saturating_add(cached).saturating_add(effective_write)),
            None if cached > 0 || effective_write > 0 => {
                Some(cached.saturating_add(effective_write))
            }
            None => None,
        };
        let total = match (total_in, output_tokens) {
            (Some(inp), Some(out)) => Some(inp.saturating_add(out)),
            _ => raw_total,
        };
        (total_in, total)
    } else {
        (raw_input, raw_total)
    };

    let cached_input_tokens = match (raw_cached, input_tokens) {
        (Some(c), Some(inp)) => Some(c.min(inp)),
        (c, _) => c,
    };
    let reasoning_tokens = match (raw_reasoning, output_tokens) {
        (Some(r), Some(out)) => Some(r.min(out)),
        (r, _) => r,
    };

    NormalizedReceiptUsage {
        input_tokens,
        cached_input_tokens,
        cache_write_input_tokens: raw_write,
        cache_write_30m_input_tokens: write_30m,
        cache_write_12h_input_tokens: write_12h,
        output_tokens,
        reasoning_tokens,
        total_tokens,
        actual_cost_microusd,
        is_legacy_anthropic,
    }
}

fn normalize_receipt_usage_value(transport_profile: &str, usage: &Value) -> Value {
    let Some(map) = usage.as_object() else {
        return usage.clone();
    };
    let norm = normalize_receipt_usage(transport_profile, usage);
    let mut out = map.clone();
    if let Some(v) = norm.input_tokens {
        out.insert("input_tokens".to_owned(), json!(v));
    }
    if let Some(v) = norm.cached_input_tokens {
        out.insert("cached_input_tokens".to_owned(), json!(v));
    }
    if let Some(v) = norm.reasoning_tokens {
        out.insert("reasoning_tokens".to_owned(), json!(v));
    }
    if let Some(v) = norm.total_tokens {
        out.insert("total_tokens".to_owned(), json!(v));
    }
    Value::Object(out)
}

#[derive(Default)]
struct Measure {
    sum: u64,
    reported: usize,
    missing: usize,
}

impl Measure {
    fn observe(&mut self, amount: Option<u64>) {
        if let Some(n) = amount {
            self.sum += n;
            self.reported += 1;
        } else {
            self.missing += 1;
        }
    }
    fn status(&self) -> &'static str {
        if self.reported == 0 {
            "unknown"
        } else if self.missing == 0 {
            "complete"
        } else {
            "partial"
        }
    }
    fn report(&self) -> Value {
        json!({
            "sum": (self.reported > 0).then_some(self.sum),
            "reported": self.reported,
            "missing": self.missing,
            "complete": self.reported > 0 && self.missing == 0,
            "status": self.status(),
        })
    }
}

pub(super) fn usage_totals<'a>(
    records: impl IntoIterator<Item = &'a Value>,
) -> BTreeMap<&'static str, Value> {
    let mut totals = BTreeMap::<_, Measure>::new();
    for &field in USAGE {
        totals.insert(field, Measure::default());
    }
    for usage in records {
        for (field, measure) in totals.iter_mut() {
            measure.observe(usage[*field].as_u64());
        }
    }
    totals
        .into_iter()
        .map(|(key, measure)| (key, measure.report()))
        .collect()
}

#[derive(Default)]
struct Coverage {
    path: Option<String>,
    supplied: u64,
    appearances: usize,
    whole: usize,
    ranges: Vec<(u64, u64)>,
}

impl Coverage {
    fn add(&mut self, start: u64, end: u64, whole: bool) {
        self.supplied += end - start;
        self.appearances += 1;
        self.whole += usize::from(whole);
        self.ranges.push((start, end));
    }
    fn report(mut self, reference: String) -> Value {
        self.ranges.sort_unstable();
        self.ranges.dedup();
        let mut unique_bytes = 0;
        let mut covered_to = 0;
        for &(start, end) in &self.ranges {
            unique_bytes += end.saturating_sub(start.max(covered_to));
            covered_to = covered_to.max(end);
        }
        json!({"reference":reference,"path":self.path,"appearances":self.appearances,"whole":self.whole,
            "distinct_ranges":self.ranges.len(),"text_bytes_with_repeats":self.supplied,
            "unique_covered_bytes":unique_bytes})
    }
}

struct Input {
    data: Value,
    digest: String,
    images: Vec<(String, String)>,
    mode: &'static str,
    developer_prefix_bytes: Option<u64>,
}

fn render_ordered_data(data: &Value, data_order: Option<&Value>) -> Result<String> {
    let order = data_order
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .and_then(|arr| arr.iter().map(Value::as_str).collect::<Option<Vec<&str>>>());
    let (Some(order), Some(fields)) = (order, data.as_object()) else {
        return Ok(serde_json::to_string(data)?);
    };
    super::serialize_ordered_json(fields, &order, false)
}

#[derive(Deserialize)]
struct InputHeader {
    purpose: Option<String>,
    invocation: Option<String>,
    work: Option<String>,
    actor: Option<String>,
    model: Option<String>,
    prompt: Option<serde::de::IgnoredAny>,
    data: Option<serde::de::IgnoredAny>,
}

/// Validate identity and extract mode for non-completed calls without
/// re-rendering and hashing large snapshots whose body is not supplied.
fn frozen_input_mode(db: &Connection, call: &Call) -> Result<&'static str> {
    let header: InputHeader = store::object(db, &call.snapshot)?;
    if header.purpose.as_deref() == Some("isolated_character_assessment") {
        if header.prompt.is_none() {
            return Err(failure("Assessment prompt is missing"));
        }
        return Ok("assessment");
    }
    if header.purpose.as_deref() == Some("pre_decision_appraisal") {
        if header.work.as_deref() != Some(call.work.as_str())
            || header.actor.as_deref() != Some(call.actor.as_str())
        {
            return Err(failure(
                "The indexed pre-decision appraisal belongs to another activity or persona",
            ));
        }
        if header.prompt.is_none() {
            return Err(failure("Pre-decision appraisal prompt is missing"));
        }
        return Ok("pre_decision_appraisal");
    }
    if header.invocation.as_deref() != Some(call.id.as_str())
        || header.work.as_deref() != Some(call.work.as_str())
        || header.actor.as_deref() != Some(call.actor.as_str())
        || header.data.is_none()
    {
        return Err(failure(
            "The indexed input belongs to another call, activity or persona",
        ));
    }
    Ok(if header.model.is_none() {
        "initialization"
    } else {
        "decision"
    })
}

fn frozen_input(db: &Connection, call: &Call) -> Result<Input> {
    let mut value: Value = store::object(db, &call.snapshot)?;
    if value["purpose"] == "isolated_character_assessment" {
        let prompt = value["prompt"]
            .as_str()
            .ok_or_else(|| failure("Assessment prompt is missing"))?;
        let rendered = render_ordered_data(&value["data"], value.get("data_order"))?;
        if !prompt.ends_with(&rendered) {
            return Err(failure(
                "Retained assessment data differs from its frozen prompt",
            ));
        }
        let digest = crate::store::sha256_bytes(prompt.as_bytes());
        let images = value
            .get("image_blobs")
            .cloned()
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        let developer_prefix_bytes = prompt
            .len()
            .checked_sub(rendered.len())
            .map(|n| n as u64);
        return Ok(Input {
            data: value["data"].take(),
            digest,
            images,
            mode: "assessment",
            developer_prefix_bytes,
        });
    }
    if value["purpose"] == "pre_decision_appraisal" {
        if value["work"] != call.work || value["actor"] != call.actor {
            return Err(failure(
                "The indexed pre-decision appraisal belongs to another activity or persona",
            ));
        }
        let prompt = value["prompt"]
            .as_str()
            .ok_or_else(|| failure("Pre-decision appraisal prompt is missing"))?;
        let rendered = render_ordered_data(&value["data"], value.get("data_order"))?;
        if !prompt.ends_with(&rendered) {
            return Err(failure(
                "Retained pre-decision appraisal data differs from its frozen prompt",
            ));
        }
        let digest = crate::store::sha256_bytes(prompt.as_bytes());
        let developer_prefix_bytes = prompt
            .len()
            .checked_sub(rendered.len())
            .map(|n| n as u64);
        return Ok(Input {
            data: value["data"].take(),
            digest,
            images: vec![],
            mode: "pre_decision_appraisal",
            developer_prefix_bytes,
        });
    }
    let snapshot: context::Snapshot = serde_json::from_value(value)?;
    if snapshot.invocation != call.id || snapshot.work != call.work || snapshot.actor != call.actor
    {
        return Err(failure(
            "The indexed input belongs to another call, activity or persona",
        ));
    }
    let developer_prefix_bytes = Some(store::bytes_arc(db, &snapshot.contract_object)?.len() as u64);
    let digest = crate::store::sha256_bytes(context::prompt(db, &snapshot)?.as_bytes());
    let mode = if snapshot.model.is_none() {
        "initialization"
    } else {
        "decision"
    };
    Ok(Input {
        data: snapshot.data,
        images: snapshot.image_blobs,
        digest,
        mode,
        developer_prefix_bytes,
    })
}

fn resource_row(
    value: &Value,
    via: &str,
    metadata: Option<&Value>,
    coverage: &mut BTreeMap<String, Coverage>,
) -> Result<Option<Value>> {
    let Some(reference) = value["reference"].as_str() else {
        return Ok(None);
    };
    let mut row = json!({"reference":reference,"via":via});
    if let Some(text) = value["text"].as_str() {
        if let (Some(head), Some(tail)) = (
            value.get("head_range").and_then(Value::as_array),
            value.get("tail_range").and_then(Value::as_array),
        ) {
            if let (Some(hs), Some(he), Some(ts), Some(te)) = (
                head.first().and_then(Value::as_u64),
                head.get(1).and_then(Value::as_u64),
                tail.first().and_then(Value::as_u64),
                tail.get(1).and_then(Value::as_u64),
            ) {
                if hs <= he && he <= ts && ts <= te {
                    let covered = coverage.entry(reference.to_owned()).or_default();
                    if covered.path.is_none() {
                        covered.path = metadata
                            .or_else(|| value.get("metadata"))
                            .and_then(|m| m["path"].as_str())
                            .map(str::to_owned);
                    }
                    covered.add(hs, he, false);
                    covered.add(ts, te, false);
                    row["kind"] = json!("text");
                    row["range"] = json!([hs, he]);
                    row["head_range"] = json!([hs, he]);
                    row["tail_range"] = json!([ts, te]);
                    row["text_bytes"] = json!(text.len());
                    row["whole"] = json!(false);
                    return Ok(Some(row));
                }
            }
        }
        let start = value["range"][0]
            .as_u64()
            .ok_or_else(|| failure("Missing source range"))?;
        let end = value["range"][1]
            .as_u64()
            .ok_or_else(|| failure("Missing source range"))?;
        if end.checked_sub(start) != Some(text.len() as u64) {
            return Err(failure(
                "Frozen source range differs from the supplied UTF-8 bytes",
            ));
        }
        let whole = start == 0 && Some(end) == value["bytes"].as_u64();
        let covered = coverage.entry(reference.to_owned()).or_default();
        if covered.path.is_none() {
            covered.path = metadata
                .or_else(|| value.get("metadata"))
                .and_then(|m| m["path"].as_str())
                .map(str::to_owned);
        }
        covered.add(start, end, whole);
        row["kind"] = json!("text");
        row["range"] = json!([start, end]);
        row["text_bytes"] = json!(text.len());
        row["whole"] = json!(whole);
    } else if value.get("record").is_some() {
        row["kind"] = json!("structured_record");
        row["record_json_bytes"] = json!(serde_json::to_vec(&value["record"])?.len());
    } else if value["image_blob"].is_string() {
        row["kind"] = json!("image_reference");
    } else if value["binary"] == true {
        row["kind"] = json!("binary_metadata");
    } else {
        return Ok(None);
    }
    Ok(Some(row))
}

#[derive(Default, Serialize)]
struct ToolUse {
    results: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    scanned_text_bytes: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scanned_revisions: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scanned_files: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    entries_listed: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_items: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fetched_bytes: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_bytes: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wall_clock_ms: Option<Value>,
}

fn object_byte_len(db: &Connection, reference: Option<&str>) -> Option<u64> {
    let digest = reference?.strip_prefix("object:")?;
    let mut stmt = db
        .prepare_cached("SELECT length(bytes) FROM objects WHERE digest=?1")
        .ok()?;
    let len: i64 = stmt.query_row([digest], |r| r.get(0)).ok()?;
    u64::try_from(len).ok()
}

fn result_wall_clock_ms(result: &Value) -> Option<u64> {
    if let Some(ms) = result["elapsed_ms"].as_u64() {
        return Some(ms);
    }
    if let Some(ms) = result["result"]["elapsed_ms"].as_u64() {
        return Some(ms);
    }
    let target = if result.get("started").is_some() {
        result
    } else {
        &result["result"]
    };
    match (target["started"].as_i64(), target["finished"].as_i64()) {
        (Some(s), Some(f)) if f >= s => u64::try_from(f - s).ok()?.checked_mul(1000),
        _ => None,
    }
}

fn web_browse_bytes(db: &Connection, result: &Value) -> Option<u64> {
    let text_len = result["text_bytes"]
        .as_u64()
        .or_else(|| object_byte_len(db, result["reference"].as_str()))?;
    let shot = if result.get("screenshot_bytes").is_some_and(|v| !v.is_null())
        || result
            .get("screenshot_reference")
            .is_some_and(|v| !v.is_null())
    {
        result["screenshot_bytes"]
            .as_u64()
            .or_else(|| object_byte_len(db, result["screenshot_reference"].as_str()))?
    } else {
        0
    };
    let links = if result.get("links_reference").is_some_and(|v| !v.is_null()) {
        object_byte_len(db, result["links_reference"].as_str())?
    } else {
        0
    };
    Some(text_len.saturating_add(shot).saturating_add(links))
}

fn command_output_bytes(db: &Connection, run: &Value) -> Option<u64> {
    let stdout = run["stdout"]["bytes"]
        .as_u64()
        .or_else(|| object_byte_len(db, run["stdout"]["object"].as_str()))?;
    let stderr = run["stderr"]["bytes"]
        .as_u64()
        .or_else(|| object_byte_len(db, run["stderr"]["object"].as_str()))?;
    let mut sum = stdout.saturating_add(stderr);
    if run.get("outputs").is_some_and(|v| !v.is_null()) {
        let outputs = run["outputs"].as_object()?;
        for file in outputs.values() {
            let file_bytes = file["bytes"]
                .as_u64()
                .or_else(|| object_byte_len(db, file["object"].as_str()))?;
            sum = sum.saturating_add(file_bytes);
        }
    }
    Some(sum)
}

fn geometry_render_bytes(db: &Connection, result: &Value) -> Option<u64> {
    let mesh = if result.get("mesh").is_some_and(|v| !v.is_null())
        || result.get("bytes").is_some_and(|v| !v.is_null())
    {
        result["bytes"]
            .as_u64()
            .or_else(|| object_byte_len(db, result["mesh"].as_str()))?
    } else if result["success"] == false {
        0
    } else {
        return None;
    };
    let diag = if result.get("diagnostics").is_some_and(|v| !v.is_null()) {
        object_byte_len(db, result["diagnostics"].as_str())?
    } else {
        0
    };
    let deps = if result.get("dependencies").is_some_and(|v| !v.is_null()) {
        object_byte_len(db, result["dependencies"].as_str())?
    } else {
        0
    };
    Some(mesh.saturating_add(diag).saturating_add(deps))
}

struct ToolAccounting {
    by_tool: BTreeMap<String, ToolUse>,
    wall_clock_ms: Measure,
    scanned_bytes: Measure,
    fetched_bytes: Measure,
    output_bytes: Measure,
}

fn tool_results(db: &Connection, work: &str) -> Result<ToolAccounting> {
    let mut stmt = db.prepare(
        "SELECT o.bytes FROM events e JOIN objects o ON e.digest=o.digest
        WHERE e.work=?1 AND e.kind='tool_result' ORDER BY e.seq",
    )?;
    let rows = stmt.query_map([work], |row| row.get::<_, Vec<u8>>(0))?;
    let mut counts = BTreeMap::<String, ToolUse>::new();
    let mut all_tool_ms = Measure::default();
    let mut all_scanned_bytes = Measure::default();
    let mut all_fetched_bytes = Measure::default();
    let mut all_output_bytes = Measure::default();
    let mut asset_find_scans = Measure::default();
    let mut asset_find_matches = Measure::default();
    let mut asset_find_out = Measure::default();
    let mut asset_find_ms = Measure::default();
    let mut asset_search_revisions = Measure::default();
    let mut asset_search_matches = Measure::default();
    let mut asset_search_out = Measure::default();
    let mut asset_search_ms = Measure::default();
    let mut asset_read_bytes = Measure::default();
    let mut asset_read_ms = Measure::default();
    let mut ws_find_files = Measure::default();
    let mut ws_find_bytes = Measure::default();
    let mut ws_find_matches = Measure::default();
    let mut ws_find_ms = Measure::default();
    let mut ws_list_entries = Measure::default();
    let mut ws_list_ms = Measure::default();
    let mut web_search_items = Measure::default();
    let mut web_search_bytes = Measure::default();
    let mut web_search_ms = Measure::default();
    let mut web_browse_bytes_m = Measure::default();
    let mut web_browse_links = Measure::default();
    let mut web_browse_ms = Measure::default();
    let mut web_fetch_bytes = Measure::default();
    let mut web_fetch_ms = Measure::default();
    let mut local_cmd_bytes = Measure::default();
    let mut local_cmd_ms = Measure::default();
    let mut portable_cmd_bytes = Measure::default();
    let mut portable_cmd_ms = Measure::default();
    let mut geometry_bytes = Measure::default();
    let mut geometry_ms = Measure::default();
    let mut print_html_bytes = Measure::default();
    let mut print_html_ms = Measure::default();
    let mut exp_search_items = Measure::default();
    let mut exp_search_bytes = Measure::default();
    let mut exp_search_ms = Measure::default();
    let mut generic_ms = BTreeMap::<String, Measure>::new();
    let mut generic_out = BTreeMap::<String, Measure>::new();
    for bytes in rows {
        let event: Value = serde_json::from_slice(&bytes?)?;
        let Some(tool) = event["tool"].as_str() else {
            continue;
        };
        counts.entry(tool.into()).or_default().results += 1;
        let result = if let Some(digest) = event["result"]
            .as_str()
            .and_then(|r| r.strip_prefix("object:"))
        {
            store::object::<Value>(db, digest)?
        } else if event["result"].is_object() {
            event["result"].clone()
        } else {
            Value::Null
        };
        let elapsed = result_wall_clock_ms(&result).or_else(|| result_wall_clock_ms(&event));
        all_tool_ms.observe(elapsed);
        match tool {
            "asset.find" => {
                let scanned = result["scanned_text_bytes"].as_u64();
                let out = if result["body_supplied"] == true {
                    result["returned_text_bytes"].as_u64()
                } else {
                    object_byte_len(db, event["result"].as_str())
                };
                asset_find_scans.observe(scanned);
                asset_find_matches.observe(result["total"].as_u64());
                asset_find_out.observe(out);
                asset_find_ms.observe(elapsed);
                all_scanned_bytes.observe(scanned);
                all_output_bytes.observe(out);
            }
            "asset.search" => {
                let out = object_byte_len(db, event["result"].as_str());
                asset_search_revisions.observe(result["scanned_revisions"].as_u64());
                asset_search_matches.observe(result["total"].as_u64());
                asset_search_out.observe(out);
                asset_search_ms.observe(elapsed);
                all_output_bytes.observe(out);
            }
            "asset.read" => {
                let read_bytes = if let Some(text) = result["text"].as_str() {
                    Some(text.len() as u64)
                } else if result["image_blob"].is_string() {
                    result["bytes"].as_u64()
                } else if result.get("record").is_some() {
                    serde_json::to_vec(&result["record"])
                        .ok()
                        .map(|b| b.len() as u64)
                } else if result["binary"] == true {
                    object_byte_len(db, event["result"].as_str())
                } else {
                    None
                };
                asset_read_bytes.observe(read_bytes);
                asset_read_ms.observe(elapsed);
                all_output_bytes.observe(read_bytes);
            }
            "workspace.find" => {
                let scanned = result["scanned_bytes"]
                    .as_u64()
                    .or_else(|| result["scanned_text_bytes"].as_u64());
                ws_find_files.observe(result["files_searched"].as_u64());
                ws_find_bytes.observe(scanned);
                ws_find_matches.observe(result["match_count"].as_u64());
                ws_find_ms.observe(elapsed);
                all_scanned_bytes.observe(scanned);
            }
            "workspace.list" => {
                ws_list_entries.observe(
                    result["total"]
                        .as_u64()
                        .or_else(|| result["entries"].as_array().map(|a| a.len() as u64)),
                );
                ws_list_ms.observe(elapsed);
            }
            "web.search" => {
                let fetched = object_byte_len(db, result["reference"].as_str());
                web_search_items.observe(result["result_count"].as_u64());
                web_search_bytes.observe(fetched);
                web_search_ms.observe(elapsed);
                all_fetched_bytes.observe(fetched);
            }
            "web.browse" => {
                let browse_bytes = web_browse_bytes(db, &result);
                web_browse_bytes_m.observe(browse_bytes);
                web_browse_links.observe(result["link_count"].as_u64());
                web_browse_ms.observe(elapsed);
                all_fetched_bytes.observe(browse_bytes);
            }
            "web.fetch" => {
                let fetched = result["received_bytes"].as_u64();
                web_fetch_bytes.observe(fetched);
                web_fetch_ms.observe(elapsed);
                all_fetched_bytes.observe(fetched);
            }
            "command.local" => {
                let out_bytes = command_output_bytes(db, &result["result"]);
                local_cmd_bytes.observe(out_bytes);
                local_cmd_ms.observe(elapsed);
                all_output_bytes.observe(out_bytes);
            }
            "command.run" => {
                let out_bytes = command_output_bytes(db, &result["result"]);
                portable_cmd_bytes.observe(out_bytes);
                portable_cmd_ms.observe(elapsed);
                all_output_bytes.observe(out_bytes);
            }
            "geometry.render" => {
                let out_bytes = geometry_render_bytes(db, &result);
                geometry_bytes.observe(out_bytes);
                geometry_ms.observe(elapsed);
                all_output_bytes.observe(out_bytes);
            }
            "document.print_html" => {
                let out_bytes = result["bytes"]
                    .as_u64()
                    .or_else(|| object_byte_len(db, result["reference"].as_str()));
                print_html_bytes.observe(out_bytes);
                print_html_ms.observe(elapsed);
                all_output_bytes.observe(out_bytes);
            }
            "experience.search" => {
                let scanned = result["scanned_bytes"]
                    .as_u64()
                    .or_else(|| result["scanned_text_bytes"].as_u64());
                exp_search_items.observe(result["total"].as_u64());
                exp_search_bytes.observe(scanned);
                exp_search_ms.observe(elapsed);
                all_scanned_bytes.observe(scanned);
            }
            _ => {
                let out_bytes = object_byte_len(db, event["result"].as_str()).or_else(|| {
                    result
                        .is_object()
                        .then(|| serde_json::to_vec(&result).ok().map(|b| b.len() as u64))
                        .flatten()
                });
                generic_ms.entry(tool.to_owned()).or_default().observe(elapsed);
                generic_out
                    .entry(tool.to_owned())
                    .or_default()
                    .observe(out_bytes);
                all_output_bytes.observe(out_bytes);
            }
        }
    }
    if let Some(entry) = counts.get_mut("asset.find") {
        entry.scanned_text_bytes = Some(asset_find_scans.report());
        entry.matched_items = Some(asset_find_matches.report());
        entry.output_bytes = Some(asset_find_out.report());
        entry.wall_clock_ms = Some(asset_find_ms.report());
    }
    if let Some(entry) = counts.get_mut("asset.search") {
        entry.scanned_revisions = Some(asset_search_revisions.report());
        entry.matched_items = Some(asset_search_matches.report());
        entry.output_bytes = Some(asset_search_out.report());
        entry.wall_clock_ms = Some(asset_search_ms.report());
    }
    if let Some(entry) = counts.get_mut("asset.read") {
        entry.output_bytes = Some(asset_read_bytes.report());
        entry.wall_clock_ms = Some(asset_read_ms.report());
    }
    if let Some(entry) = counts.get_mut("workspace.find") {
        entry.scanned_files = Some(ws_find_files.report());
        entry.scanned_text_bytes = Some(ws_find_bytes.report());
        entry.matched_items = Some(ws_find_matches.report());
        entry.wall_clock_ms = Some(ws_find_ms.report());
    }
    if let Some(entry) = counts.get_mut("workspace.list") {
        entry.entries_listed = Some(ws_list_entries.report());
        entry.wall_clock_ms = Some(ws_list_ms.report());
    }
    if let Some(entry) = counts.get_mut("web.search") {
        entry.matched_items = Some(web_search_items.report());
        entry.fetched_bytes = Some(web_search_bytes.report());
        entry.wall_clock_ms = Some(web_search_ms.report());
    }
    if let Some(entry) = counts.get_mut("web.browse") {
        entry.fetched_bytes = Some(web_browse_bytes_m.report());
        entry.matched_items = Some(web_browse_links.report());
        entry.wall_clock_ms = Some(web_browse_ms.report());
    }
    if let Some(entry) = counts.get_mut("web.fetch") {
        entry.fetched_bytes = Some(web_fetch_bytes.report());
        entry.wall_clock_ms = Some(web_fetch_ms.report());
    }
    if let Some(entry) = counts.get_mut("command.local") {
        entry.output_bytes = Some(local_cmd_bytes.report());
        entry.wall_clock_ms = Some(local_cmd_ms.report());
    }
    if let Some(entry) = counts.get_mut("command.run") {
        entry.output_bytes = Some(portable_cmd_bytes.report());
        entry.wall_clock_ms = Some(portable_cmd_ms.report());
    }
    if let Some(entry) = counts.get_mut("geometry.render") {
        entry.output_bytes = Some(geometry_bytes.report());
        entry.wall_clock_ms = Some(geometry_ms.report());
    }
    if let Some(entry) = counts.get_mut("document.print_html") {
        entry.output_bytes = Some(print_html_bytes.report());
        entry.wall_clock_ms = Some(print_html_ms.report());
    }
    if let Some(entry) = counts.get_mut("experience.search") {
        entry.matched_items = Some(exp_search_items.report());
        entry.scanned_text_bytes = Some(exp_search_bytes.report());
        entry.wall_clock_ms = Some(exp_search_ms.report());
    }
    for (tool, measure) in generic_ms {
        if let Some(entry) = counts.get_mut(&tool) {
            entry.wall_clock_ms = Some(measure.report());
        }
    }
    for (tool, measure) in generic_out {
        if let Some(entry) = counts.get_mut(&tool) {
            entry.output_bytes = Some(measure.report());
        }
    }
    Ok(ToolAccounting {
        by_tool: counts,
        wall_clock_ms: all_tool_ms,
        scanned_bytes: all_scanned_bytes,
        fetched_bytes: all_fetched_bytes,
        output_bytes: all_output_bytes,
    })
}

/// Group actual accepted-call reports, not the personas' current settings. Calls
/// are in preparation order: keep the last matching receipt as a drill-down.
fn reasoning_receipts(calls: &[Value]) -> Vec<Value> {
    let mut groups = BTreeMap::new();
    for call in calls
        .iter()
        .filter(|c| c["state"] == "accepted" && c["input_evidence"] == "verified_completed_input")
    {
        let key = (
            call["actor"].as_str(),
            call["transport_profile"].as_str(),
            call["reported_model"].as_str(),
            call["reported_effort"].as_str(),
        );
        let entry = groups.entry(key).or_insert((0usize, call));
        entry.0 += 1;
        entry.1 = call;
    }
    groups.into_iter().map(|((actor, transport, model, effort), (count, last))| json!({
        "actor":actor, "transport_profile":transport, "reported_model":model, "reported_effort":effort,
        "calls":count, "last_invocation":last["id"], "last_receipt":last["receipt"],
    })).collect()
}

pub(super) fn previous_usage(db: &Connection, actor: &str) -> Result<Option<Value>> {
    Call::previous_usage(db, actor)
}

/// All-society audit and activity views must attribute the same provider report
/// (or the same absence) to the same invocation.
pub(super) fn workspace_calls(db: &Connection) -> Result<Vec<Value>> {
    Ok(Call::list(db, None)?
        .into_iter()
        .map(|call| {
            let (mut row, attempt, _) = call.measure(db);
            let tp = attempt["audit"]["transport_profile"].as_str().unwrap_or("");
            if row["usage"].is_object() {
                row["usage"] = normalize_receipt_usage_value(tp, &row["usage"]);
            }
            row["work"] = json!(call.work);
            row
        })
        .collect())
}

#[derive(Default)]
struct Supplied {
    sources: Vec<Value>,
    images: Vec<Value>,
    coverage: BTreeMap<String, Coverage>,
    components: BTreeMap<String, u64>,
    image_bytes: u64,
    lead_excerpt_bytes: u64,
}

fn measure_lead_excerpt_bytes(data: &Value) -> u64 {
    let mut total = 0u64;
    let mut add_str = |v: &Value| {
        if let Some(s) = v.as_str() {
            total = total.saturating_add(s.len() as u64);
        }
    };
    for selected in tray::selected_resources(data) {
        add_str(&selected["text_excerpt"]);
        add_str(&selected["excerpt"]);
    }
    for event in tray::new_events(data) {
        let Some(result) = event.get("supplied_result") else {
            continue;
        };
        add_str(&result["text_excerpt"]);
        add_str(&result["excerpt"]);
        for stream in ["stdout", "stderr"] {
            add_str(&result["result"][stream]["text_excerpt"]);
            add_str(&result["result"][stream]["excerpt"]);
        }
        for m in result["matches"].as_array().into_iter().flatten() {
            add_str(&m["excerpt"]);
        }
    }
    total
}

/// Accumulate a call in isolation. A failed reconstruction must not contribute
/// partial source ranges or discard independently attributable measurements.
fn supplied(
    db: &Connection,
    input: Input,
    attempt: &Value,
    out: &mut Supplied,
) -> Result<&'static str> {
    if attempt["response_completed"] != true {
        return Ok("completion_unconfirmed");
    }
    let audit = &attempt["audit"];
    if audit["prompt_sha256"] != input.digest {
        return Ok("prompt_mismatch");
    }
    let expected = context::retained_images(db, &input.images)?
        .iter()
        .map(crate::provider::ImageInput::audit)
        .collect::<Vec<_>>();
    if audit
        .get("image_inputs")
        .cloned()
        .unwrap_or_else(|| json!([]))
        != json!(expected)
    {
        return Ok("image_mismatch");
    }
    let data = &input.data;
    for source in context::supplied_resources(data) {
        out.sources.extend(resource_row(
            source.value,
            source.via,
            source.shared_metadata,
            &mut out.coverage,
        )?);
    }
    if input.mode == "assessment" {
        for value in data["resources"].as_array().into_iter().flatten() {
            out.sources
                .extend(resource_row(value, "assessment", None, &mut out.coverage)?);
        }
    }
    for (digest, mime) in input.images {
        let bytes: i64 = db.query_row(
            "SELECT length(bytes) FROM objects WHERE digest=?1",
            [&digest],
            |r| r.get(0),
        )?;
        out.image_bytes += u64::try_from(bytes)?;
        out.images
            .push(json!({"reference":format!("object:{digest}"),"mime":mime,"bytes":bytes}));
    }
    out.lead_excerpt_bytes = measure_lead_excerpt_bytes(data);
    if out.lead_excerpt_bytes > 0 {
        out.components
            .insert("lead_excerpt_bytes".to_owned(), out.lead_excerpt_bytes);
    }
    if let Some(prefix_bytes) = input
        .developer_prefix_bytes
        .or_else(|| tray::developer_prefix_bytes(data))
    {
        out.components
            .insert("developer_prefix_bytes".to_owned(), prefix_bytes);
    }
    // Measure all 4 Recessed Trays directly when present, falling back to
    // non-overlapping legacy snapshot keys for historical snapshots.
    const TRAYS: &[(&str, &[&str])] = &[
        (
            "tray_1_compass",
            &[
                "baseline_character",
                "last_contextual_evaluation",
                "active_character_cue",
                "character_compass",
            ],
        ),
        (
            "tray_2_commission",
            &[
                "work",
                "participation",
                "controls",
                "outcomes",
                "outcomes_summary",
                "deliveries_summary",
                "participants",
                "peers",
                "decision_continuity",
            ],
        ),
        (
            "tray_3_chosen_pages",
            &[
                "selected_resources",
                "new_events",
                "open_files",
                "working_note",
                "resources",
            ],
        ),
        (
            "tray_4_receipt",
            &[
                "available_tools",
                "available_tool_names",
                "context_accounting",
                "supply_receipt",
            ],
        ),
    ];
    let mut counted_legacy_keys = std::collections::BTreeSet::<&str>::new();
    for &(tray_name, fallback_keys) in TRAYS {
        if let Some(value) = data.get(tray_name) {
            out.components
                .insert(tray_name.to_owned(), serde_json::to_vec(value)?.len() as u64);
        } else {
            let mut sum = 0u64;
            let mut found = false;
            for &legacy_key in fallback_keys {
                if let Some(value) = data.get(legacy_key) {
                    sum = sum.saturating_add(serde_json::to_vec(value)?.len() as u64);
                    found = true;
                    counted_legacy_keys.insert(legacy_key);
                }
            }
            if found {
                out.components.insert(tray_name.to_owned(), sum);
            }
        }
    }
    // Retain legacy per-key byte breakdowns only when not already folded into a tray fallback.
    for key in [
        "available_tools",
        "selected_resources",
        "new_events",
        "baseline_character",
        "last_contextual_evaluation",
        "resources",
    ] {
        if !counted_legacy_keys.contains(key) {
            if let Some(value) = data.get(key) {
                out.components
                    .insert(key.to_owned(), serde_json::to_vec(value)?.len() as u64);
            }
        }
    }
    Ok("verified_completed_input")
}

/// One activity, including rejected decisions and assessment arms. Only receipt-bound
/// completed inputs contribute to the observed source-body and context figures.
pub fn activity(db: &Connection, work: &str) -> Result<Value> {
    let activity = store::required(db, "work", work)?;
    let mut measures = BTreeMap::<&str, Measure>::new();
    for key in [
        "prompt_bytes",
        "request_bytes",
        "response_schema_bytes",
        "elapsed_ms",
    ] {
        measures.insert(key, Measure::default());
    }
    let mut failed_connect_measures = BTreeMap::<&str, Measure>::new();
    for key in ["prompt_bytes", "request_bytes", "response_schema_bytes"] {
        failed_connect_measures.insert(key, Measure::default());
    }
    let mut calls = Vec::new();
    let mut states = BTreeMap::<String, usize>::new();
    let mut actors = BTreeMap::<String, usize>::new();
    let mut coverage = BTreeMap::<String, Coverage>::new();
    let mut component_bytes = BTreeMap::<String, u64>::new();
    let mut verified = 0;
    let mut verified_image_bytes = Measure::default();
    let mut lead_excerpt_bytes = Measure::default();
    let mut first: Option<i64> = None;
    let mut last: Option<i64> = None;
    for call in Call::list(db, Some(work))? {
        first.get_or_insert(call.created);
        last = Some(last.map_or(call.updated, |n| n.max(call.updated)));
        *states.entry(call.state.clone()).or_default() += 1;
        *actors.entry(call.actor.clone()).or_default() += 1;
        let (mut row, attempt, prechecked_mode) = call.measure(db);
        let audit = &attempt["audit"];
        let transport_profile = audit["transport_profile"].as_str().unwrap_or("");
        if row["usage"].is_object() {
            row["usage"] = normalize_receipt_usage_value(transport_profile, &row["usage"]);
        }
        // Failed-connect attempts (e.g., outage retries or post-send timeouts that
        // never received an HTTP status or stream byte) stay in `calls`: record
        // `None` on confirmed byte measures so coverage reflects missing confirmation
        // instead of silently claiming "complete", and track attempted bytes separately.
        let is_failed_connect = call.state == "provider_failed"
            && attempt["http_status"].is_null()
            && attempt["stream_bytes_observed"].as_u64().unwrap_or(0) == 0;
        for (field, source) in [
            ("prompt_bytes", &audit["prompt_bytes"]),
            ("request_bytes", &audit["request_bytes"]),
            ("response_schema_bytes", &audit["schema_bytes"]),
            ("elapsed_ms", &attempt["elapsed_ms"]),
        ] {
            if is_failed_connect
                && matches!(
                    field,
                    "prompt_bytes" | "request_bytes" | "response_schema_bytes"
                )
            {
                measures.get_mut(field).unwrap().observe(None);
                failed_connect_measures
                    .get_mut(field)
                    .unwrap()
                    .observe(source.as_u64());
                continue;
            }
            measures.get_mut(field).unwrap().observe(source.as_u64());
        }
        row["created"] = json!(call.created);
        row["updated"] = json!(call.updated);
        row["transport_profile"] = audit["transport_profile"].clone();
        let mut observed = Supplied::default();
        let completed_attempt = attempt["response_completed"] == true;
        let check = if !row["receipt_problem"].is_string() && completed_attempt {
            frozen_input(db, &call).and_then(|input| {
                row["mode"] = json!(input.mode);
                supplied(db, input, &attempt, &mut observed)
            })
        } else {
            let mode = match prechecked_mode {
                Some(mode) => Ok(mode),
                None => frozen_input_mode(db, &call),
            };
            mode.map(|mode| {
                row["mode"] = json!(mode);
                if row["receipt_problem"].is_string() {
                    "receipt_unavailable"
                } else {
                    "completion_unconfirmed"
                }
            })
        };
        let evidence = match check {
            Ok(label) => label,
            Err(e) => {
                row["input_problem"] = json!(e.to_string());
                "input_unavailable"
            }
        };
        row["input_evidence"] = json!(evidence);
        if evidence == "verified_completed_input" {
            verified += 1;
            verified_image_bytes.observe(Some(observed.image_bytes));
            lead_excerpt_bytes.observe(Some(observed.lead_excerpt_bytes));
            for (key, bytes) in observed.components {
                *component_bytes.entry(key).or_default() += bytes;
            }
            for (reference, local) in observed.coverage {
                let total = coverage.entry(reference).or_default();
                total.path = total.path.take().or(local.path);
                total.appearances += local.appearances;
                total.supplied += local.supplied;
                total.whole += local.whole;
                total.ranges.extend(local.ranges);
            }
            row["sources"] = json!(observed.sources);
            row["images"] = json!(observed.images);
            row["lead_excerpt_bytes"] = json!(observed.lead_excerpt_bytes);
        } else {
            verified_image_bytes.observe(None);
            lead_excerpt_bytes.observe(None);
            row["sources"] = json!([]);
            row["images"] = json!([]);
            row["lead_excerpt_bytes"] = Value::Null;
        }
        calls.push(row);
    }
    let count_rows = |sql: &str| -> Result<BTreeMap<String, i64>> {
        let mut statement = db.prepare(sql)?;
        let counts = statement
            .query_map([work], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<std::result::Result<_, _>>()?;
        Ok(counts)
    };
    let events = count_rows("SELECT kind,count(*) FROM events WHERE work=?1 GROUP BY kind")?;
    let effects = count_rows("SELECT state,count(*) FROM outbox WHERE work=?1 GROUP BY state")?;
    let revisions=count_rows("SELECT v.kind,count(*) FROM versions v JOIN invocations i ON i.id=v.invocation WHERE i.work=?1 GROUP BY v.kind")?;
    let mut totals = measures
        .into_iter()
        .map(|(key, value)| (key, value.report()))
        .collect::<BTreeMap<_, _>>();
    let attempted_failed_bytes = failed_connect_measures
        .into_iter()
        .map(|(key, value)| (key, value.report()))
        .collect::<BTreeMap<_, _>>();
    totals.extend(usage_totals(calls.iter().map(|c| &c["usage"])));
    let tool_accounting = tool_results(db, work)?;
    let sources = coverage
        .into_iter()
        .map(|(reference, ranges)| ranges.report(reference))
        .collect::<Vec<_>>();
    let recorded_call_span_seconds = last
        .zip(first)
        .and_then(|(b, a)| b.checked_sub(a))
        .filter(|&s| s >= 0);
    let recorded_call_span_ms = recorded_call_span_seconds
        .and_then(|s| u64::try_from(s).ok())
        .and_then(|s| s.checked_mul(1000));
    let verified_image_report = verified_image_bytes.report();
    let lead_excerpt_report = lead_excerpt_bytes.report();
    let verified_input_status = verified_image_bytes.status();
    let cost_measure = &totals["actual_cost_microusd"];
    let billed_cost_usd = json!({
        "sum": cost_measure["sum"].as_u64().map(|micro| micro as f64 / 1_000_000.0),
        "actual_cost_microusd": cost_measure,
        "reported": &cost_measure["reported"],
        "missing": &cost_measure["missing"],
        "complete": &cost_measure["complete"],
        "status": &cost_measure["status"],
    });
    let units = json!({
        "raw_bytes": {
            "prompt_bytes": &totals["prompt_bytes"],
            "request_bytes": &totals["request_bytes"],
            "response_schema_bytes": &totals["response_schema_bytes"],
            "attempted_failed_bytes": &attempted_failed_bytes,
            "verified_component_json_bytes": &component_bytes,
            "verified_component_json_bytes_status": verified_input_status,
            "verified_image_bytes_with_repeats": &verified_image_report,
            "lead_excerpt_bytes": &lead_excerpt_report,
            "tool_scanned_bytes": tool_accounting.scanned_bytes.report(),
            "tool_fetched_bytes": tool_accounting.fetched_bytes.report(),
            "tool_output_bytes": tool_accounting.output_bytes.report(),
        },
        "provider_tokens": {
            "input_tokens": &totals["input_tokens"],
            "cached_input_tokens": &totals["cached_input_tokens"],
            "cache_write_input_tokens": &totals["cache_write_input_tokens"],
            "cache_write_30m_input_tokens": &totals["cache_write_30m_input_tokens"],
            "cache_write_12h_input_tokens": &totals["cache_write_12h_input_tokens"],
            "output_tokens": &totals["output_tokens"],
            "reasoning_tokens": &totals["reasoning_tokens"],
            "total_tokens": &totals["total_tokens"],
        },
        "wall_clock_ms": {
            "provider_calls": &totals["elapsed_ms"],
            "tool_results": tool_accounting.wall_clock_ms.report(),
            "recorded_call_span_ms": recorded_call_span_ms,
        },
        "billed_cost_usd": billed_cost_usd,
    });
    Ok(json!({
        "work": work,
        "work_reference": activity.reference.handle(),
        "call_count": calls.len(),
        "states": states,
        "actors": actors,
        "verified_completed_inputs": verified,
        "calls_without_verified_input": calls.len() - verified,
        "first_call_created": first,
        "last_call_updated": last,
        "recorded_call_span_seconds": recorded_call_span_seconds,
        "events_by_kind": events,
        "effects_by_state": effects,
        "decision_revisions_by_kind": revisions,
        "units": units,
        "external_and_unmeasured": {
            "tool_api_billing": "unknown",
            "provider_session_storage": "unknown",
        },
        "totals": totals,
        "attempted_failed_bytes": attempted_failed_bytes,
        "tool_results": tool_accounting.by_tool,
        "verified_component_json_bytes": component_bytes,
        "verified_component_json_bytes_status": verified_input_status,
        "verified_image_bytes_with_repeats": (verified_image_bytes.reported > 0).then_some(verified_image_bytes.sum),
        "verified_image_bytes_with_repeats_status": verified_input_status,
        "verified_image_bytes": verified_image_report,
        "lead_excerpt_bytes": lead_excerpt_report,
        "text_sources": sources,
        "reasoning_receipts": reasoning_receipts(&calls),
        "calls": calls,
    }))
}
