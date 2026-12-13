//! Encode and hash complete canonical objects without cloning their JSON bodies.
use super::{Result, StoredObject};
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::{BufWriter, Write};
use std::sync::{Mutex, OnceLock};

pub(super) struct CanonicalValue<'a>(pub(super) &'a Value);

impl Serialize for CanonicalValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        // `serde_json` in Cargo.toml does not enable `preserve_order`, so every
        // `Value::Object` is backed by `BTreeMap<String, Value>` whose iteration
        // order is strictly sorted by canonical UTF-8 key order.
        self.0.serialize(serializer)
    }
}

pub(super) struct CanonicalObject<'a>(pub(super) &'a StoredObject);

impl Serialize for CanonicalObject<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        // Exhaustive destructuring makes a new StoredObject field require an
        // explicit update here. Emit all four fields in canonical key order.
        let StoredObject {
            id,
            revision,
            kind,
            body,
        } = self.0;
        let mut map = serializer.serialize_map(Some(4))?;
        map.serialize_entry("body", &CanonicalValue(body))?;
        map.serialize_entry("id", id)?;
        map.serialize_entry("kind", kind)?;
        map.serialize_entry("revision", revision)?;
        map.end()
    }
}

/// Bit-exact structural identity on `serde_json::Value`: distinguishes integer `1`
/// from float `1.0` (via `Number::eq`) AND distinguishes `-0.0` from `+0.0` (via
/// `f64::to_bits`), establishing a 1-to-1 bijection with canonical JSON output.
fn value_canonical_identical(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => {
            if x != y {
                return false;
            }
            match (x.as_f64(), y.as_f64()) {
                (Some(fx), Some(fy)) => fx.to_bits() == fy.to_bits(),
                _ => true,
            }
        }
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys.iter())
                    .all(|(x, y)| value_canonical_identical(x, y))
        }
        (Value::Object(xm), Value::Object(ym)) => {
            xm.len() == ym.len()
                && xm
                    .iter()
                    .zip(ym.iter())
                    .all(|((xk, xv), (yk, yv))| xk == yk && value_canonical_identical(xv, yv))
        }
        _ => false,
    }
}

fn stored_object_canonical_identical(a: &StoredObject, b: &StoredObject) -> bool {
    a.revision == b.revision
        && a.id == b.id
        && a.kind == b.kind
        && value_canonical_identical(&a.body, &b.body)
}

const FINGERPRINT_CACHE_CAP: usize = 32;
static FINGERPRINT_CACHE: OnceLock<Mutex<VecDeque<(StoredObject, String)>>> = OnceLock::new();

struct HashWriter<'a>(&'a mut Sha256);

impl Write for HashWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn encode(object: &StoredObject) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&CanonicalObject(object))?)
}

pub(super) fn fingerprint(object: &StoredObject) -> Result<String> {
    let cache = FINGERPRINT_CACHE
        .get_or_init(|| Mutex::new(VecDeque::with_capacity(FINGERPRINT_CACHE_CAP)));
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rev_pos) = guard
            .iter()
            .rev()
            .position(|(cached, _)| stored_object_canonical_identical(cached, object))
        {
            let pos = guard.len() - 1 - rev_pos;
            if pos + 1 == guard.len() {
                return Ok(guard[pos].1.clone());
            }
            let entry = guard.remove(pos).unwrap();
            let digest = entry.1.clone();
            guard.push_back(entry);
            return Ok(digest);
        }
    }
    let digest = fingerprint_serialized(&CanonicalObject(object))?;
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= FINGERPRINT_CACHE_CAP {
            guard.pop_front();
        }
        guard.push_back((object.clone(), digest.clone()));
    }
    Ok(digest)
}

/// The caller supplies a serializer that emits every field in canonical order.
pub(super) fn fingerprint_serialized(value: &impl Serialize) -> Result<String> {
    let mut hash = Sha256::new();
    {
        // Buffer small JSON writes; this is not a record-size ceiling.
        let mut writer = BufWriter::with_capacity(32_768, HashWriter(&mut hash));
        serde_json::to_writer(&mut writer, value)?;
        writer.flush()?;
    }
    Ok(hex::encode(hash.finalize()))
}
