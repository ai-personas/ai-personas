//! A syntactic carrier for complete native decisions. Open JSON payloads stay
//! open; numerical, reference and cross-field checks remain native validation.
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, OnceLock};

pub(super) const TOOL: &str = "submit_decision";
pub(super) const INSTRUCTIONS: &str = "Return the complete Decision JSON as the input of submit_decision. This tool only carries your response; it executes no operation. All operations are validated and applied by the persona runtime after the complete response arrives.";
pub(super) const ACKNOWLEDGMENT: &str = "Decision response received. This acknowledgment establishes neither adoption nor execution. Consult the current CONTROL and supplied observations for actual outcomes.";

const COMPILE_CACHE_CAPACITY: usize = 16;
static COMPILE_CACHE: OnceLock<Mutex<VecDeque<(Value, Option<String>)>>> = OnceLock::new();

const JSON: &str = r#"
json_value: json_object | json_array | JSON_STRING | JSON_NUMBER | "true" | "false" | "null"
json_object: "{" [JSON_STRING ":" json_value ("," JSON_STRING ":" json_value)*] "}"
json_array: "[" [json_value ("," json_value)*] "]"
JSON_STRING: /"([^"\\\x00-\x1f]|\\["\\\/bfnrt]|\\u[0-9a-fA-F]{4})*"/
JSON_NUMBER: /-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?/
JSON_INTEGER: /-?(0|[1-9][0-9]*)/
%ignore /[ \t\n\r]+/
"#;

/// Unsupported future schema constructs retain the existing non-strict schema
/// carrier instead of silently closing an open field or changing its meaning.
pub(super) fn compile(schema: &Value) -> Option<String> {
    let cache = COMPILE_CACHE.get_or_init(|| {
        Mutex::new(VecDeque::with_capacity(COMPILE_CACHE_CAPACITY))
    });
    {
        let mut entries = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = cache_get(&mut entries, schema) {
            return cached;
        }
    }
    let compiled = compile_uncached(schema);
    {
        let mut entries = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache_put(&mut entries, schema, compiled.as_deref());
    }
    compiled
}

fn cache_get(
    entries: &mut VecDeque<(Value, Option<String>)>,
    schema: &Value,
) -> Option<Option<String>> {
    let pos = entries
        .iter()
        .position(|(cached_schema, _)| cached_schema == schema)?;
    if pos == 0 {
        return entries.front().map(|(_, compiled)| compiled.clone());
    }
    let entry = entries.remove(pos)?;
    let compiled = entry.1.clone();
    entries.push_front(entry);
    Some(compiled)
}

fn cache_put(
    entries: &mut VecDeque<(Value, Option<String>)>,
    schema: &Value,
    compiled: Option<&str>,
) {
    if let Some(pos) = entries
        .iter()
        .position(|(cached_schema, _)| cached_schema == schema)
    {
        entries.remove(pos);
    }
    while entries.len() >= COMPILE_CACHE_CAPACITY {
        entries.pop_back();
    }
    entries.push_front((schema.clone(), compiled.map(str::to_owned)));
}

fn compile_uncached(schema: &Value) -> Option<String> {
    let mut def_entries: Vec<(String, String, &Value)> = Vec::new();
    for (section, prefix) in [("$defs", "#/$defs/"), ("definitions", "#/definitions/")] {
        if let Some(val) = schema.get(section) {
            let map = val.as_object()?;
            for (name, definition) in map {
                def_entries.push((format!("{prefix}{name}"), name.clone(), definition));
            }
        }
    }
    let mut names = BTreeMap::new();
    for (i, (pointer, _, _)) in def_entries.iter().enumerate() {
        names.insert(pointer.clone(), format!("d{i}"));
    }
    let mut compiler = Compiler {
        names,
        rules: Vec::new(),
    };
    let root = compiler.node(schema)?;
    for (pointer, _, definition) in def_entries {
        let body = compiler.node(definition)?;
        let rule_name = compiler.names[&pointer].clone();
        compiler.rules.push(format!("{rule_name}: {body}"));
    }
    let rules_block = if compiler.rules.is_empty() {
        String::new()
    } else {
        format!("\n{}", compiler.rules.join("\n"))
    };
    Some(format!("start: {root}{rules_block}\n{JSON}"))
}

fn unescape_json_pointer_token(token: &str) -> String {
    // Per RFC 6901 section 4, replace `~1` before `~0` so `~01` becomes `~1`.
    token.replace("~1", "/").replace("~0", "~")
}

struct Compiler {
    names: BTreeMap<String, String>,
    rules: Vec<String>,
}

impl Compiler {
    fn rule(&mut self, body: String) -> String {
        let name = format!("r{}", self.rules.len());
        self.rules.push(format!("{name}: {body}"));
        name
    }

    fn node(&mut self, schema: &Value) -> Option<String> {
        if schema == &Value::Bool(true) { return Some("json_value".into()); }
        let object = schema.as_object()?;
        if object.keys().any(|key| !matches!(key.as_str(),
            "$schema" | "$defs" | "definitions" | "$ref" | "title" | "description" | "$comment" | "default"
            | "type" | "properties" | "required" | "additionalProperties" | "items"
            | "oneOf" | "anyOf" | "const" | "enum" | "format" | "minimum" | "maximum"
            | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf" | "minItems"
            | "maxItems" | "uniqueItems" | "minLength" | "maxLength" | "pattern")) {
            return None;
        }
        // Only the generated shape is compiled. Its annotations and value
        // constraints are still supplied in the prompt and checked natively.
        let selectors: Vec<_> = ["$ref", "const", "enum", "oneOf", "anyOf"]
            .into_iter().filter(|key| object.contains_key(*key)).collect();
        if selectors.len() > 1 { return None; }
        if let Some(selector) = selectors.first() {
            return match *selector {
                "$ref" => {
                    let raw_ref = object["$ref"].as_str()?;
                    let (prefix, encoded_name) = if let Some(rest) = raw_ref.strip_prefix("#/$defs/") {
                        ("#/$defs/", rest)
                    } else if let Some(rest) = raw_ref.strip_prefix("#/definitions/") {
                        ("#/definitions/", rest)
                    } else {
                        return None;
                    };
                    if encoded_name.contains('/') {
                        return None;
                    }
                    let unescaped = unescape_json_pointer_token(encoded_name);
                    self.names.get(&format!("{prefix}{unescaped}")).cloned()
                }
                "const" => literal_json(&object["const"]),
                "enum" => {
                    let values = object["enum"].as_array()?;
                    if values.is_empty() { return None; }
                    let choices: Option<Vec<_>> = values.iter().map(literal_json).collect();
                    Some(self.rule(choices?.join(" | ")))
                }
                key => {
                    let variants = object[key].as_array()?;
                    if variants.is_empty() { return None; }
                    let choices: Option<Vec<_>> = variants.iter().map(|v| self.node(v)).collect();
                    Some(self.rule(choices?.join(" | ")))
                }
            };
        }
        match object.get("type") {
            None if object.keys().all(|key| matches!(key.as_str(), "title" | "description" | "$comment" | "default")) => Some("json_value".into()),
            Some(Value::Array(types)) if !types.is_empty() => {
                let choices: Option<Vec<_>> = types.iter().map(|kind| self.typed(kind.as_str()?, schema)).collect();
                Some(self.rule(choices?.join(" | ")))
            }
            Some(Value::String(kind)) => self.typed(kind, schema),
            _ => None,
        }
    }

    fn typed(&mut self, kind: &str, schema: &Value) -> Option<String> {
        Some(match kind {
            "string" => "JSON_STRING".into(),
            "number" => "JSON_NUMBER".into(),
            "integer" => "JSON_INTEGER".into(),
            "boolean" => self.rule("\"true\" | \"false\"".into()),
            "null" => "\"null\"".into(),
            "array" => {
                let item = self.node(schema.get("items").unwrap_or(&Value::Bool(true)))?;
                self.rule(format!("\"[\" [{item} (\",\" {item})*] \"]\""))
            }
            "object" => self.object(schema)?,
            _ => return None,
        })
    }

    fn object(&mut self, schema: &Value) -> Option<String> {
        let properties = schema.get("properties").and_then(Value::as_object);
        if properties.is_none_or(|fields| fields.is_empty()) {
            return match schema.get("additionalProperties") {
                Some(Value::Bool(false)) => Some("\"{\" \"}\"".into()),
                None | Some(Value::Bool(true)) => Some("json_object".into()),
                Some(value) => {
                    let value = self.node(value)?;
                    Some(self.rule(format!("\"{{\" [JSON_STRING \":\" {value} (\",\" JSON_STRING \":\" {value})*] \"}}\"")))
                }
            };
        }
        // Mixed declared/open-property objects need an unordered-key grammar.
        // Keep their original carrier until that construct is implemented.
        if schema.get("additionalProperties") != Some(&Value::Bool(false)) { return None; }
        let properties = properties?;
        let required = schema.get("required").and_then(Value::as_array);
        let required = |name: &str| required.is_some_and(|names| names.iter().any(|v| v.as_str() == Some(name)));
        let order = ["version", "invocation_id", "epoch", "kind", "id", "work", "operations", "reply",
            "fragment_maintenance", "asset_maintenance", "next_fragments", "next_assets", "continuation"];
        let mut fields: Vec<_> = properties.iter().collect();
        fields.sort_by_key(|(name, _)| (order.iter().position(|n| n == name).unwrap_or(order.len()), *name));
        // Use a required member as the first anchor when available. When all
        // properties are optional, emit an O(k) unambiguous ordered optional cascade.
        let Some(first) = fields.iter().position(|(name, _)| required(name)) else {
            let mut kvs = Vec::with_capacity(fields.len());
            for (name, value) in fields {
                kvs.push(format!(
                    "{} \":\" {}",
                    literal_json(&Value::String(name.clone()))?,
                    self.node(value)?
                ));
            }
            let k = kvs.len();
            if k == 1 {
                return Some(self.rule(format!("\"{{\" [{}] \"}}\"", kvs[0])));
            }
            let mut tails = vec![String::new(); k];
            tails[k - 1] = self.rule(format!("[\",\" {}]", kvs[k - 1]));
            for i in (1..k - 1).rev() {
                tails[i] = self.rule(format!("[\",\" {}] {}", kvs[i], tails[i + 1]));
            }
            let mut branches = Vec::with_capacity(k);
            for i in 0..k - 1 {
                branches.push(format!("{} {}", kvs[i], tails[i + 1]));
            }
            branches.push(kvs[k - 1].clone());
            let any_fields = self.rule(branches.join(" | "));
            return Some(self.rule(format!("\"{{\" [{any_fields}] \"}}\"")));
        };
        let (name, value) = fields.remove(first);
        let mut body = format!("\"{{\" {} \":\" {}", literal_json(&Value::String(name.clone()))?, self.node(value)?);
        for (name, value) in fields {
            let field = format!("\",\" {} \":\" {}", literal_json(&Value::String(name.clone()))?, self.node(value)?);
            body.push_str(&if required(name) { format!(" {field}") } else { format!(" [{field}]") });
        }
        body.push_str(" \"}\"");
        Some(self.rule(body))
    }
}

fn literal_json(value: &Value) -> Option<String> {
    // First encode the JSON value, then quote those exact bytes for Lark.
    serde_json::to_string(&serde_json::to_string(value).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compile_caches_supported_and_unsupported_schemas_deterministically() {
        let supported = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["version", "kind"],
            "properties": {
                "version": { "const": 1 },
                "kind": { "type": "string" },
                "reply": { "type": "string" }
            }
        });
        let first = compile(&supported);
        let second = compile(&supported);
        assert!(first.is_some());
        assert_eq!(first, second);
        assert_eq!(first, compile_uncached(&supported));

        let unsupported = json!({
            "type": "object",
            "properties": {
                "open": { "type": "string" }
            }
        });
        assert_eq!(compile(&unsupported), None);
        assert_eq!(compile(&unsupported), None);
    }

    #[test]
    fn lru_cache_promotes_hits_and_evicts_least_recently_used_at_capacity() {
        let mut cache = VecDeque::with_capacity(COMPILE_CACHE_CAPACITY);
        for i in 0..COMPILE_CACHE_CAPACITY {
            let schema = json!({ "const": i });
            let grammar = compile_uncached(&schema);
            cache_put(&mut cache, &schema, grammar.as_deref());
        }
        assert_eq!(cache.len(), COMPILE_CACHE_CAPACITY);

        let zero = json!({ "const": 0 });
        let hit_zero = cache_get(&mut cache, &zero);
        assert_eq!(hit_zero, Some(compile_uncached(&zero)));
        assert_eq!(cache_get(&mut cache, &zero), hit_zero);

        let extra = json!({ "const": COMPILE_CACHE_CAPACITY });
        let extra_grammar = compile_uncached(&extra);
        cache_put(&mut cache, &extra, extra_grammar.as_deref());
        assert_eq!(cache.len(), COMPILE_CACHE_CAPACITY);
        assert_eq!(cache_get(&mut cache, &json!({ "const": 1 })), None);
        assert_eq!(cache_get(&mut cache, &zero), hit_zero);
        assert_eq!(cache_get(&mut cache, &extra), Some(extra_grammar));
    }
}
