//! Local OpenAI-compatible Chat Completions wire handling (`llama-server`,
//! Ollama, vLLM, LM Studio, etc. on loopback). Provider events remain native
//! evidence; they are never rewritten as fictitious Responses events.
use super::*;

fn wire_image_detail(detail: ImageDetail) -> &'static str {
    match detail {
        ImageDetail::Auto => "auto",
        ImageDetail::Low => "low",
        ImageDetail::High | ImageDetail::Original => "high",
    }
}

fn user_message(text: &str, images: &[ImageInput]) -> Value {
    if images.is_empty() {
        json!({"role": "user", "content": text})
    } else {
        let mut content = vec![json!({"type": "text", "text": text})];
        for image in images {
            content.push(json!({
                "type": "image_url",
                "image_url": {"url": image.image_url, "detail": wire_image_detail(image.detail)}
            }));
        }
        json!({"role": "user", "content": content})
    }
}

/// Whether the local model's Jinja chat template supports consecutive `role: "user"`
/// messages without throwing a strict-alternation error. Templates like Mistral/Mixtral/
/// Ministral/Devstral/Codestral/Pixtral/Mathstral, Gemma, Granite, and Command-R enforce
/// strict user/assistant alternation, whereas Qwen/ChatML/Llama-3/Phi/GPT-OSS accept
/// consecutive user messages so `llama.cpp` hybrid/recurrent KV checkpoints can preserve
/// the stable persona/workspace prefix across turns.
fn supports_consecutive_user_messages(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    ![
        "mistral",
        "mixtral",
        "ministral",
        "devstral",
        "codestral",
        "pixtral",
        "mathstral",
        "gemma",
        "granite",
        "command-r",
    ]
    .iter()
    .any(|strict| lower.contains(strict))
}

pub(super) fn current_messages(
    profile: &WireProfile,
    model: &str,
    prompt: &str,
    reusable_prefix_bytes: Option<usize>,
    stable_user_prefix_bytes: Option<usize>,
    user_checkpoint_boundaries: &[usize],
    images: &[ImageInput],
) -> Result<Vec<Value>, Failure> {
    let mut out = Vec::with_capacity(4);
    let (prefix_offset, changing_text) = if let Some(boundary) = reusable_prefix_bytes {
        if boundary == 0 || boundary >= prompt.len() || !prompt.is_char_boundary(boundary) {
            return Err(Failure::Configuration);
        }
        let (prefix, changing) = prompt.split_at(boundary);
        let sys = format!("{}\n\n{prefix}", profile.instructions);
        out.push(json!({"role": "system", "content": sys}));
        (boundary, changing)
    } else {
        out.push(json!({"role": "system", "content": profile.instructions}));
        (0, prompt)
    };
    if supports_consecutive_user_messages(model) {
        let boundaries = normalized_user_boundaries(
            prompt,
            prefix_offset,
            stable_user_prefix_bytes,
            user_checkpoint_boundaries,
        );
        if !boundaries.is_empty() {
            let mut cursor = prefix_offset;
            let mut chunks: Vec<&str> = Vec::with_capacity(boundaries.len() + 1);
            for &b in &boundaries {
                let chunk = &prompt[cursor..b];
                if !chunk.is_empty() {
                    chunks.push(chunk);
                }
                cursor = b;
            }
            let tail = &prompt[cursor..];
            if !tail.is_empty() {
                chunks.push(tail);
            }
            if let Some((last, head)) = chunks.split_last() {
                for chunk in head {
                    out.push(user_message(chunk, &[]));
                }
                out.push(user_message(last, images));
                return Ok(out);
            }
        }
    }
    out.push(user_message(changing_text, images));
    Ok(out)
}

fn push_message_respecting_alternation(
    messages: &mut Vec<Value>,
    msg: Value,
    strict_alternation: bool,
) {
    if strict_alternation
        && msg["role"] == "user"
        && messages.last().is_some_and(|prev| prev["role"] == "user")
    {
        if let Some(last) = messages.last_mut() {
            if let (Some(prev_text), Some(next_text)) = (
                last.get("content").and_then(Value::as_str),
                msg.get("content").and_then(Value::as_str),
            ) {
                let merged = if prev_text.is_empty() {
                    next_text.to_owned()
                } else if next_text.is_empty() {
                    prev_text.to_owned()
                } else {
                    format!("{prev_text}\n\n{next_text}")
                };
                last["content"] = Value::String(merged);
                return;
            }
            let prev_is_mergeable = matches!(
                last.get("content"),
                Some(Value::Array(_) | Value::String(_))
            );
            let next_is_mergeable = matches!(
                msg.get("content"),
                Some(Value::Array(_) | Value::String(_))
            );
            if prev_is_mergeable && next_is_mergeable {
                let mut new_parts = match msg.get("content") {
                    Some(Value::Array(arr)) => arr.clone(),
                    Some(Value::String(s)) if !s.is_empty() => {
                        vec![json!({"type": "text", "text": s})]
                    }
                    _ => Vec::new(),
                };
                match last.get_mut("content") {
                    Some(Value::Array(existing)) => {
                        existing.append(&mut new_parts);
                        return;
                    }
                    Some(Value::String(existing_text)) => {
                        let mut combined = Vec::with_capacity(1 + new_parts.len());
                        if !existing_text.is_empty() {
                            combined
                                .push(json!({"type": "text", "text": existing_text.clone()}));
                        }
                        combined.append(&mut new_parts);
                        last["content"] = Value::Array(combined);
                        return;
                    }
                    _ => {}
                }
            }
        }
    }
    messages.push(msg);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn append_turn(
    messages: &mut Vec<Value>,
    profile: &WireProfile,
    model: &str,
    prompt: &str,
    reusable_prefix_bytes: Option<usize>,
    stable_user_prefix_bytes: Option<usize>,
    user_checkpoint_boundaries: &[usize],
    images: &[ImageInput],
) -> Result<(), Failure> {
    let strict_alternation = !supports_consecutive_user_messages(model);
    let mut current = current_messages(
        profile,
        model,
        prompt,
        reusable_prefix_bytes,
        stable_user_prefix_bytes,
        user_checkpoint_boundaries,
        images,
    )?;
    if messages.is_empty() {
        messages.extend(current);
    } else if messages[0]["role"] != "system" {
        if current.len() < 2 {
            return Err(Failure::Configuration);
        }
        let system = current.remove(0);
        messages.insert(0, system);
        for msg in current {
            push_message_respecting_alternation(messages, msg, strict_alternation);
        }
    } else if messages[0] == current[0] {
        if current.len() < 2 {
            return Err(Failure::Configuration);
        }
        for msg in current.into_iter().skip(1) {
            push_message_respecting_alternation(messages, msg, strict_alternation);
        }
    } else {
        // System prompt or reusable prefix changed since turn 0: keep messages[0]
        // intact for KV cache reuse and send the full prompt in this user turn so
        // prompt[..boundary] is never dropped.
        push_message_respecting_alternation(
            messages,
            user_message(prompt, images),
            strict_alternation,
        );
    }
    Ok(())
}

/// Remove JSON Schema conditional keywords (`if`/`then`/`else`/`allOf`), integer
/// width formats, and verbose annotations that slow or break llama.cpp's GBNF
/// schema compiler, recursing structurally so property/definition keys are never
/// deleted. Native adoption in Rust always validates the full contract after
/// generation.
fn sanitize_schema_node(node: &mut Value) {
    if matches!(node, Value::Bool(true)) {
        *node = json!({});
        return;
    }
    let Some(object) = node.as_object_mut() else {
        return;
    };
    // Unwrap schemars-style single-element `allOf: [{"$ref": "..."}]` (which may also
    // carry annotation metadata like description/title) before stripping `allOf`.
    if !object.contains_key("$ref") {
        if let Some(ref_val) = object
            .get("allOf")
            .and_then(Value::as_array)
            .filter(|arr| arr.len() == 1)
            .and_then(|arr| arr[0].as_object())
            .filter(|obj| {
                obj.keys()
                    .all(|k| matches!(k.as_str(), "$ref" | "description" | "title" | "$comment"))
            })
            .and_then(|obj| obj.get("$ref"))
            .filter(|v| v.is_string())
            .cloned()
        {
            object.insert("$ref".into(), ref_val);
        }
    }
    for key in [
        "if",
        "then",
        "else",
        "allOf",
        "$schema",
        "$comment",
        "uniqueItems",
        "description",
        "default",
        "title",
        "examples",
        "readOnly",
        "writeOnly",
        "deprecated",
    ] {
        object.remove(key);
    }
    if object
        .get("format")
        .and_then(Value::as_str)
        .is_some_and(|fmt| {
            matches!(
                fmt,
                "uint8"
                    | "uint16"
                    | "uint32"
                    | "uint64"
                    | "uint"
                    | "int8"
                    | "int16"
                    | "int32"
                    | "int64"
                    | "int"
                    | "float"
                    | "double"
            )
        })
    {
        object.remove("format");
    }
    for key in [
        "$defs",
        "definitions",
        "properties",
        "patternProperties",
        "dependentSchemas",
    ] {
        if let Some(fields) = object.get_mut(key).and_then(Value::as_object_mut) {
            for field_schema in fields.values_mut() {
                sanitize_schema_node(field_schema);
            }
        }
    }
    for key in ["oneOf", "anyOf", "prefixItems"] {
        if let Some(branches) = object.get_mut(key).and_then(Value::as_array_mut) {
            for branch in branches {
                sanitize_schema_node(branch);
            }
        }
    }
    if let Some(items) = object.get_mut("items") {
        match items {
            Value::Array(arr) => {
                for elem in arr {
                    sanitize_schema_node(elem);
                }
            }
            other => sanitize_schema_node(other),
        }
    }
    for key in [
        "additionalItems",
        "contains",
        "not",
        "propertyNames",
        "unevaluatedItems",
        "contentSchema",
    ] {
        if let Some(child) = object.get_mut(key) {
            sanitize_schema_node(child);
        }
    }
    for key in ["additionalProperties", "unevaluatedProperties"] {
        if let Some(child) = object.get_mut(key).filter(|v| v.is_object()) {
            sanitize_schema_node(child);
        }
    }
}

const INVOCATION_CACHE_SENTINEL: &str = "__AP_ORDERED_SCHEMA_INV_SENTINEL_9f3a2c__";
const INVOCATION_CACHE_SENTINEL_JSON: &[u8] = b"\"__AP_ORDERED_SCHEMA_INV_SENTINEL_9f3a2c__\"";
const TIMESTAMP_BOUND_SENTINEL_BASE: i64 = 8_917_342_501_000_000;
const TIMESTAMP_BOUND_SENTINEL_PREFIX: &str = "89173425010000";
const MAX_NORMALIZED_TS_BOUNDS: usize = 16;
const SCHEMA_CACHE_CAP: usize = 16;

type SanitizedSchemaCache = std::sync::Mutex<std::collections::VecDeque<(Value, Value)>>;
type OrderedSchemaCache = std::sync::Mutex<std::collections::VecDeque<(Value, Arc<[u8]>)>>;

fn sanitized_schema_cache() -> &'static SanitizedSchemaCache {
    static SANITIZED_CACHE: std::sync::OnceLock<SanitizedSchemaCache> = std::sync::OnceLock::new();
    SANITIZED_CACHE.get_or_init(|| {
        std::sync::Mutex::new(std::collections::VecDeque::with_capacity(SCHEMA_CACHE_CAP))
    })
}

fn ordered_schema_cache() -> &'static OrderedSchemaCache {
    static ORDERED_SCHEMA_CACHE: std::sync::OnceLock<OrderedSchemaCache> =
        std::sync::OnceLock::new();
    ORDERED_SCHEMA_CACHE.get_or_init(|| {
        std::sync::Mutex::new(std::collections::VecDeque::with_capacity(SCHEMA_CACHE_CAP))
    })
}

fn value_contains_str(value: &Value, needle: &str) -> bool {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
        Value::String(s) => s.len() >= needle.len() && s.contains(needle),
        Value::Array(items) => items.iter().any(|item| value_contains_str(item, needle)),
        Value::Object(map) => map.iter().any(|(k, v)| {
            (k.len() >= needle.len() && k.contains(needle)) || value_contains_str(v, needle)
        }),
    }
}

fn extract_object_invocation_const(
    obj: &serde_json::Map<String, Value>,
) -> Result<Option<&str>, ()> {
    let Some(props_val) = obj.get("properties") else {
        return Ok(None);
    };
    let props = props_val.as_object().ok_or(())?;
    let Some(inv_val) = props.get("invocation") else {
        return Ok(None);
    };
    let inv_obj = inv_val.as_object().ok_or(())?;
    let Some(const_str) = inv_obj.get("const").and_then(Value::as_str) else {
        return Err(());
    };
    let only_safe_keys = inv_obj.iter().all(|(k, v)| {
        k == "const"
            || (matches!(
                k.as_str(),
                "type" | "description" | "title" | "$comment"
            ) && v.is_string())
    });
    if !only_safe_keys {
        return Err(());
    }
    Ok(Some(const_str))
}

fn extract_normalizable_invocation(schema: &Value) -> Option<&str> {
    let root = schema.as_object()?;
    let mut found = extract_object_invocation_const(root).ok()?;
    for branch_key in ["oneOf", "anyOf"] {
        if let Some(branches_val) = root.get(branch_key) {
            let branches = branches_val.as_array()?;
            for branch in branches {
                let branch_obj = branch.as_object()?;
                if let Some(branch_inv) = extract_object_invocation_const(branch_obj).ok()? {
                    match found {
                        Some(prev) if prev != branch_inv => return None,
                        None => found = Some(branch_inv),
                        Some(_) => {}
                    }
                }
            }
        }
    }
    let inv = found?;
    if value_contains_str(schema, INVOCATION_CACHE_SENTINEL) {
        return None;
    }
    Some(inv)
}

fn patch_object_invocation_const(obj: &mut serde_json::Map<String, Value>, replacement: &str) {
    if let Some(const_slot) = obj
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .and_then(|props| props.get_mut("invocation"))
        .and_then(Value::as_object_mut)
        .and_then(|inv| inv.get_mut("const"))
    {
        *const_slot = Value::String(replacement.to_owned());
    }
}

fn patch_schema_invocation_const(schema: &mut Value, replacement: &str) {
    let Some(root) = schema.as_object_mut() else {
        return;
    };
    patch_object_invocation_const(root, replacement);
    for branch_key in ["oneOf", "anyOf"] {
        if let Some(branches) = root.get_mut(branch_key).and_then(Value::as_array_mut) {
            for branch in branches {
                if let Some(branch_obj) = branch.as_object_mut() {
                    patch_object_invocation_const(branch_obj, replacement);
                }
            }
        }
    }
}

fn is_unix_timestamp_property(key: &str) -> bool {
    key.ends_with("_unix") || key.contains("timestamp")
}

fn is_int_json_number(v: &Value) -> bool {
    v.as_number().is_some_and(|n| n.is_i64() || n.is_u64())
}

fn value_contains_ts_sentinel(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(_) => false,
        Value::Number(n) => {
            let range = TIMESTAMP_BOUND_SENTINEL_BASE
                ..(TIMESTAMP_BOUND_SENTINEL_BASE + MAX_NORMALIZED_TS_BOUNDS as i64);
            n.as_i64().is_some_and(|v| range.contains(&v))
                || n.as_f64().is_some_and(|f| {
                    let lo = TIMESTAMP_BOUND_SENTINEL_BASE as f64 - 1.0;
                    let hi =
                        (TIMESTAMP_BOUND_SENTINEL_BASE + MAX_NORMALIZED_TS_BOUNDS as i64) as f64
                            + 1.0;
                    f >= lo && f <= hi
                })
        }
        Value::String(s) => {
            s.len() >= TIMESTAMP_BOUND_SENTINEL_PREFIX.len()
                && s.contains(TIMESTAMP_BOUND_SENTINEL_PREFIX)
        }
        Value::Array(items) => items.iter().any(value_contains_ts_sentinel),
        Value::Object(map) => map.iter().any(|(k, v)| {
            (k.len() >= TIMESTAMP_BOUND_SENTINEL_PREFIX.len()
                && k.contains(TIMESTAMP_BOUND_SENTINEL_PREFIX))
                || value_contains_ts_sentinel(v)
        }),
    }
}

fn prop_has_integer_ts_bound(node: &Value) -> bool {
    let Some(obj) = node.as_object() else {
        return false;
    };
    if [
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
    ]
    .iter()
    .any(|k| obj.get(*k).is_some_and(is_int_json_number))
    {
        return true;
    }
    for key in ["oneOf", "anyOf", "allOf"] {
        if let Some(branches) = obj.get(key).and_then(Value::as_array) {
            if branches.iter().any(prop_has_integer_ts_bound) {
                return true;
            }
        }
    }
    false
}

fn schema_has_normalizable_ts_bounds(node: &Value) -> bool {
    let Some(obj) = node.as_object() else {
        return false;
    };
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        for (prop_name, prop_schema) in props {
            if is_unix_timestamp_property(prop_name) && prop_has_integer_ts_bound(prop_schema) {
                return true;
            }
            if schema_has_normalizable_ts_bounds(prop_schema) {
                return true;
            }
        }
    }
    for key in [
        "$defs",
        "definitions",
        "patternProperties",
        "dependentSchemas",
    ] {
        if let Some(fields) = obj.get(key).and_then(Value::as_object) {
            if fields.values().any(schema_has_normalizable_ts_bounds) {
                return true;
            }
        }
    }
    for key in ["oneOf", "anyOf", "allOf", "prefixItems"] {
        if let Some(branches) = obj.get(key).and_then(Value::as_array) {
            if branches.iter().any(schema_has_normalizable_ts_bounds) {
                return true;
            }
        }
    }
    if let Some(items) = obj.get("items") {
        match items {
            Value::Array(arr) => {
                if arr.iter().any(schema_has_normalizable_ts_bounds) {
                    return true;
                }
            }
            other => {
                if schema_has_normalizable_ts_bounds(other) {
                    return true;
                }
            }
        }
    }
    for key in [
        "additionalProperties",
        "unevaluatedProperties",
        "additionalItems",
        "contains",
        "not",
    ] {
        if let Some(child) = obj.get(key) {
            if schema_has_normalizable_ts_bounds(child) {
                return true;
            }
        }
    }
    false
}

fn replace_ts_bounds_in_prop(node: &mut Value, saved: &mut Vec<serde_json::Number>) {
    let Some(obj) = node.as_object_mut() else {
        return;
    };
    for key in [
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
    ] {
        if saved.len() >= MAX_NORMALIZED_TS_BOUNDS {
            return;
        }
        if let Some(slot) = obj.get_mut(key) {
            if let Some(num) = slot
                .as_number()
                .filter(|n| n.is_i64() || n.is_u64())
                .cloned()
            {
                let sentinel = TIMESTAMP_BOUND_SENTINEL_BASE + (saved.len() as i64);
                saved.push(num);
                *slot = Value::Number(serde_json::Number::from(sentinel));
            }
        }
    }
    for key in ["oneOf", "anyOf", "allOf"] {
        if saved.len() >= MAX_NORMALIZED_TS_BOUNDS {
            return;
        }
        if let Some(branches) = obj.get_mut(key).and_then(Value::as_array_mut) {
            for branch in branches {
                replace_ts_bounds_in_prop(branch, saved);
            }
        }
    }
}

fn replace_schema_ts_bounds_with_sentinels(node: &mut Value, saved: &mut Vec<serde_json::Number>) {
    if saved.len() >= MAX_NORMALIZED_TS_BOUNDS {
        return;
    }
    let Some(obj) = node.as_object_mut() else {
        return;
    };
    if let Some(props) = obj.get_mut("properties").and_then(Value::as_object_mut) {
        for (prop_name, prop_schema) in props.iter_mut() {
            if is_unix_timestamp_property(prop_name) {
                replace_ts_bounds_in_prop(prop_schema, saved);
            }
            replace_schema_ts_bounds_with_sentinels(prop_schema, saved);
        }
    }
    for key in [
        "$defs",
        "definitions",
        "patternProperties",
        "dependentSchemas",
    ] {
        if let Some(fields) = obj.get_mut(key).and_then(Value::as_object_mut) {
            for field_schema in fields.values_mut() {
                replace_schema_ts_bounds_with_sentinels(field_schema, saved);
            }
        }
    }
    for key in ["oneOf", "anyOf", "allOf", "prefixItems"] {
        if let Some(branches) = obj.get_mut(key).and_then(Value::as_array_mut) {
            for branch in branches {
                replace_schema_ts_bounds_with_sentinels(branch, saved);
            }
        }
    }
    if let Some(items) = obj.get_mut("items") {
        match items {
            Value::Array(arr) => {
                for elem in arr {
                    replace_schema_ts_bounds_with_sentinels(elem, saved);
                }
            }
            other => replace_schema_ts_bounds_with_sentinels(other, saved),
        }
    }
    for key in [
        "additionalProperties",
        "unevaluatedProperties",
        "additionalItems",
        "contains",
        "not",
    ] {
        if let Some(child) = obj.get_mut(key) {
            replace_schema_ts_bounds_with_sentinels(child, saved);
        }
    }
}

fn restore_ts_bound_sentinels(node: &mut Value, saved: &[serde_json::Number]) {
    if saved.is_empty() {
        return;
    }
    match node {
        Value::Number(n) => {
            if let Some(val) = n.as_i64() {
                if val >= TIMESTAMP_BOUND_SENTINEL_BASE {
                    let idx = (val - TIMESTAMP_BOUND_SENTINEL_BASE) as usize;
                    if let Some(orig) = saved.get(idx) {
                        *n = orig.clone();
                    }
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                restore_ts_bound_sentinels(item, saved);
            }
        }
        Value::Object(map) => {
            for value in map.values_mut() {
                restore_ts_bound_sentinels(value, saved);
            }
        }
        Value::Null | Value::Bool(_) | Value::String(_) => {}
    }
}

struct SchemaCachePatch<'a> {
    invocation: Option<&'a str>,
    ts_bounds: Vec<serde_json::Number>,
}

fn normalize_schema_for_cache<'a>(schema: &'a Value) -> Option<(Value, SchemaCachePatch<'a>)> {
    let invocation = extract_normalizable_invocation(schema);
    let can_normalize_ts =
        schema_has_normalizable_ts_bounds(schema) && !value_contains_ts_sentinel(schema);
    if invocation.is_none() && !can_normalize_ts {
        return None;
    }
    let mut normalized = schema.clone();
    if invocation.is_some() {
        patch_schema_invocation_const(&mut normalized, INVOCATION_CACHE_SENTINEL);
    }
    let mut ts_bounds = Vec::new();
    if can_normalize_ts {
        replace_schema_ts_bounds_with_sentinels(&mut normalized, &mut ts_bounds);
    }
    if invocation.is_none() && ts_bounds.is_empty() {
        return None;
    }
    Some((
        normalized,
        SchemaCachePatch {
            invocation,
            ts_bounds,
        },
    ))
}

fn restore_schema_cache_patch(schema: &mut Value, patch: &SchemaCachePatch<'_>) {
    if let Some(inv_str) = patch.invocation {
        patch_schema_invocation_const(schema, inv_str);
    }
    restore_ts_bound_sentinels(schema, &patch.ts_bounds);
}

fn extend_replacing_ts_sentinels(
    out: &mut Vec<u8>,
    haystack: &[u8],
    saved: &[serde_json::Number],
) {
    let prefix = TIMESTAMP_BOUND_SENTINEL_PREFIX.as_bytes();
    let full_len = prefix.len() + 2;
    let mut cursor = 0;
    while let Some(rel) = find_subslice(&haystack[cursor..], prefix) {
        let match_start = cursor + rel;
        if match_start + full_len <= haystack.len() {
            let d0 = haystack[match_start + prefix.len()];
            let d1 = haystack[match_start + prefix.len() + 1];
            if d0.is_ascii_digit() && d1.is_ascii_digit() {
                let slot = ((d0 - b'0') as usize) * 10 + ((d1 - b'0') as usize);
                if let Some(orig) = saved.get(slot) {
                    out.extend_from_slice(&haystack[cursor..match_start]);
                    let rendered = orig.to_string();
                    out.extend_from_slice(rendered.as_bytes());
                    cursor = match_start + full_len;
                    continue;
                }
            }
        }
        let advance = match_start + prefix.len();
        out.extend_from_slice(&haystack[cursor..advance]);
        cursor = advance;
    }
    out.extend_from_slice(&haystack[cursor..]);
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let second = needle.get(1).copied();
    let max_start = haystack.len() - needle.len();
    let mut idx = 0;
    while idx <= max_start {
        let off = haystack[idx..=max_start].iter().position(|&b| b == first)?;
        let pos = idx + off;
        if second.is_none_or(|b1| haystack[pos + 1] == b1) && haystack[pos..].starts_with(needle) {
            return Some(pos);
        }
        idx = pos + 1;
    }
    None
}

fn extend_replacing_bytes(
    out: &mut Vec<u8>,
    haystack: &[u8],
    needle: &[u8],
    replacement: &[u8],
) {
    if needle.is_empty() {
        out.extend_from_slice(haystack);
        return;
    }
    let mut cursor = 0;
    while let Some(rel) = find_subslice(&haystack[cursor..], needle) {
        let match_start = cursor + rel;
        out.extend_from_slice(&haystack[cursor..match_start]);
        out.extend_from_slice(replacement);
        cursor = match_start + needle.len();
    }
    out.extend_from_slice(&haystack[cursor..]);
}

pub(super) fn sanitize_schema_for_gbnf(schema: &Value) -> Value {
    let cache = sanitized_schema_cache();
    if let Some((normalized_raw, patch)) = normalize_schema_for_cache(schema) {
        {
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = guard.iter().rposition(|(raw, _)| raw == &normalized_raw) {
                let mut cleaned = guard[pos].1.clone();
                if pos + 1 < guard.len() {
                    if let Some(entry) = guard.remove(pos) {
                        guard.push_back(entry);
                    }
                }
                drop(guard);
                restore_schema_cache_patch(&mut cleaned, &patch);
                return cleaned;
            }
        }
        let mut cleaned_tpl = normalized_raw.clone();
        sanitize_schema_node(&mut cleaned_tpl);
        let mut cleaned = cleaned_tpl.clone();
        {
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.iter().any(|(raw, _)| raw == &normalized_raw) {
                if guard.len() >= SCHEMA_CACHE_CAP {
                    guard.pop_front();
                }
                guard.push_back((normalized_raw, cleaned_tpl));
            }
        }
        restore_schema_cache_patch(&mut cleaned, &patch);
        return cleaned;
    }

    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.iter().rposition(|(raw, _)| raw == schema) {
            let cleaned = guard[pos].1.clone();
            if pos + 1 < guard.len() {
                if let Some(entry) = guard.remove(pos) {
                    guard.push_back(entry);
                }
            }
            return cleaned;
        }
    }
    let mut cleaned = schema.clone();
    sanitize_schema_node(&mut cleaned);
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.iter().any(|(raw, _)| raw == schema) {
            if guard.len() >= SCHEMA_CACHE_CAP {
                guard.pop_front();
            }
            guard.push_back((schema.clone(), cleaned.clone()));
        }
    }
    cleaned
}

/// Causal semantic field rank for `llama.cpp`'s JSON-Schema-to-GBNF compiler.
/// `llama.cpp` preserves the serialized JSON key order of every `"properties"` map
/// (`nlohmann::ordered_json`) when emitting GBNF object rules, whereas Rust's
/// `serde_json::Map` (`BTreeMap`) sorts keys alphabetically — which would force
/// local LLMs to emit `"input"` before `"tool"`, enum payloads before `"kind"`,
/// and `"continuation"` before `"operations"` / `"work"`. Emitting `"properties"`
/// in causal order here keeps `serde_json` canonical digests completely untouched
/// while giving local models natural autoregressive generation order.
fn schema_property_rank(key: &str) -> usize {
    match key {
        // Tagged enum discriminators & Decision header always first
        "kind" => 0,
        "version" => 0,
        "invocation" => 1,
        // Work judgment & Assessment probe fields
        "work" => 10,
        "status" => 11,
        "judgment" => 11,
        "proposed_action" => 12,
        "open_result" => 13,
        "communication" => 13,
        "basis" => 14,
        "remaining_uncertainty" => 14,
        "independent" => 15,
        "considered_experience" => 16,
        // Operations BEFORE maintenance & reply so concrete tool calls are planned
        // and operation IDs exist before being cited or summarized to the user
        "operations" => 20,
        // Operation & anchor fields: tool FIRST so oneOf Operation branches discriminate
        // on the very first key without GBNF stack fan-out, then id -> input.
        "tool" => 21,
        "decision" => 21,
        "id" => 22,
        "outcome" => 22,
        "to" => 22,
        "offer" => 22,
        "agreement" => 22,
        "brief" => 22,
        "subject" => 22,
        "situation" => 22,
        "replay_decision" => 22,
        // peer.respond input: accept -> commitment -> reason
        // persona.initialize input: package -> biases -> named_parameters
        // work.propose_agreement: brief -> base -> title -> scope -> terms
        // work.agreement_position: agreement -> position -> previous -> reason
        // workspace.edit: path -> expected_sha256 -> old_text -> new_text -> replace_all
        // result.review: subject -> criterion -> expected_mandate -> verdict -> finding -> evidence
        // result.deliver: title -> scope -> artifacts -> supported_use -> review_inputs -> reviews -> dispatches -> evidence -> remaining
        "accept" => 23,
        "package" => 23,
        "hidden_units" => 23,
        "base" => 23,
        "position" => 23,
        "criterion" => 23,
        "commitment" => 24,
        "persona" => 24,
        "question" => 24,
        "title" => 24,
        "path" => 24,
        "expected_mandate" => 24,
        // Maintenance & development fields right after operations
        "maintenance" => 25,
        "contract" => 25,
        "scope" => 25,
        "expected_sha256" => 25,
        "verdict" => 25,
        "predecessor" => 26,
        "terms" => 26,
        "old_text" => 26,
        "finding" => 26,
        "artifacts" => 26,
        "previous" => 27,
        "new_text" => 27,
        "supported_use" => 27,
        "intent" => 28,
        "contribution" => 28,
        "replace_all" => 28,
        "review_inputs" => 28,
        // NamedEdit fields: selector -> input -> channel -> expected -> value
        "bias" => 29,
        "reviews" => 29,
        // Model transition, next context, & continuation before user-facing reply
        "next_model" => 30,
        "output" => 30,
        "dispatches" => 30,
        "hidden_unit" => 31,
        "hidden_bias" => 32,
        "input" => 33,
        "channel" => 34,
        "next_context" => 35,
        "expected" => 35,
        "biases" => 35,
        "named_parameters" => 36,
        "parameters" => 37,
        // Continuation & maintenance/model-transition secondary fields
        "continuation" => 40,
        "plan" => 40,
        "when" => 41,
        "model" => 42,
        "approach" => 42,
        "candidate" => 43,
        "alternative" => 43,
        "expected_model" => 44,
        "watch_for" => 44,
        "current_development" => 45,
        "edits" => 45,
        "follow_up" => 46,
        "prediction" => 46,
        "preserve" => 47,
        "alternative_explanation" => 48,
        "protect" => 49,
        // Context, excerpt, & appraisal secondary fields
        "appraisal" => 51,
        "reference" => 51,
        "axis" => 52,
        "start" => 52,
        "value" => 53,
        "end" => 53,
        "features" => 54,
        "alternatives" => 55,
        "text" => 55,
        "evaluation" => 56,
        "tools" => 57,
        "references" => 58,
        "working_note" => 59,
        // User-facing reply & birth note AFTER operations, maintenance, next_model,
        // next_context, and continuation so models plan concrete actions before writing prose.
        "reply" => 60,
        "reply_to" => 61,
        "note" => 62,
        // Common secondary fields
        "action" => 70,
        "purpose" => 71,
        "reason" => 72,
        "evidence" => 73,
        "interpretation" => 74,
        "remaining" => 75,
        "reconsideration" => 76,
        "revisit" => 76,
        "condition" => 77,
        "at_unix" => 78,
        "event_kind" => 79,
        "on_events" => 80,
        "on_peer_settled" => 81,
        "on_peer_publication" => 82,
        "peer" => 83,
        "wake_at_unix" => 84,
        _ => 100,
    }
}

fn write_json_ordered(
    out: &mut Vec<u8>,
    value: &Value,
    in_schema: bool,
    order_keys: bool,
    allow_schema_cache: bool,
) -> Result<(), Failure> {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            serde_json::to_writer(&mut *out, value).map_err(|_| Failure::Configuration)?;
        }
        Value::Array(items) => {
            if !in_schema {
                serde_json::to_writer(&mut *out, value).map_err(|_| Failure::Configuration)?;
                return Ok(());
            }
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_json_ordered(out, item, in_schema, false, allow_schema_cache)?;
            }
            out.push(b']');
        }
        Value::Object(map) => {
            out.push(b'{');
            if in_schema && order_keys {
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                entries.sort_by(|(a, _), (b, _)| {
                    schema_property_rank(a)
                        .cmp(&schema_property_rank(b))
                        .then_with(|| a.cmp(b))
                });
                for (idx, (k, v)) in entries.into_iter().enumerate() {
                    if idx > 0 {
                        out.push(b',');
                    }
                    serde_json::to_writer(&mut *out, k).map_err(|_| Failure::Configuration)?;
                    out.push(b':');
                    let child_in_schema = in_schema || k == "schema";
                    let child_order_keys = child_in_schema && !order_keys && k == "properties";
                    write_json_ordered(
                        out,
                        v,
                        child_in_schema,
                        child_order_keys,
                        allow_schema_cache,
                    )?;
                }
            } else {
                for (idx, (k, v)) in map.iter().enumerate() {
                    if idx > 0 {
                        out.push(b',');
                    }
                    serde_json::to_writer(&mut *out, k).map_err(|_| Failure::Configuration)?;
                    out.push(b':');
                    if !in_schema && k == "messages" {
                        write_messages_fast(&mut *out, v)?;
                    } else if !in_schema && k == "schema" && allow_schema_cache {
                        write_cached_ordered_schema(&mut *out, v)?;
                    } else {
                        let child_in_schema = in_schema || k == "schema";
                        let child_order_keys = child_in_schema && !order_keys && k == "properties";
                        write_json_ordered(
                            out,
                            v,
                            child_in_schema,
                            child_order_keys,
                            allow_schema_cache,
                        )?;
                    }
                }
            }
            out.push(b'}');
        }
    }
    Ok(())
}

fn write_cached_ordered_schema(out: &mut Vec<u8>, schema: &Value) -> Result<(), Failure> {
    let cache = ordered_schema_cache();
    if let Some((normalized, patch)) = normalize_schema_for_cache(schema) {
        let cached_tpl = {
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = guard.iter().rposition(|(s, _)| s == &normalized) {
                let bytes = Arc::clone(&guard[pos].1);
                if pos + 1 < guard.len() {
                    if let Some(entry) = guard.remove(pos) {
                        guard.push_back(entry);
                    }
                }
                Some(bytes)
            } else {
                None
            }
        };
        let tpl_bytes = if let Some(bytes) = cached_tpl {
            bytes
        } else {
            let mut buf = Vec::with_capacity(40_960);
            write_json_ordered(&mut buf, &normalized, true, false, false)?;
            let arc: Arc<[u8]> = Arc::from(buf);
            {
                let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
                if !guard.iter().any(|(s, _)| s == &normalized) {
                    if guard.len() >= SCHEMA_CACHE_CAP {
                        guard.pop_front();
                    }
                    guard.push_back((normalized, Arc::clone(&arc)));
                }
            }
            arc
        };
        out.reserve(tpl_bytes.len());
        match (patch.invocation, patch.ts_bounds.is_empty()) {
            (Some(inv_str), true) => {
                let inv_json = serde_json::to_vec(&inv_str).map_err(|_| Failure::Configuration)?;
                extend_replacing_bytes(out, &tpl_bytes, INVOCATION_CACHE_SENTINEL_JSON, &inv_json);
            }
            (None, false) => {
                extend_replacing_ts_sentinels(out, &tpl_bytes, &patch.ts_bounds);
            }
            (Some(inv_str), false) => {
                let inv_json = serde_json::to_vec(&inv_str).map_err(|_| Failure::Configuration)?;
                let mut stage1 = Vec::with_capacity(tpl_bytes.len());
                extend_replacing_ts_sentinels(&mut stage1, &tpl_bytes, &patch.ts_bounds);
                extend_replacing_bytes(out, &stage1, INVOCATION_CACHE_SENTINEL_JSON, &inv_json);
            }
            (None, true) => {
                out.extend_from_slice(&tpl_bytes);
            }
        }
        return Ok(());
    }

    let cached = {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.iter().rposition(|(s, _)| s == schema) {
            let bytes = Arc::clone(&guard[pos].1);
            if pos + 1 < guard.len() {
                if let Some(entry) = guard.remove(pos) {
                    guard.push_back(entry);
                }
            }
            Some(bytes)
        } else {
            None
        }
    };
    if let Some(bytes) = cached {
        out.extend_from_slice(&bytes);
        return Ok(());
    }
    let mut buf = Vec::with_capacity(40_960);
    write_json_ordered(&mut buf, schema, true, false, false)?;
    out.extend_from_slice(&buf);
    let arc: Arc<[u8]> = Arc::from(buf);
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.iter().any(|(s, _)| s == schema) {
            if guard.len() >= SCHEMA_CACHE_CAP {
                guard.pop_front();
            }
            guard.push_back((schema.clone(), arc));
        }
    }
    Ok(())
}

/// Fast serializer for Chat Completions `messages`: emits byte-identical output
/// to `serde_json::to_writer`, while writing already-validated RFC-4648 data:image
/// Base64 URLs (`[A-Za-z0-9+/=:,;]`, zero characters needing JSON escaping) via
/// bulk `extend_from_slice` instead of byte-by-byte escape scanning.
fn write_messages_fast(out: &mut Vec<u8>, messages: &Value) -> Result<(), Failure> {
    let Some(arr) = messages.as_array() else {
        return serde_json::to_writer(out, messages).map_err(|_| Failure::Configuration);
    };
    let has_safe_large_image = arr.iter().any(|m| {
        m.get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts.iter().any(|p| {
                    p.get("image_url")
                        .and_then(|iu| iu.get("url"))
                        .and_then(Value::as_str)
                        .is_some_and(|u| u.len() >= 4096 && super::is_known_safe_data_image_url(u))
                })
            })
    });
    if !has_safe_large_image {
        return serde_json::to_writer(out, messages).map_err(|_| Failure::Configuration);
    }
    out.push(b'[');
    for (m_idx, msg) in arr.iter().enumerate() {
        if m_idx > 0 {
            out.push(b',');
        }
        let Some(m_obj) = msg.as_object() else {
            serde_json::to_writer(&mut *out, msg).map_err(|_| Failure::Configuration)?;
            continue;
        };
        out.push(b'{');
        for (k_idx, (k, v)) in m_obj.iter().enumerate() {
            if k_idx > 0 {
                out.push(b',');
            }
            serde_json::to_writer(&mut *out, k).map_err(|_| Failure::Configuration)?;
            out.push(b':');
            if k == "content" {
                if let Some(parts) = v.as_array() {
                    out.push(b'[');
                    for (p_idx, part) in parts.iter().enumerate() {
                        if p_idx > 0 {
                            out.push(b',');
                        }
                        if let Some(p_obj) = part.as_object() {
                            if p_obj.len() == 2
                                && p_obj.get("type").and_then(Value::as_str) == Some("image_url")
                            {
                                if let Some(iu) = p_obj.get("image_url").and_then(Value::as_object) {
                                    if iu.len() == 2 {
                                        if let (Some(detail), Some(url)) = (
                                            iu.get("detail").and_then(Value::as_str),
                                            iu.get("url").and_then(Value::as_str),
                                        ) {
                                            if super::is_known_safe_data_image_url(url)
                                                && matches!(detail, "auto" | "low" | "high")
                                            {
                                                out.extend_from_slice(br#"{"image_url":{"detail":""#);
                                                out.extend_from_slice(detail.as_bytes());
                                                out.extend_from_slice(br#"","url":""#);
                                                out.extend_from_slice(url.as_bytes());
                                                out.extend_from_slice(br#""},"type":"image_url"}"#);
                                                continue;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        serde_json::to_writer(&mut *out, part).map_err(|_| Failure::Configuration)?;
                    }
                    out.push(b']');
                    continue;
                }
            }
            serde_json::to_writer(&mut *out, v).map_err(|_| Failure::Configuration)?;
        }
        out.push(b'}');
    }
    out.push(b']');
    Ok(())
}

fn approx_chat_body_bytes(body: &Value) -> usize {
    let mut est = 8192usize;
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        for m in msgs {
            if let Some(s) = m.get("content").and_then(Value::as_str) {
                est = est.saturating_add(s.len());
            } else if let Some(parts) = m.get("content").and_then(Value::as_array) {
                for p in parts {
                    if let Some(s) = p.get("text").and_then(Value::as_str) {
                        est = est.saturating_add(s.len());
                    } else if let Some(u) = p
                        .get("image_url")
                        .and_then(|iu| iu.get("url"))
                        .and_then(Value::as_str)
                    {
                        est = est.saturating_add(u.len());
                    }
                }
            }
        }
    }
    est + 32_768
}

/// Serialize a Chat Completions body preserving causal property order inside
/// `response_format.json_schema.schema` for `llama.cpp`'s GBNF compiler.
pub(super) fn encode_body(body: &Value) -> Result<Vec<u8>, Failure> {
    let mut out = Vec::with_capacity(approx_chat_body_bytes(body));
    write_json_ordered(&mut out, body, false, false, true)?;
    Ok(out)
}

fn is_harmony_reasoning_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("gpt-oss") || lower.contains("gpt_oss") || lower.contains("harmony")
}

#[allow(clippy::too_many_arguments)]
pub(super) fn body(
    profile: &WireProfile,
    model: &str,
    effort: &str,
    prompt: &str,
    reusable_prefix_bytes: Option<usize>,
    stable_user_prefix_bytes: Option<usize>,
    user_checkpoint_boundaries: &[usize],
    images: &[ImageInput],
    input_history: Option<&InputHistory>,
    schema: &Value,
    max_output_tokens: Option<u64>,
    include_llama_cpp_extensions: bool,
    include_chat_template_kwargs: bool,
    preferred_slot_id: Option<i32>,
) -> Result<Value, Failure> {
    if max_output_tokens == Some(0) {
        return Err(Failure::Configuration);
    }
    let mut messages = input_history
        .map(|h| h.items(model, profile))
        .transpose()?
        .unwrap_or_default();
    // Only split into consecutive `role: "user"` messages for `llama-server`
    // (`include_llama_cpp_extensions`), where hybrid models (Qwen3.5/MiniCPM5)
    // create recurrent KV/SSM checkpoints on message boundaries. Token-level
    // PagedAttention/RadixAttention servers (vLLM/SGLang/vllm-torchtpu) reuse
    // exact token prefixes without injecting `<|im_end|><|im_start|>user` mid-JSON.
    let (effective_stable_user_prefix_bytes, effective_user_checkpoint_boundaries): (
        Option<usize>,
        &[usize],
    ) = if include_llama_cpp_extensions {
        (stable_user_prefix_bytes, user_checkpoint_boundaries)
    } else {
        (None, &[])
    };
    append_turn(
        &mut messages,
        profile,
        model,
        prompt,
        reusable_prefix_bytes,
        effective_stable_user_prefix_bytes,
        effective_user_checkpoint_boundaries,
        images,
    )?;

    let response_format = if schema == &json_object_schema() {
        json!({"type": "json_object"})
    } else {
        let cleaned = sanitize_schema_for_gbnf(schema);
        json!({
            "type": "json_schema",
            "json_schema": {
                "name": "persona_decision",
                "strict": false,
                "schema": cleaned,
            }
        })
    };

    // Control Jinja thinking / Harmony reasoning templates (Qwen3 / Qwen3.5 / DeepSeek-R1 /
    // GPT-OSS Harmony) via effort: default/low/minimal/none disable invisible <think> chains
    // (`reasoning_effort: "none"` for non-Harmony `llama-server` models, `"low"` for Harmony
    // `gpt-oss` models) for 3-8x faster structured GBNF decisions; medium/high/xhigh enable
    // deeper reasoning explicitly.
    let effort_norm = effort.trim().to_ascii_lowercase();
    let enable_thinking = matches!(
        effort_norm.as_str(),
        "medium" | "high" | "xhigh" | "max"
    );
    let harmony = is_harmony_reasoning_model(model);
    let reasoning_effort = match effort_norm.as_str() {
        "high" | "xhigh" | "max" => "high",
        "medium" => "medium",
        _ if harmony => "low",
        _ => "none",
    };

    let mut body = json!({
        "model": model,
        "stream": true,
        "stream_options": {"include_usage": true},
        "temperature": super::CHAT_COMPLETIONS_TEMPERATURE,
        "messages": messages,
        "response_format": response_format,
    });
    if profile.id != AccessMode::RemoteEndpoint.profile() {
        body["presence_penalty"] = json!(super::CHAT_COMPLETIONS_PRESENCE_PENALTY);
    }
    if include_llama_cpp_extensions {
        body["cache_prompt"] = json!(true);
        body["reasoning_effort"] = json!(reasoning_effort);
        body["repeat_last_n"] = json!(256);
        if let Some(slot_id) = preferred_slot_id {
            body["id_slot"] = json!(slot_id);
        }
    } else if include_chat_template_kwargs && harmony {
        body["reasoning_effort"] = json!(reasoning_effort);
    }
    if include_chat_template_kwargs {
        body["chat_template_kwargs"] = json!({"enable_thinking": enable_thinking});
    }
    if let Some(max) = max_output_tokens {
        body["max_tokens"] = json!(max);
    }
    Ok(body)
}

pub(super) fn retained_decision_matches(items: &Value, expected: &[u8]) -> Option<bool> {
    let Some(output) = items["terminal_output"].as_array() else {
        return Some(false);
    };
    if items["format"] != output_items::CHAT_COMPLETIONS_FORMAT
        || !items["completed_item_events"]
            .as_object()
            .is_some_and(serde_json::Map::is_empty)
        || output.len() != 1
        || output[0]["role"] != "assistant"
        || output[0]["content"].as_str().map(str::as_bytes) != Some(expected)
    {
        return Some(false);
    }
    if let Some(hash) = items.get("decision_input_sha256") {
        if *hash != digest(expected) {
            return Some(false);
        }
    }
    Some(true)
}

/// Extract clean JSON object if a local model wrapped it in `<think>...</think>`
/// or markdown code fences (defense-in-depth for external OpenAI-compatible servers).
pub(super) fn normalize_carrier_json(raw: &str) -> String {
    let mut s = raw.trim();
    if s.starts_with('{') && serde_json::from_str::<Value>(s).is_ok_and(|v| v.is_object()) {
        return s.to_owned();
    }
    while let Some(rest) = s.strip_prefix("<think>") {
        if let Some(end) = rest.find("</think>") {
            s = rest[end + "</think>".len()..].trim();
        } else {
            break;
        }
    }
    if !s.starts_with('{') && !s.starts_with("```") {
        if let Some(end) = s.find("</think>") {
            s = s[end + "</think>".len()..].trim();
            while let Some(rest) = s.strip_prefix("<think>") {
                if let Some(end) = rest.find("</think>") {
                    s = rest[end + "</think>".len()..].trim();
                } else {
                    break;
                }
            }
        }
    }
    fn strip_fence_inner(inner_raw: &str) -> &str {
        let is_fence_tag = |tag: &str| {
            tag.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        };
        if let Some((first_line, rest)) = inner_raw.split_once('\n') {
            let tag = first_line.trim();
            if tag.is_empty() || is_fence_tag(tag) {
                rest.trim()
            } else {
                inner_raw.trim()
            }
        } else {
            let trimmed = inner_raw.trim();
            if trimmed.starts_with('{') {
                trimmed
            } else if let Some((tag, rest)) = trimmed.split_once(char::is_whitespace) {
                if !tag.is_empty() && is_fence_tag(tag) {
                    rest.trim()
                } else {
                    trimmed
                }
            } else {
                trimmed
            }
        }
    }
    if let Some(after_open) = s.strip_prefix("```") {
        if let Some(inner_raw) = after_open.strip_suffix("```") {
            s = strip_fence_inner(inner_raw);
        }
    }
    if s.starts_with('{') && serde_json::from_str::<Value>(s).is_ok_and(|v| v.is_object()) {
        return s.to_owned();
    }
    // Handle prose surrounding a single fenced JSON block (even if JSON string
    // values inside contain escaped markdown code fences).
    if let (Some(open), Some(close)) = (s.find("```"), s.rfind("```")) {
        if open + 3 < close {
            let candidate = strip_fence_inner(&s[open + 3..close]);
            if candidate.starts_with('{')
                && serde_json::from_str::<Value>(candidate).is_ok_and(|v| v.is_object())
            {
                return candidate.to_owned();
            }
        }
    }
    s.to_owned()
}

fn merge_max(slot: &mut Option<u64>, value: u64) {
    *slot = Some(slot.map_or(value, |prev| prev.max(value)));
}

/// Locate the start of the root JSON decision object during incremental streaming,
/// skipping closed `<think>...</think>` blocks and opening ```` ```json ```` fences
/// without ever exposing unclosed thinking tokens.
pub(super) fn streaming_carrier_json_tail(raw: &str) -> Option<&str> {
    let mut s = raw.trim_start();
    if s.is_empty() {
        return None;
    }
    if s.starts_with('{') {
        return Some(s);
    }
    while let Some(rest) = s.strip_prefix("<think>") {
        let end = rest.find("</think>")?;
        s = rest[end + "</think>".len()..].trim_start();
    }
    if "<think>".starts_with(s) || s.starts_with("<think") {
        return None;
    }
    if !s.starts_with('{') && !s.starts_with("```") {
        if let Some(end) = s.find("</think>") {
            s = s[end + "</think>".len()..].trim_start();
            while let Some(rest) = s.strip_prefix("<think>") {
                let end = rest.find("</think>")?;
                s = rest[end + "</think>".len()..].trim_start();
            }
        } else {
            return None;
        }
    }
    if let Some(after_open) = s.strip_prefix("```") {
        if let Some((first_line, rest)) = after_open.split_once('\n') {
            let tag = first_line.trim();
            if tag.is_empty()
                || tag
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                s = rest.trim_start();
            } else {
                s = after_open.trim_start();
            }
        } else if let Some(brace_idx) = after_open.find('{') {
            s = &after_open[brace_idx..];
        } else {
            return None;
        }
    }
    s.starts_with('{').then_some(s)
}

fn reasoning_text(obj: &Value) -> Option<&str> {
    obj["reasoning_content"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| obj["reasoning"].as_str().filter(|s| !s.is_empty()))
}

fn classify_chat_error(err: &Value, is_colab: bool) -> error_classify::RemoteErrorLabels {
    let raw_type = err.get("type").and_then(Value::as_str);
    let raw_code = err.get("code").and_then(Value::as_str);
    let raw_msg = err
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| err.as_str());

    let is_context_overflow = raw_type == Some("exceed_context_size_error")
        || raw_code == Some("context_length_exceeded")
        || raw_code == Some("exceed_context_size_error")
        || raw_msg.is_some_and(http_error::is_context_length_exceeded_message);
    if is_context_overflow {
        return error_classify::RemoteErrorLabels {
            error_type: Some("invalid_request_error"),
            error_code: Some("context_length_exceeded"),
            error_type_sha256: None,
            error_code_sha256: None,
        };
    }

    if is_colab {
        let is_colab_quota_exhausted = raw_type == Some("compute_units_exhausted")
            || raw_code == Some("compute_units_exhausted")
            || raw_msg.is_some_and(http_error::is_colab_quota_exhausted_message);
        if is_colab_quota_exhausted {
            return error_classify::RemoteErrorLabels {
                error_type: Some("insufficient_quota"),
                error_code: Some("insufficient_quota"),
                error_type_sha256: None,
                error_code_sha256: None,
            };
        }
    }

    let mut classified =
        error_classify::classify_remote_error(err.get("type"), err.get("code"), raw_msg);
    match raw_type {
        Some(
            "ServiceUnavailableError"
            | "EngineDeadError"
            | "TimeoutError"
            | "ReadTimeout"
            | "GatewayTimeout"
            | "APITimeoutError"
            | "RequestTimeout"
            | "ConnectionError"
            | "APIConnectionError"
            | "BadGateway",
        ) => {
            classified.error_type = Some("service_unavailable_error");
            classified.error_type_sha256 = None;
        }
        Some("OverloadedError") => {
            classified.error_type = Some("overloaded_error");
            classified.error_type_sha256 = None;
        }
        Some("runtime_disconnected" | "colab_runtime_disconnected" | "proxy_error")
            if is_colab =>
        {
            classified.error_type = Some("service_unavailable_error");
            classified.error_type_sha256 = None;
        }
        Some("BadRequestError" | "bad_request_error") => {
            classified.error_type = Some("invalid_request_error");
            classified.error_type_sha256 = None;
        }
        Some("NotFoundError") => {
            classified.error_type = Some("not_found_error");
            classified.error_type_sha256 = None;
        }
        Some("InternalServerError") => {
            classified.error_type = Some("server_error");
            classified.error_type_sha256 = None;
        }
        _ => {}
    }
    if classified.error_type.is_none() {
        classified.error_type = Some("unrecognized");
    }

    if is_colab
        && classified.error_code != Some("insufficient_quota")
        && classified.error_type != Some("insufficient_quota")
    {
        if raw_msg.is_some_and(http_error::is_colab_auth_error_message) {
            classified.error_type = Some("authentication_error");
            classified.error_type_sha256 = None;
        } else if raw_msg.is_some_and(http_error::is_colab_permission_error_message) {
            classified.error_type = Some("permission_error");
            classified.error_type_sha256 = None;
        } else if classified.error_type != Some("authentication_error")
            && classified.error_type != Some("permission_error")
            && raw_msg.is_some_and(http_error::is_colab_runtime_disconnected_message)
        {
            classified.error_type = Some("service_unavailable_error");
            classified.error_type_sha256 = None;
        }
    }

    if classified.error_type == Some("unrecognized")
        && classified.error_code != Some("insufficient_quota")
        && classified.error_code != Some("rate_limit_exceeded")
        && raw_msg.is_some_and(http_error::is_transient_transport_error_message)
    {
        classified.error_type = Some("service_unavailable_error");
        classified.error_type_sha256 = None;
    }

    classified
}

/// Cap on SSE keepalive comments (`: keep-alive`) allowed to refresh the
/// stream idle timer during long prompt evaluations (120 * 15s = 30 min,
/// still bounded by the outer total request timeout).
const MAX_KEEPALIVE_PROGRESS_BUMPS: u64 = 120;

fn de_null_or_empty_str<'de, 'a, D>(
    deserializer: D,
) -> Result<Option<std::borrow::Cow<'a, str>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Option<std::borrow::Cow<'static, str>>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("null or empty string")
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            if !v.is_empty() {
                return Err(E::custom("non-empty refusal"));
            }
            Ok(Some(std::borrow::Cow::Borrowed("")))
        }
    }
    deserializer.deserialize_any(Visitor)
}

fn de_null_or_scalar<'de, D>(deserializer: D) -> Result<(), D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("null or JSON scalar")
        }
        fn visit_unit<E>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_none<E>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_bool<E>(self, _: bool) -> Result<(), E> {
            Ok(())
        }
        fn visit_i64<E>(self, _: i64) -> Result<(), E> {
            Ok(())
        }
        fn visit_u64<E>(self, _: u64) -> Result<(), E> {
            Ok(())
        }
        fn visit_f64<E>(self, _: f64) -> Result<(), E> {
            Ok(())
        }
        fn visit_borrowed_str<E>(self, _: &'de str) -> Result<(), E> {
            Ok(())
        }
        fn visit_str<E>(self, _: &str) -> Result<(), E> {
            Ok(())
        }
        fn visit_string<E>(self, _: String) -> Result<(), E> {
            Ok(())
        }
    }
    deserializer.deserialize_any(Visitor)
}

fn de_null_or_empty_seq<'de, D>(deserializer: D) -> Result<(), D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("null or empty array")
        }
        fn visit_unit<E>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_none<E>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::custom("non-empty array"));
            }
            Ok(())
        }
    }
    deserializer.deserialize_any(Visitor)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct FastPromptProgress {
    #[serde(default)]
    total: Option<u64>,
    #[serde(default)]
    cache: Option<u64>,
    #[serde(default)]
    processed: Option<u64>,
    #[serde(default)]
    time_ms: Option<f64>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FastDelta<'a> {
    #[serde(default, borrow)]
    role: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    content: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    reasoning_content: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    reasoning: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, deserialize_with = "de_null_or_empty_str")]
    refusal: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, deserialize_with = "de_null_or_empty_seq")]
    tool_calls: (),
    #[serde(default, deserialize_with = "de_null_or_empty_seq")]
    annotations: (),
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FastChoice<'a> {
    #[serde(default)]
    index: Option<u64>,
    #[serde(borrow)]
    delta: FastDelta<'a>,
    #[serde(default, borrow)]
    finish_reason: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, deserialize_with = "de_null_or_scalar")]
    stop_reason: (),
    #[serde(default, deserialize_with = "de_null_or_scalar")]
    matched_stop: (),
    #[serde(default)]
    logprobs: Option<()>,
    #[serde(default)]
    token_ids: Option<()>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FastChunk<'a> {
    #[serde(default, borrow)]
    id: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    object: Option<std::borrow::Cow<'a, str>>,
    #[serde(default)]
    created: Option<i64>,
    #[serde(default, borrow)]
    model: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    provider: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    obfuscation: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    system_fingerprint: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    service_tier: Option<std::borrow::Cow<'a, str>>,
    #[serde(default)]
    id_slot: Option<i64>,
    #[serde(default)]
    prompt_progress: Option<FastPromptProgress>,
    #[serde(default)]
    usage: Option<()>,
    #[serde(default)]
    prompt_logprobs: Option<()>,
    #[serde(default)]
    kv_transfer_params: Option<()>,
    #[serde(default)]
    prompt_token_ids: Option<()>,
    #[serde(borrow)]
    choices: [FastChoice<'a>; 1],
}

pub(super) struct ChatCompletions {
    profile_id: &'static str,
    model: String,
    reported_model: Option<String>,
    id: Option<String>,
    frame: sse_frame::SseFrameParser,
    events: u64,
    substantive_events: u64,
    keepalive_bumps: u64,
    last_prompt_progress_processed: Option<u64>,
    content: String,
    json_tail_offset: Option<usize>,
    reasoning: String,
    content_delta_events: u64,
    reasoning_delta_events: u64,
    last_rep_check_content_len: usize,
    last_rep_check_reasoning_len: usize,
    last_rep_check_content_events: u64,
    last_rep_check_reasoning_events: u64,
    finish_reason: Option<String>,
    saw_done: bool,
    usage: Usage,
    observed_id_slot: Option<i64>,
    measured_tok_s: Option<f64>,
    diagnostic: Option<StreamDiagnostic>,
    remote_error_event: Option<Vec<u8>>,
    public_reply: Option<super::reply_progress::Projection>,
    cancellation: Cancellation,
    live_preview: super::public_reply::LivePreviewTracker,
}

impl ChatCompletions {
    pub(super) fn new(
        model: &str,
        cancellation: &Cancellation,
        invocation: &str,
        effort: &str,
    ) -> Self {
        let public_reply = cancellation
            .reply
            .as_ref()
            .and_then(|reply| reply.bind(invocation, effort));
        Self {
            profile_id: AccessMode::LocalLlm.profile(),
            model: model.into(),
            reported_model: None,
            id: None,
            frame: sse_frame::SseFrameParser::new(),
            events: 0,
            substantive_events: 0,
            keepalive_bumps: 0,
            last_prompt_progress_processed: None,
            content: String::with_capacity(4096),
            json_tail_offset: None,
            reasoning: String::new(),
            content_delta_events: 0,
            reasoning_delta_events: 0,
            last_rep_check_content_len: 0,
            last_rep_check_reasoning_len: 0,
            last_rep_check_content_events: 0,
            last_rep_check_reasoning_events: 0,
            finish_reason: None,
            saw_done: false,
            usage: Usage::default(),
            observed_id_slot: None,
            measured_tok_s: None,
            diagnostic: None,
            remote_error_event: None,
            public_reply,
            cancellation: cancellation.clone(),
            live_preview: super::public_reply::LivePreviewTracker::new(),
        }
    }

    pub(super) fn set_profile_id(&mut self, profile_id: &'static str) {
        self.profile_id = profile_id;
    }

    fn is_colab(&self) -> bool {
        self.profile_id == AccessMode::ColabCli.profile()
    }

    fn mode(&self) -> AccessMode {
        if self.is_colab() {
            AccessMode::ColabCli
        } else if self.profile_id == AccessMode::RemoteEndpoint.profile() {
            AccessMode::RemoteEndpoint
        } else {
            AccessMode::LocalLlm
        }
    }

    fn reported_model_mismatch(&mut self) -> Failure {
        self.public_reply = None;
        self.cancellation.clear_live_preview();
        self.diagnostic = Some(
            StreamDiagnostic::new("event", Some(self.events), "reported_model_mismatch")
                .with_field("model"),
        );
        Failure::ReportedModelMismatch
    }

    fn observe_reported_model(&mut self, reported: &str) -> Result<(), Failure> {
        if !identifier(reported) {
            return Err(self.reported_model_mismatch());
        }
        let drifted = self
            .reported_model
            .as_deref()
            .is_some_and(|prev| prev != reported);
        if drifted {
            return Err(self.reported_model_mismatch());
        }
        if self.reported_model.is_none() {
            self.reported_model = Some(reported.to_owned());
        }
        if !model_matches_requested(self.mode(), &self.model, reported) {
            return Err(self.reported_model_mismatch());
        }
        Ok(())
    }

    pub(super) fn error_event(&self) -> Option<&[u8]> {
        self.remote_error_event.as_deref()
    }

    pub(super) fn substantive_progress(&self) -> u64 {
        self.substantive_events
    }

    fn limit(&mut self, stage: &'static str, field: &'static str) -> Failure {
        self.public_reply = None;
        self.cancellation.clear_live_preview();
        self.diagnostic = Some(
            StreamDiagnostic::new(stage, Some(self.events.saturating_add(1)), "resource_limit")
                .with_field(field),
        );
        Failure::Limit
    }

    fn protocol(&mut self, stage: &'static str, rule: &'static str) -> Failure {
        self.public_reply = None;
        self.cancellation.clear_live_preview();
        self.diagnostic = Some(StreamDiagnostic::new(stage, Some(self.events), rule));
        Failure::Protocol
    }

    fn refusal(&mut self) -> Failure {
        self.public_reply = None;
        self.cancellation.clear_live_preview();
        self.diagnostic = Some(
            StreamDiagnostic::new("event", Some(self.events), "remote_refusal")
                .with_field("refusal"),
        );
        Failure::RemoteFailure
    }

    fn observe_prompt_progress(&mut self, processed: Option<u64>) -> bool {
        let Some(processed) = processed else {
            return false;
        };
        if self
            .last_prompt_progress_processed
            .is_none_or(|prev| processed > prev)
        {
            self.last_prompt_progress_processed = Some(processed);
            true
        } else {
            false
        }
    }

    fn map_frame_error(&mut self, err: sse_frame::SseFrameError) -> Failure {
        match err {
            sse_frame::SseFrameError::StreamByteCountOverflow => Failure::Unrepresentable,
            sse_frame::SseFrameError::StreamLimitExceeded => {
                self.limit("sse_frame", "stream_bytes")
            }
            sse_frame::SseFrameError::FrameLimitExceeded => {
                self.limit("sse_frame", "frame_bytes")
            }
            sse_frame::SseFrameError::InvalidUtf8 => {
                self.protocol("sse_frame", "frame_invalid_utf8")
            }
            sse_frame::SseFrameError::UnsupportedField => {
                self.protocol("sse_frame", "invalid_sse_line")
            }
            sse_frame::SseFrameError::EventWithoutData => {
                self.protocol("sse_frame", "frame_event_without_data")
            }
        }
    }

    pub(super) fn push(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        let comments_before = self.frame.comment_count();
        self.frame
            .observe_chunk(bytes.len())
            .map_err(|err| self.map_frame_error(err))?;
        let mut remaining = bytes;
        loop {
            while let Some(direct_frame) = self
                .frame
                .try_next_direct_frame(&mut remaining)
                .map_err(|err| self.map_frame_error(err))?
            {
                self.consume_frame_data(direct_frame.data)?;
            }
            if remaining.is_empty() {
                break;
            }
            match self
                .frame
                .next_event(&mut remaining)
                .map_err(|err| self.map_frame_error(err))?
            {
                Some(event) => {
                    let data = event.data;
                    self.consume_frame_data(&data)?;
                }
                None => break,
            }
        }
        // Coalesce ReplyProgress Mutex lock & excerpt update to once per incoming network chunk.
        if let Some(pub_reply) = &mut self.public_reply {
            pub_reply.flush();
        }
        self.update_live_preview();
        // Reset the upstream idle read timer when SSE keepalive comments arrive
        // (e.g. `: keep-alive` from kernel_proxy.py during a long T4 prefill),
        // without altering `self.events` or bypassing `MAX_KEEPALIVE_PROGRESS_BUMPS`.
        let new_comments = self.frame.comment_count().saturating_sub(comments_before);
        if new_comments > 0 && self.keepalive_bumps < MAX_KEEPALIVE_PROGRESS_BUMPS {
            let bump = new_comments.min(MAX_KEEPALIVE_PROGRESS_BUMPS - self.keepalive_bumps);
            self.keepalive_bumps += bump;
            self.substantive_events = self.substantive_events.saturating_add(bump);
        }
        Ok(())
    }

    fn record_finish_reason(&mut self, reason: &str) {
        match self.finish_reason.as_deref() {
            // Never overwrite a non-"stop" finish_reason (e.g. "length", "content_filter",
            // or error reasons) with a trailing chunk's "stop".
            Some(prev) if prev != "stop" => {}
            _ => {
                self.finish_reason = Some(reason.to_owned());
            }
        }
    }

    fn append_content_delta(&mut self, piece: &str) -> Result<(), Failure> {
        if self
            .content
            .len()
            .checked_add(piece.len())
            .is_none_or(|len| len > sse::MAX_CARRIER_TEXT_BYTES)
        {
            return Err(self.limit("event", "carrier_text_bytes"));
        }
        self.content.push_str(piece);
        self.content_delta_events = self.content_delta_events.saturating_add(1);
        if super::repetition::maybe_detect_runaway_repetition(
            &self.content,
            self.content_delta_events,
            &mut self.last_rep_check_content_len,
            &mut self.last_rep_check_content_events,
        ) {
            return Err(self.limit("event", "runaway_repetition"));
        }
        self.observe_public_reply_tail();
        Ok(())
    }

    fn append_reasoning_delta(&mut self, piece: &str) -> Result<(), Failure> {
        if self
            .reasoning
            .len()
            .checked_add(piece.len())
            .is_none_or(|len| len > sse::MAX_CARRIER_TEXT_BYTES)
        {
            return Err(self.limit("event", "reasoning_text_bytes"));
        }
        self.reasoning.push_str(piece);
        self.reasoning_delta_events = self.reasoning_delta_events.saturating_add(1);
        if super::repetition::maybe_detect_runaway_repetition(
            &self.reasoning,
            self.reasoning_delta_events,
            &mut self.last_rep_check_reasoning_len,
            &mut self.last_rep_check_reasoning_events,
        ) {
            return Err(self.limit("event", "runaway_repetition"));
        }
        Ok(())
    }

    fn observe_public_reply_tail(&mut self) {
        let off = if let Some(off) = self.json_tail_offset {
            Some(off)
        } else if let Some(json_tail) = streaming_carrier_json_tail(&self.content) {
            let off = self.content.len() - json_tail.len();
            self.json_tail_offset = Some(off);
            Some(off)
        } else {
            None
        };
        if let (Some(pub_reply), Some(off)) = (&mut self.public_reply, off) {
            if let Some(tail) = self.content.get(off..) {
                pub_reply.observe_item_buffered(0, tail, false);
            }
        }
    }

    fn flush_final_reasoning_preview(&mut self) {
        if !self.reasoning.is_empty() {
            self.live_preview
                .capture_reasoning_tail(&self.cancellation, &self.reasoning);
        } else if let Some(off) = self
            .json_tail_offset
            .filter(|&o| o > 0 && o <= self.content.len() && self.content.is_char_boundary(o))
        {
            self.live_preview
                .capture_closed_inline_think(&self.cancellation, &self.content[..off]);
        }
    }

    fn update_live_preview(&mut self) {
        let has_active_reply = self
            .public_reply
            .as_ref()
            .is_some_and(super::reply_progress::Projection::has_active_reply);
        if has_active_reply {
            self.flush_final_reasoning_preview();
            self.live_preview.note_reply_streaming(&self.cancellation);
            return;
        }
        if let Some(off) = self.json_tail_offset {
            self.flush_final_reasoning_preview();
            if let Some(tail) = self.content.get(off..) {
                self.live_preview.observe_json(&self.cancellation, tail);
            }
        } else if let Some(think_tail) =
            super::public_reply::streaming_inline_think_tail(&self.content)
        {
            self.live_preview
                .observe_reasoning(&self.cancellation, think_tail);
        } else if !self.reasoning.is_empty() {
            self.live_preview
                .observe_reasoning(&self.cancellation, &self.reasoning);
        }
    }

    fn consume_frame(&mut self, event: sse_frame::SseEvent) -> Result<(), Failure> {
        let data = event.data;
        self.consume_frame_data(&data)
    }

    fn consume_frame_data(&mut self, raw_data: &str) -> Result<(), Failure> {
        let trimmed = raw_data.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if self.saw_done {
            return Err(self.protocol("event", "event_after_completion"));
        }
        if trimmed == "[DONE]" {
            self.saw_done = true;
            return Ok(());
        }
        self.events = self.events.checked_add(1).ok_or(Failure::Unrepresentable)?;
        // Fast zero-BTreeMap, borrowed-slice path for standard token delta chunks
        // (`#[serde(deny_unknown_fields)]` + strict metadata validators reject
        // duplicate keys and fall back to full `parse_json_unique` on any chunk
        // carrying non-null `usage`, `timings`, `error`, non-empty `refusal`,
        // `token_ids`, or non-empty `tool_calls`/`annotations`).
        if let Ok(fast) = serde_json::from_str::<FastChunk<'_>>(trimmed) {
            if let Some(slot) = fast.id_slot {
                self.observed_id_slot = Some(slot);
            }
            let mut made_progress = fast
                .prompt_progress
                .as_ref()
                .is_some_and(|pp| self.observe_prompt_progress(pp.processed));
            let _ = (
                fast.object,
                fast.created,
                fast.provider,
                fast.obfuscation,
                fast.system_fingerprint,
                fast.service_tier,
                fast.usage,
                fast.prompt_logprobs,
                fast.kv_transfer_params,
                fast.prompt_token_ids,
            );
            if self.id.is_none() {
                if let Some(id) = fast.id.filter(|s| !s.is_empty()) {
                    self.id = Some(id.into_owned());
                }
            }
            if let Some(m) = fast.model.as_deref().filter(|s| !s.is_empty()) {
                self.observe_reported_model(m)?;
            }
            let [choice] = fast.choices;
            let _ = (
                choice.index,
                choice.logprobs,
                choice.stop_reason,
                choice.matched_stop,
                choice.token_ids,
                choice.delta.role,
                choice.delta.refusal,
                choice.delta.tool_calls,
                choice.delta.annotations,
            );
            if let Some(piece) = choice
                .delta
                .reasoning_content
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| choice.delta.reasoning.as_deref().filter(|s| !s.is_empty()))
            {
                made_progress = true;
                self.append_reasoning_delta(piece)?;
            }
            if let Some(piece) = choice.delta.content {
                if !piece.is_empty() {
                    made_progress = true;
                    self.append_content_delta(&piece)?;
                }
            }
            if let Some(reason) = choice.finish_reason.filter(|s| !s.is_empty()) {
                made_progress = true;
                self.record_finish_reason(&reason);
            }
            if made_progress {
                self.substantive_events = self.substantive_events.saturating_add(1);
            }
            return Ok(());
        }

        let v: Value = crate::files::parse_json_unique(trimmed.as_bytes()).map_err(|err| {
            self.protocol(
                "event",
                match err {
                    crate::files::JsonProfileError::InvalidJson => "invalid_json_chunk",
                    crate::files::JsonProfileError::DuplicateKey => "event_json_duplicate_key",
                },
            )
        })?;
        if !v.is_object() {
            return Err(self.protocol("event", "invalid_json_chunk"));
        }

        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            self.public_reply = None;
            self.cancellation.clear_live_preview();
            self.remote_error_event = Some(raw_data.as_bytes().to_vec());
            let classified = classify_chat_error(err, self.is_colab());
            self.diagnostic = Some(
                StreamDiagnostic::new("event", Some(self.events), "provider_error")
                    .with_event_type(Some("error"))
                    .with_remote_error(classified),
            );
            return Err(Failure::RemoteFailure);
        }

        if self.id.is_none() {
            if let Some(id) = v["id"].as_str().filter(|s| !s.is_empty()) {
                self.id = Some(id.to_owned());
            }
        }
        if let Some(slot) = v.get("id_slot").and_then(Value::as_i64) {
            self.observed_id_slot = Some(slot);
        }
        if let Some(model_val) = v.get("model").filter(|m| !m.is_null()) {
            match model_val.as_str() {
                Some("") => {}
                Some(m) => self.observe_reported_model(m)?,
                None => return Err(self.reported_model_mismatch()),
            }
        }

        let mut made_progress = v
            .get("prompt_progress")
            .and_then(|pp| pp.get("processed"))
            .and_then(Value::as_u64)
            .is_some_and(|processed| self.observe_prompt_progress(Some(processed)));

        if let Some(choices) = v["choices"].as_array() {
            if let Some(choice) = choices.first() {
                if let Some(delta) = choice.get("delta").filter(|v| v.is_object()) {
                    if delta
                        .get("refusal")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                    {
                        return Err(self.refusal());
                    }
                    if let Some(piece) = reasoning_text(delta) {
                        made_progress = true;
                        self.append_reasoning_delta(piece)?;
                    }
                    if delta
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .is_some_and(|calls| !calls.is_empty())
                    {
                        made_progress = true;
                    }
                    if let Some(piece) = delta["content"].as_str() {
                        if !piece.is_empty() {
                            made_progress = true;
                            self.append_content_delta(piece)?;
                        }
                    }
                } else if let Some(msg) = choice.get("message").filter(|v| v.is_object()) {
                    if msg
                        .get("refusal")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                    {
                        return Err(self.refusal());
                    }
                    if let Some(piece) = reasoning_text(msg) {
                        made_progress = true;
                        if self.reasoning.is_empty() {
                            self.append_reasoning_delta(piece)?;
                        }
                    }
                    if let Some(piece) = msg["content"].as_str() {
                        if !piece.is_empty() {
                            made_progress = true;
                            if self.content.is_empty() {
                                self.append_content_delta(piece)?;
                            }
                        }
                    }
                }
                if let Some(reason) = choice["finish_reason"].as_str().filter(|s| !s.is_empty()) {
                    made_progress = true;
                    self.record_finish_reason(reason);
                }
            }
        }

        if let Some(usage) = v.get("usage").filter(|u| u.is_object()) {
            made_progress = true;
            if let Some(n) = usage["prompt_tokens"].as_u64() {
                self.usage.input_tokens = Some(n);
            }
            if let Some(n) = usage["completion_tokens"].as_u64() {
                self.usage.output_tokens = Some(n);
            }
            if let Some(n) = usage["total_tokens"].as_u64() {
                self.usage.total_tokens = Some(n);
            }
            if let Some(n) = usage["prompt_tokens_details"]["cached_tokens"].as_u64() {
                merge_max(&mut self.usage.cached_input_tokens, n);
            }
            if let Some(n) = usage["prompt_cache_hit_tokens"].as_u64() {
                merge_max(&mut self.usage.cached_input_tokens, n);
            }
            if let Some(n) = usage["completion_tokens_details"]["reasoning_tokens"].as_u64() {
                self.usage.reasoning_tokens = Some(n);
            }
        }

        // Capture llama-server native timings for real tok/s telemetry, KV cache count,
        // and token-count fallback when `usage` is omitted.
        if let Some(timings) = v.get("timings").filter(|t| t.is_object()) {
            made_progress = true;
            let cache_n = timings["cache_n"].as_u64();
            if let Some(c) = cache_n {
                merge_max(&mut self.usage.cached_input_tokens, c);
            }
            if self.usage.input_tokens.is_none() {
                let prompt_n = timings["prompt_n"].as_u64();
                if prompt_n.is_some() || cache_n.is_some() {
                    self.usage.input_tokens = Some(
                        prompt_n.unwrap_or(0).saturating_add(cache_n.unwrap_or(0)),
                    );
                }
            }
            if self.usage.output_tokens.is_none() {
                if let Some(predicted_n) = timings["predicted_n"].as_u64() {
                    self.usage.output_tokens = Some(predicted_n);
                }
            }
            if let Some(tps) = timings["predicted_per_second"].as_f64() {
                if tps.is_finite() && tps > 0.0 {
                    self.measured_tok_s = Some(tps);
                }
            }
        }

        if made_progress {
            self.substantive_events = self.substantive_events.saturating_add(1);
        }

        Ok(())
    }

    pub(super) fn finish(&mut self) -> Result<String, Failure> {
        // Flush trailing frame if server closed without a final blank line; reject garbage.
        if let Some(event) = self
            .frame
            .finish()
            .map_err(|err| self.map_frame_error(err))?
        {
            self.consume_frame(event)?;
        }

        match self.finish_reason.as_deref() {
            Some("stop") => {}
            None if self.saw_done => {
                return Err(self.protocol("stream_eof", "missing_finish_reason"));
            }
            None => {
                return Err(self.protocol("stream_eof", "eof_unfinished_or_uncompleted"));
            }
            Some("length") => {
                self.public_reply = None;
                self.cancellation.clear_live_preview();
                self.diagnostic = Some(
                    StreamDiagnostic::new("stream_eof", Some(self.events), "finish_reason_length")
                        .with_field("finish_reason")
                        .with_incomplete_reason("max_output_tokens"),
                );
                return Err(Failure::RemoteFailure);
            }
            Some("content_filter") => {
                self.public_reply = None;
                self.cancellation.clear_live_preview();
                self.diagnostic = Some(
                    StreamDiagnostic::new(
                        "stream_eof",
                        Some(self.events),
                        "finish_reason_content_filter",
                    )
                    .with_field("finish_reason")
                    .with_incomplete_reason("content_filter"),
                );
                return Err(Failure::RemoteFailure);
            }
            Some(_) => {
                self.public_reply = None;
                self.cancellation.clear_live_preview();
                self.diagnostic = Some(
                    StreamDiagnostic::new(
                        "stream_eof",
                        Some(self.events),
                        "finish_reason_unsupported",
                    )
                    .with_field("finish_reason"),
                );
                return Err(Failure::RemoteFailure);
            }
        }

        let normalized = normalize_carrier_json(&self.content);
        if normalized.is_empty() {
            return Err(self.protocol("stream_eof", "empty_local_response"));
        }
        self.flush_final_reasoning_preview();
        if let Some(pub_reply) = &mut self.public_reply {
            pub_reply.terminal(&normalized);
        }
        self.content = normalized.clone();
        Ok(normalized)
    }

    pub(super) fn receipt(&self, r: &mut AttemptReceipt, failed: bool) {
        r.stream_bytes_observed = self.frame.observed_bytes() as u64;
        r.event_count = self.events;
        let completed = !failed
            && !self.content.is_empty()
            && self.finish_reason.as_deref() == Some("stop");
        r.response_completed = completed;
        r.reported_terminal_status = match self.finish_reason.as_deref() {
            Some("stop") => Some(ReportedTerminalStatus::Completed),
            Some("length" | "content_filter") => Some(ReportedTerminalStatus::Incomplete),
            Some(_) => Some(ReportedTerminalStatus::Failed),
            None => None,
        };
        r.stream_diagnostic = self.diagnostic.clone();
        r.response_id = self.id.as_deref().and_then(RetainedResponseId::from_wire);
        r.response_id_sha256 = self.id.as_ref().map(|id| digest(id.as_bytes()));
        // Preserve the server-reported model verbatim for ColabCli and LocalLlm so
        // `ProviderOutput::bound_to` genuinely verifies the served model ID.
        r.reported_model = self.reported_model.clone();
        let mut usage = self.usage.clone();
        let mut cached_exceeded_input = false;
        if let (Some(cached), Some(input)) = (usage.cached_input_tokens, usage.input_tokens) {
            if cached > input {
                usage.cached_input_tokens = None;
                cached_exceeded_input = true;
            }
        }
        if usage.total_tokens.is_none() {
            if let (Some(input), Some(output)) = (usage.input_tokens, usage.output_tokens) {
                usage.total_tokens = input.checked_add(output);
            }
        }
        if self.is_colab()
            || r.audit.transport_profile == AccessMode::ColabCli.profile()
            || self.profile_id == AccessMode::LocalLlm.profile()
            || r.audit.transport_profile == AccessMode::LocalLlm.profile()
        {
            usage.actual_cost_microusd = None;
        }
        r.usage = usage;
        r.observed_id_slot = self.observed_id_slot;
        let safe_finish_reason = self.finish_reason.as_deref().map(|reason| match reason {
            "stop" => "stop",
            "length" => "length",
            "content_filter" => "content_filter",
            "tool_calls" => "tool_calls",
            "function_call" => "function_call",
            _ => "unrecognized",
        });
        let mut progress = json!({
            "profile": "provider-stream-progress-v1",
            "wire": "chat_completions",
            "response_completed": completed,
            "finish_reason": safe_finish_reason,
            "content_bytes": self.content.len(),
            "measured_decode_tok_s": self.measured_tok_s,
            "saw_done": self.saw_done,
        });
        if let Some(slot) = self.observed_id_slot {
            progress["observed_id_slot"] = json!(slot);
        }
        if cached_exceeded_input {
            progress["usage_note"] = json!("cached_tokens_exceeded_input_dropped");
        }
        if let Some(reported) = self
            .reported_model
            .as_deref()
            .filter(|m| *m != self.model)
        {
            progress["server_reported_model"] = json!(reported);
        }
        r.stream_progress = Some(progress);
        if completed {
            r.private_output_items = Some(RetainedOutputItems::capture_chat_completions(
                &self.content,
                (!self.reasoning.is_empty()).then_some(self.reasoning.as_str()),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_alternation_merges_multimodal_consecutive_user_messages() {
        // String + multimodal Array -> promoted to single Array user message.
        let mut msgs = vec![json!({"role": "user", "content": "prior prompt"})];
        push_message_respecting_alternation(
            &mut msgs,
            json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "describe image"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA", "detail": "high"}}
                ]
            }),
            true,
        );
        assert_eq!(msgs.len(), 1);
        let parts = msgs[0]["content"].as_array().expect("promoted array");
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0]["text"], "prior prompt");
        assert_eq!(parts[1]["text"], "describe image");
        assert_eq!(parts[2]["type"], "image_url");

        // Multimodal Array + String -> appended text block.
        push_message_respecting_alternation(
            &mut msgs,
            json!({"role": "user", "content": "follow up"}),
            true,
        );
        assert_eq!(msgs.len(), 1);
        let parts = msgs[0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[3]["text"], "follow up");

        // Multimodal Array + Array -> concatenated parts.
        push_message_respecting_alternation(
            &mut msgs,
            json!({
                "role": "user",
                "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,BBBB", "detail": "low"}}]
            }),
            true,
        );
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["content"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn prompt_progress_advances_substantive_progress_only_when_monotonic() {
        let cancel = Cancellation::with_public_reply("inv-pp");
        let mut chat = ChatCompletions::new("qwen3-8b", &cancel, "inv-pp", "default");

        // FastChunk path with choices: [1] and prompt_progress.
        let chunk1 = format!(
            "data: {}\n\n",
            json!({
                "id": "cmpl-1",
                "model": "qwen3-8b",
                "prompt_progress": {"total": 4096, "cache": 0, "processed": 512, "time_ms": 120.0},
                "choices": [{"index": 0, "delta": {}, "finish_reason": null}]
            })
        );
        chat.push(chunk1.as_bytes()).unwrap();
        assert_eq!(chat.substantive_progress(), 1);

        // Stalled duplicate processed value must NOT bump substantive_progress.
        chat.push(chunk1.as_bytes()).unwrap();
        assert_eq!(chat.substantive_progress(), 1);

        // Slow Value path (empty choices) with strictly greater processed DOES bump.
        let chunk2 = format!(
            "data: {}\n\n",
            json!({
                "id": "cmpl-1",
                "model": "qwen3-8b",
                "prompt_progress": {"total": 4096, "cache": 0, "processed": 2048, "time_ms": 480.0},
                "choices": []
            })
        );
        chat.push(chunk2.as_bytes()).unwrap();
        assert_eq!(chat.substantive_progress(), 2);

        // DecisionV5 live public_reply streaming through ChatCompletions.
        let chunk3 = format!(
            "data: {}\n\n",
            json!({
                "id": "cmpl-1",
                "model": "qwen3-8b",
                "choices": [{
                    "index": 0,
                    "delta": {"content": r#"{"version":5,"invocation":"inv-pp","reply":"Ready!"}"#},
                    "finish_reason": "stop"
                }]
            })
        );
        chat.push(chunk3.as_bytes()).unwrap();
        let (_, live) = cancel.public_reply_since(0).expect("live reply");
        assert_eq!(live, Some(("Ready!".to_owned(), false)));
        let finished = chat.finish().unwrap();
        assert!(finished.contains("Ready!"));
    }
}
