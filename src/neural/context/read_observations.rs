//! Classify the saved read result, not the resource as it exists today.
use super::store::Record;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ByteView {
    Text,
    Image,
    NoText,
}

pub enum ReadBody {
    Record,
    Bytes {
        view: ByteView,
        range: Range<u64>,
        total: u64,
    },
}

impl ReadBody {
    pub fn from_result(result: &Value) -> Option<Self> {
        result["reference"].as_str()?;
        if !result["error"].is_null() || result["body_not_supplied"] == true {
            return None;
        }
        if let Some(record) = result.get("record") {
            return (record.is_object()
                && ["text", "binary", "image_blob"]
                    .iter()
                    .all(|k| result.get(k).is_none()))
            .then_some(Self::Record);
        }
        let [start, end] = result.get("range")?.as_array()?.as_slice() else {
            return None;
        };
        let range = start.as_u64()?..end.as_u64()?;
        let total = result["bytes"].as_u64()?;
        if range.start > range.end || range.end > total {
            return None;
        }
        let redacted = result["redacted"] == true || result["secrets_redacted"] == true;
        let view = match (
            result.get("text"),
            result.get("image_blob"),
            result.get("binary"),
        ) {
            (Some(text), None, None)
                if text
                    .as_str()
                    .is_some_and(|s| redacted || s.len() as u64 == range.end - range.start) =>
            {
                ByteView::Text
            }
            (None, Some(image), None)
                if image.is_string() && result["mime"].is_string() && range == (0..total) =>
            {
                ByteView::Image
            }
            (None, None, Some(flag)) if flag == true => ByteView::NoText,
            _ => return None,
        };
        Some(Self::Bytes { view, range, total })
    }

    fn whole_field(self) -> Option<&'static str> {
        match self {
            Self::Record => Some("record"),
            Self::Bytes {
                view: ByteView::Text,
                range,
                total,
            } if range == (0..total) => Some("text"),
            _ => None,
        }
    }
}

fn same_body(a: &Value, b: &Value) -> bool {
    // An object must render identically, including signed floating-point zero.
    if a.is_object() && b.is_object() {
        a.to_string() == b.to_string()
    } else {
        a == b
    }
}

/// Only substitute a complete body present in this very input. Preserve all
/// the other read-time evidence (feedback, source, range, role, etc.) verbatim.
/// Also suppress inline lead-only `text_excerpt` fields in `new_events` when
/// the exact same `object:<sha256>` is already supplied in full in
/// `selected_resources` or via `asset.read`/`persona.read` in the same turn.
pub(super) fn share_bodies(events: &mut [Value], selected: &[Value], work: Option<&Record>) {
    let read_count = events
        .iter()
        .filter(|e| {
            e["kind"] == "tool_result"
                && matches!(
                    e["body"]["tool"].as_str(),
                    Some("asset.read" | "persona.read")
                )
                && e["supplied_result"]["reference"].is_string()
        })
        .count();
    let has_reads = read_count > 0;
    let has_excerpts = events.iter().any(|e| {
        e["kind"] == "tool_result"
            && (e["supplied_result"]["text_excerpt"].is_string()
                || e["supplied_result"]["result"]["stdout"]["text_excerpt"].is_string()
                || e["supplied_result"]["result"]["stderr"]["text_excerpt"].is_string())
    });
    if !has_reads && !has_excerpts {
        return;
    }

    let mut sources: BTreeMap<String, Vec<(Cow<'_, Value>, String)>> = BTreeMap::new();
    let mut full_object_pointers: BTreeMap<String, String> = BTreeMap::new();
    if let Some(w) = work.filter(|w| w.body.is_object()) {
        sources
            .entry(w.reference.handle())
            .or_default()
            .push((Cow::Borrowed(&w.body), "/work/record".into()));
    }
    for (i, view) in selected.iter().enumerate() {
        if let Some(field) = ReadBody::from_result(view).and_then(ReadBody::whole_field) {
            let reference = view["reference"].as_str().expect("read reference");
            let pointer = format!("/tray_3_chosen_pages/selected_resources/{i}/{field}");
            sources
                .entry(reference.to_owned())
                .or_default()
                .push((Cow::Borrowed(&view[field]), pointer.clone()));
            if reference.starts_with("object:") {
                full_object_pointers
                    .entry(reference.to_owned())
                    .or_insert(pointer);
            }
        }
    }

    if has_reads {
        for (ev_idx, event) in events.iter_mut().enumerate() {
            if !(event["kind"] == "tool_result"
                && matches!(
                    event["body"]["tool"].as_str(),
                    Some("asset.read" | "persona.read")
                )
                && event["supplied_result"]["reference"].is_string())
            {
                continue;
            }
            let view = &event["supplied_result"];
            let Some(field) = ReadBody::from_result(view).and_then(ReadBody::whole_field) else {
                continue;
            };
            let reference = view["reference"]
                .as_str()
                .expect("read reference")
                .to_owned();
            let dedup_pointer = sources
                .get(reference.as_str())
                .and_then(|rows| {
                    rows.iter()
                        .find(|(other, _)| same_body(other.as_ref(), &view[field]))
                })
                .map(|(_, pointer)| pointer.clone());
            if let Some(pointer) = dedup_pointer {
                let result = event["supplied_result"].as_object_mut().expect("read body");
                let marker = format!("{field}_supplied_at");
                if !result.contains_key(&marker) {
                    result.remove(field);
                    result.insert(marker, Value::String(pointer.clone()));
                }
                if reference.starts_with("object:") {
                    full_object_pointers.entry(reference).or_insert(pointer);
                }
            } else {
                let pointer =
                    format!("/tray_2_commission/new_events/{ev_idx}/supplied_result/{field}");
                if read_count > 1 {
                    let body_owned = view[field].clone();
                    sources
                        .entry(reference.clone())
                        .or_default()
                        .push((Cow::Owned(body_owned), pointer.clone()));
                }
                if reference.starts_with("object:") {
                    full_object_pointers.entry(reference).or_insert(pointer);
                }
            }
        }
    }

    if !has_excerpts || full_object_pointers.is_empty() {
        return;
    }
    for event in events.iter_mut() {
        if event["kind"] != "tool_result" {
            continue;
        }
        let Some(result) = event["supplied_result"].as_object_mut() else {
            continue;
        };
        if result.get("text_excerpt").is_some_and(Value::is_string)
            && !result.contains_key("text_excerpt_supplied_at")
        {
            if let Some(pointer) = result
                .get("reference")
                .and_then(Value::as_str)
                .filter(|r| r.starts_with("object:"))
                .and_then(|r| full_object_pointers.get(r))
                .cloned()
            {
                result.remove("text_excerpt");
                result.insert("text_excerpt_supplied_at".into(), Value::String(pointer));
            }
        }
        if let Some(run) = result.get_mut("result").and_then(Value::as_object_mut) {
            for stream in ["stdout", "stderr"] {
                let Some(s_obj) = run.get_mut(stream).and_then(Value::as_object_mut) else {
                    continue;
                };
                if s_obj.get("text_excerpt").is_some_and(Value::is_string)
                    && !s_obj.contains_key("text_excerpt_supplied_at")
                {
                    if let Some(pointer) = s_obj
                        .get("object")
                        .and_then(Value::as_str)
                        .filter(|r| r.starts_with("object:"))
                        .and_then(|r| full_object_pointers.get(r))
                        .cloned()
                    {
                        s_obj.remove("text_excerpt");
                        s_obj.insert("text_excerpt_supplied_at".into(), Value::String(pointer));
                    }
                }
            }
        }
    }
}
