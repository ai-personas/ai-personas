//! Canonical transaction fingerprints stream directly into SHA-256 without
//! intermediate `Value` clones, key-sort allocations, or per-call heap buffers.
use super::{
    BudgetClass, Change, Decision, Intent, InvocationSpec, ObjectRef, Resources, Result,
    StoredObject, TerminalEvidenceReservation,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::Write;

const SHA256_BLOCK_BYTES: usize = 64;
const STREAM_BUFFER_BYTES: usize = 8192; // 128 SHA-256 blocks on stack

const BB: u8 = b'b'; // \x08
const TT: u8 = b't'; // \x09
const NN: u8 = b'n'; // \x0A
const FF: u8 = b'f'; // \x0C
const RR: u8 = b'r'; // \x0D
const QU: u8 = b'"'; // \x22
const BS: u8 = b'\\'; // \x5C
const UU: u8 = b'u'; // \x00..\x1F except the ones above
const __: u8 = 0;

// Exact escape table matching serde_json::ser::ESCAPE.
static ESCAPE: [u8; 256] = [
    //   0   1   2   3   4   5   6   7   8   9   A   B   C   D   E   F
    UU, UU, UU, UU, UU, UU, UU, UU, BB, TT, NN, UU, FF, RR, UU, UU, // 0
    UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, // 1
    __, __, QU, __, __, __, __, __, __, __, __, __, __, __, __, __, // 2
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // 3
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // 4
    __, __, __, __, __, __, __, __, __, __, __, __, BS, __, __, __, // 5
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // 6
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // 7
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // 8
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // 9
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // A
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // B
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // C
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // D
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // E
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // F
];

/// Stack-buffered SHA-256 writer that feeds `Sha256::update` in exact 64-byte
/// block multiples so large prompt spans stream straight into block compression
/// without heap buffer allocation or internal partial-block realignment.
struct HashWriter {
    hasher: Sha256,
    buf: [u8; STREAM_BUFFER_BYTES],
    len: usize,
}

impl HashWriter {
    #[inline]
    fn new() -> Self {
        Self {
            hasher: Sha256::new(),
            buf: [0u8; STREAM_BUFFER_BYTES],
            len: 0,
        }
    }

    #[inline(always)]
    fn write_byte(&mut self, byte: u8) {
        if self.len < STREAM_BUFFER_BYTES {
            self.buf[self.len] = byte;
            self.len += 1;
        } else {
            self.write_bytes_slow(std::slice::from_ref(&byte));
        }
    }

    #[inline(always)]
    fn write_bytes(&mut self, bytes: &[u8]) {
        let rem = STREAM_BUFFER_BYTES - self.len;
        if bytes.len() <= rem {
            self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
        } else {
            self.write_bytes_slow(bytes);
        }
    }

    #[inline(never)]
    fn write_bytes_slow(&mut self, mut bytes: &[u8]) {
        if self.len > 0 {
            let needed = STREAM_BUFFER_BYTES - self.len;
            self.buf[self.len..STREAM_BUFFER_BYTES].copy_from_slice(&bytes[..needed]);
            self.hasher.update(&self.buf);
            self.len = 0;
            bytes = &bytes[needed..];
        }
        if bytes.len() >= STREAM_BUFFER_BYTES {
            let aligned = bytes.len() & !(SHA256_BLOCK_BYTES - 1);
            self.hasher.update(&bytes[..aligned]);
            bytes = &bytes[aligned..];
        }
        if !bytes.is_empty() {
            self.buf[..bytes.len()].copy_from_slice(bytes);
            self.len = bytes.len();
        }
    }

    #[inline]
    fn write_u64(&mut self, mut value: u64) {
        let mut digits = [0u8; 20];
        let mut pos = digits.len();
        loop {
            pos -= 1;
            digits[pos] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        self.write_bytes(&digits[pos..]);
    }

    #[inline]
    fn write_i64(&mut self, value: i64) {
        if value < 0 {
            self.write_byte(b'-');
            self.write_u64(value.unsigned_abs());
        } else {
            self.write_u64(value as u64);
        }
    }

    #[inline]
    fn write_opt_u64(&mut self, value: Option<u64>) {
        match value {
            Some(number) => self.write_u64(number),
            None => self.write_bytes(b"null"),
        }
    }

    #[inline]
    fn write_budget_class(&mut self, class: BudgetClass) {
        let label = match class {
            BudgetClass::Ordinary => b"\"Ordinary\"".as_slice(),
            BudgetClass::Closeout => b"\"Closeout\"".as_slice(),
        };
        self.write_bytes(label);
    }

    fn write_json_str(&mut self, value: &str) {
        static HEX_DIGITS: [u8; 16] = *b"0123456789abcdef";
        self.write_byte(b'"');
        let bytes = value.as_bytes();
        let len = bytes.len();
        let mut start = 0;
        let mut i = 0;

        // Branchless 16-byte SIMD-friendly window scan across unescaped spans.
        while i + 16 <= len {
            let chunk = &bytes[i..i + 16];
            let mut flag = 0u8;
            for k in 0..16 {
                let b = chunk[k];
                flag |= ((b < 0x20) as u8) | ((b == b'"') as u8) | ((b == b'\\') as u8);
            }
            if flag == 0 {
                i += 16;
                continue;
            }
            for k in 0..16 {
                let idx = i + k;
                let byte = chunk[k];
                let escape = ESCAPE[byte as usize];
                if escape != 0 {
                    if start < idx {
                        self.write_bytes(&bytes[start..idx]);
                    }
                    if escape == UU {
                        self.write_bytes(&[
                            b'\\',
                            b'u',
                            b'0',
                            b'0',
                            HEX_DIGITS[(byte >> 4) as usize],
                            HEX_DIGITS[(byte & 0x0f) as usize],
                        ]);
                    } else {
                        self.write_bytes(&[b'\\', escape]);
                    }
                    start = idx + 1;
                }
            }
            i += 16;
        }

        while i < len {
            let byte = bytes[i];
            let escape = ESCAPE[byte as usize];
            if escape != 0 {
                if start < i {
                    self.write_bytes(&bytes[start..i]);
                }
                if escape == UU {
                    self.write_bytes(&[
                        b'\\',
                        b'u',
                        b'0',
                        b'0',
                        HEX_DIGITS[(byte >> 4) as usize],
                        HEX_DIGITS[(byte & 0x0f) as usize],
                    ]);
                } else {
                    self.write_bytes(&[b'\\', escape]);
                }
                start = i + 1;
            }
            i += 1;
        }

        if start < len {
            self.write_bytes(&bytes[start..len]);
        }
        self.write_byte(b'"');
    }

    #[inline]
    fn finish(mut self) -> String {
        if self.len > 0 {
            self.hasher.update(&self.buf[..self.len]);
        }
        hex::encode(self.hasher.finalize())
    }
}

impl Write for HashWriter {
    #[inline(always)]
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.write_bytes(bytes);
        Ok(bytes.len())
    }

    #[inline(always)]
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.write_bytes(bytes);
        Ok(())
    }

    #[inline(always)]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_canonical_value(w: &mut HashWriter, value: &Value) -> Result<()> {
    match value {
        Value::Null => w.write_bytes(b"null"),
        Value::Bool(true) => w.write_bytes(b"true"),
        Value::Bool(false) => w.write_bytes(b"false"),
        Value::Number(number) => {
            if let Some(unsigned) = number.as_u64() {
                w.write_u64(unsigned);
            } else if let Some(signed) = number.as_i64() {
                w.write_i64(signed);
            } else {
                // Delegate float_roundtrip (`zmij`, including `-0.0`) to serde_json.
                serde_json::to_writer(&mut *w, number)?;
            }
        }
        Value::String(text) => w.write_json_str(text),
        Value::Array(values) => {
            w.write_byte(b'[');
            for (index, item) in values.iter().enumerate() {
                if index > 0 {
                    w.write_byte(b',');
                }
                write_canonical_value(w, item)?;
            }
            w.write_byte(b']');
        }
        Value::Object(fields) => {
            // `serde_json` in Cargo.toml does not enable `preserve_order`, so every
            // `Value::Object` is backed by `BTreeMap<String, Value>` and iterates
            // strictly in canonical UTF-8 key order with zero sort allocations.
            w.write_byte(b'{');
            for (index, (key, item)) in fields.iter().enumerate() {
                if index > 0 {
                    w.write_byte(b',');
                }
                w.write_json_str(key);
                w.write_byte(b':');
                write_canonical_value(w, item)?;
            }
            w.write_byte(b'}');
        }
    }
    Ok(())
}

fn write_slice<T, F>(w: &mut HashWriter, items: &[T], mut write_item: F) -> Result<()>
where
    F: FnMut(&mut HashWriter, &T) -> Result<()>,
{
    w.write_byte(b'[');
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            w.write_byte(b',');
        }
        write_item(w, item)?;
    }
    w.write_byte(b']');
    Ok(())
}

// Exhaustive destructuring requires a field addition to update its canonical
// representation. Maps emit every field in lexical key order; sequences retain
// their original order and optional fields retain their explicit null values.
fn write_object_ref(w: &mut HashWriter, value: &ObjectRef) {
    let ObjectRef {
        id,
        revision,
        sha256,
    } = value;
    w.write_bytes(b"{\"id\":");
    w.write_json_str(id);
    w.write_bytes(b",\"revision\":");
    w.write_u64(*revision);
    w.write_bytes(b",\"sha256\":");
    w.write_json_str(sha256);
    w.write_byte(b'}');
}

fn write_object_refs(w: &mut HashWriter, items: &[ObjectRef]) {
    w.write_byte(b'[');
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            w.write_byte(b',');
        }
        write_object_ref(w, item);
    }
    w.write_byte(b']');
}

fn write_resources(w: &mut HashWriter, value: &Resources) {
    let Resources {
        attempts,
        input_bytes,
        output_bytes,
        navigation_bytes,
        retained_bytes,
    } = value;
    w.write_bytes(b"{\"attempts\":");
    w.write_u64(*attempts);
    w.write_bytes(b",\"input_bytes\":");
    w.write_u64(*input_bytes);
    w.write_bytes(b",\"navigation_bytes\":");
    w.write_u64(*navigation_bytes);
    w.write_bytes(b",\"output_bytes\":");
    w.write_u64(*output_bytes);
    w.write_bytes(b",\"retained_bytes\":");
    w.write_u64(*retained_bytes);
    w.write_byte(b'}');
}

fn write_stored_object(w: &mut HashWriter, value: &StoredObject) -> Result<()> {
    let StoredObject {
        id,
        revision,
        kind,
        body,
    } = value;
    w.write_bytes(b"{\"body\":");
    write_canonical_value(w, body)?;
    w.write_bytes(b",\"id\":");
    w.write_json_str(id);
    w.write_bytes(b",\"kind\":");
    w.write_json_str(kind);
    w.write_bytes(b",\"revision\":");
    w.write_u64(*revision);
    w.write_byte(b'}');
    Ok(())
}

fn write_change(w: &mut HashWriter, value: &Change) -> Result<()> {
    let Change {
        expected_revision,
        object,
        depends_on,
    } = value;
    w.write_bytes(b"{\"depends_on\":");
    write_object_refs(w, depends_on);
    w.write_bytes(b",\"expected_revision\":");
    w.write_opt_u64(*expected_revision);
    w.write_bytes(b",\"object\":");
    write_stored_object(w, object)?;
    w.write_byte(b'}');
    Ok(())
}

fn write_invocation_spec(w: &mut HashWriter, value: &InvocationSpec) -> Result<()> {
    let InvocationSpec {
        id,
        expected_epoch,
        request,
        reservation,
        class,
    } = value;
    w.write_bytes(b"{\"class\":");
    w.write_budget_class(*class);
    w.write_bytes(b",\"expected_epoch\":");
    w.write_u64(*expected_epoch);
    w.write_bytes(b",\"id\":");
    w.write_json_str(id);
    w.write_bytes(b",\"request\":");
    write_canonical_value(w, request)?;
    w.write_bytes(b",\"reservation\":");
    write_resources(w, reservation);
    w.write_byte(b'}');
    Ok(())
}

fn write_terminal_evidence_reservation(w: &mut HashWriter, value: &TerminalEvidenceReservation) {
    let TerminalEvidenceReservation {
        id,
        max_object_bytes,
        class,
    } = value;
    w.write_bytes(b"{\"class\":");
    w.write_budget_class(*class);
    w.write_bytes(b",\"id\":");
    w.write_json_str(id);
    w.write_bytes(b",\"max_object_bytes\":");
    w.write_u64(*max_object_bytes);
    w.write_byte(b'}');
}

fn write_terminal_evidence_reservations(
    w: &mut HashWriter,
    items: &[TerminalEvidenceReservation],
) {
    w.write_byte(b'[');
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            w.write_byte(b',');
        }
        write_terminal_evidence_reservation(w, item);
    }
    w.write_byte(b']');
}

fn write_intent(w: &mut HashWriter, value: &Intent) -> Result<()> {
    let Intent {
        id,
        body,
        depends_on,
        reservation,
        class,
    } = value;
    w.write_bytes(b"{\"body\":");
    write_canonical_value(w, body)?;
    w.write_bytes(b",\"class\":");
    w.write_budget_class(*class);
    w.write_bytes(b",\"depends_on\":");
    write_object_refs(w, depends_on);
    w.write_bytes(b",\"id\":");
    w.write_json_str(id);
    w.write_bytes(b",\"reservation\":");
    write_resources(w, reservation);
    w.write_byte(b'}');
    Ok(())
}

fn write_decision(w: &mut HashWriter, value: &Decision) -> Result<()> {
    let Decision {
        expected_epoch,
        invocation_id,
        response_hash,
        changes,
        intents,
    } = value;
    w.write_bytes(b"{\"changes\":");
    write_slice(w, changes, write_change)?;
    w.write_bytes(b",\"expected_epoch\":");
    w.write_u64(*expected_epoch);
    w.write_bytes(b",\"intents\":");
    write_slice(w, intents, write_intent)?;
    w.write_bytes(b",\"invocation_id\":");
    w.write_json_str(invocation_id);
    w.write_bytes(b",\"response_hash\":");
    w.write_json_str(response_hash);
    w.write_byte(b'}');
    Ok(())
}

pub(super) fn invocation(spec: &InvocationSpec) -> Result<String> {
    let mut writer = HashWriter::new();
    write_invocation_spec(&mut writer, spec)?;
    Ok(writer.finish())
}

pub(super) fn atomic_admission(
    expected_start_epoch: u64,
    changes: &[Change],
    spec: &InvocationSpec,
    terminal_slots: &[TerminalEvidenceReservation],
) -> Result<String> {
    let mut writer = HashWriter::new();
    writer.write_bytes(b"[\"atomic-invocation-admission-v1\",");
    writer.write_u64(expected_start_epoch);
    writer.write_byte(b',');
    write_slice(&mut writer, changes, write_change)?;
    writer.write_byte(b',');
    write_invocation_spec(&mut writer, spec)?;
    writer.write_byte(b',');
    write_terminal_evidence_reservations(&mut writer, terminal_slots);
    writer.write_byte(b']');
    Ok(writer.finish())
}

pub(super) fn decision(decision: &Decision) -> Result<String> {
    let mut writer = HashWriter::new();
    write_decision(&mut writer, decision)?;
    Ok(writer.finish())
}

#[cfg(test)]
mod tests {
    use super::super::object_encoding::{fingerprint_serialized, CanonicalObject, CanonicalValue};
    use super::*;
    use serde::ser::{SerializeMap, SerializeSeq};
    use serde::{Serialize, Serializer};
    use serde_json::{json, Number};

    struct RefCanonical<'a, T: ?Sized>(&'a T);

    impl<T> Serialize for RefCanonical<'_, [T]>
    where
        for<'a> RefCanonical<'a, T>: Serialize,
    {
        fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
            let mut sequence = serializer.serialize_seq(Some(self.0.len()))?;
            for value in self.0 {
                sequence.serialize_element(&RefCanonical(value))?;
            }
            sequence.end()
        }
    }

    impl Serialize for RefCanonical<'_, ObjectRef> {
        fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
            let ObjectRef {
                id,
                revision,
                sha256,
            } = self.0;
            let mut map = serializer.serialize_map(Some(3))?;
            map.serialize_entry("id", id)?;
            map.serialize_entry("revision", revision)?;
            map.serialize_entry("sha256", sha256)?;
            map.end()
        }
    }

    impl Serialize for RefCanonical<'_, Resources> {
        fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
            let Resources {
                attempts,
                input_bytes,
                output_bytes,
                navigation_bytes,
                retained_bytes,
            } = self.0;
            let mut map = serializer.serialize_map(Some(5))?;
            map.serialize_entry("attempts", attempts)?;
            map.serialize_entry("input_bytes", input_bytes)?;
            map.serialize_entry("navigation_bytes", navigation_bytes)?;
            map.serialize_entry("output_bytes", output_bytes)?;
            map.serialize_entry("retained_bytes", retained_bytes)?;
            map.end()
        }
    }

    impl Serialize for RefCanonical<'_, Change> {
        fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
            let Change {
                expected_revision,
                object,
                depends_on,
            } = self.0;
            let mut map = serializer.serialize_map(Some(3))?;
            map.serialize_entry("depends_on", &RefCanonical(depends_on.as_slice()))?;
            map.serialize_entry("expected_revision", expected_revision)?;
            map.serialize_entry("object", &CanonicalObject(object))?;
            map.end()
        }
    }

    impl Serialize for RefCanonical<'_, InvocationSpec> {
        fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
            let InvocationSpec {
                id,
                expected_epoch,
                request,
                reservation,
                class,
            } = self.0;
            let mut map = serializer.serialize_map(Some(5))?;
            map.serialize_entry("class", class)?;
            map.serialize_entry("expected_epoch", expected_epoch)?;
            map.serialize_entry("id", id)?;
            map.serialize_entry("request", &CanonicalValue(request))?;
            map.serialize_entry("reservation", &RefCanonical(reservation))?;
            map.end()
        }
    }

    impl Serialize for RefCanonical<'_, TerminalEvidenceReservation> {
        fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
            let TerminalEvidenceReservation {
                id,
                max_object_bytes,
                class,
            } = self.0;
            let mut map = serializer.serialize_map(Some(3))?;
            map.serialize_entry("class", class)?;
            map.serialize_entry("id", id)?;
            map.serialize_entry("max_object_bytes", max_object_bytes)?;
            map.end()
        }
    }

    impl Serialize for RefCanonical<'_, Intent> {
        fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
            let Intent {
                id,
                body,
                depends_on,
                reservation,
                class,
            } = self.0;
            let mut map = serializer.serialize_map(Some(5))?;
            map.serialize_entry("body", &CanonicalValue(body))?;
            map.serialize_entry("class", class)?;
            map.serialize_entry("depends_on", &RefCanonical(depends_on.as_slice()))?;
            map.serialize_entry("id", id)?;
            map.serialize_entry("reservation", &RefCanonical(reservation))?;
            map.end()
        }
    }

    impl Serialize for RefCanonical<'_, Decision> {
        fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
            let Decision {
                expected_epoch,
                invocation_id,
                response_hash,
                changes,
                intents,
            } = self.0;
            let mut map = serializer.serialize_map(Some(5))?;
            map.serialize_entry("changes", &RefCanonical(changes.as_slice()))?;
            map.serialize_entry("expected_epoch", expected_epoch)?;
            map.serialize_entry("intents", &RefCanonical(intents.as_slice()))?;
            map.serialize_entry("invocation_id", invocation_id)?;
            map.serialize_entry("response_hash", response_hash)?;
            map.end()
        }
    }

    fn build_large_prompt() -> String {
        let mut s = String::with_capacity(140_000);
        for b in 0u8..=0x7f {
            s.push(b as char);
        }
        s.push_str("Unicode boundaries: café 🚀 日本語 — \"quoted\" \\backslash\\ \n\r\t\u{0000}\u{001f}");
        let chunk = "Prompt context line with \"quotes\", \\paths\\, tabs\tand newlines\n";
        while s.len() < 131_072 {
            s.push_str(chunk);
        }
        s
    }

    #[test]
    fn canonical_digests_match_reference_bit_for_bit() {
        let large_prompt = build_large_prompt();
        let neg_zero = Value::Number(Number::from_f64(-0.0).unwrap());
        let pos_zero = Value::Number(Number::from_f64(0.0).unwrap());
        let sci_float = Value::Number(Number::from_f64(1.23456789e-25).unwrap());

        let spec = InvocationSpec {
            id: "inv-\"escaped\"-\n-01".into(),
            expected_epoch: u64::MAX,
            request: json!({
                "z_last": [null, true, false, 0, -1, i64::MIN, u64::MAX, neg_zero, pos_zero, sci_float],
                "a_prompt": large_prompt,
                "m_nested": { "beta": 2, "alpha": "value" }
            }),
            reservation: Resources {
                attempts: 1,
                input_bytes: 262_144,
                output_bytes: 65_536,
                navigation_bytes: 8_192,
                retained_bytes: 0,
            },
            class: BudgetClass::Ordinary,
        };

        assert_eq!(
            invocation(&spec).unwrap(),
            fingerprint_serialized(&RefCanonical(&spec)).unwrap()
        );

        let changes = vec![
            Change {
                expected_revision: None,
                object: StoredObject {
                    id: "obj-1".into(),
                    revision: 1,
                    kind: "state/v1".into(),
                    body: json!({ "payload": "x".repeat(16_385), "empty": {}, "arr": [] }),
                },
                depends_on: vec![],
            },
            Change {
                expected_revision: Some(42),
                object: StoredObject {
                    id: "obj-2".into(),
                    revision: 43,
                    kind: "note/v1".into(),
                    body: json!({ "ctrl": "\u{0001}\u{0008}\u{000c}\u{001b}" }),
                },
                depends_on: vec![ObjectRef {
                    id: "obj-1".into(),
                    revision: 1,
                    sha256: "a".repeat(64),
                }],
            },
        ];

        let slots = vec![
            TerminalEvidenceReservation {
                id: "slot-1".into(),
                max_object_bytes: 32_768,
                class: BudgetClass::Ordinary,
            },
            TerminalEvidenceReservation {
                id: "slot-2".into(),
                max_object_bytes: 4_096,
                class: BudgetClass::Closeout,
            },
        ];

        assert_eq!(
            atomic_admission(17, &changes, &spec, &slots).unwrap(),
            fingerprint_serialized(&(
                "atomic-invocation-admission-v1",
                17u64,
                RefCanonical(changes.as_slice()),
                RefCanonical(&spec),
                RefCanonical(slots.as_slice()),
            ))
            .unwrap()
        );

        let dec = Decision {
            expected_epoch: 18,
            invocation_id: spec.id.clone(),
            response_hash: "f".repeat(64),
            changes,
            intents: vec![Intent {
                id: "intent-1".into(),
                body: json!({ "action": "notify", "size": 8192 }),
                depends_on: vec![ObjectRef {
                    id: "obj-2".into(),
                    revision: 43,
                    sha256: "b".repeat(64),
                }],
                reservation: Resources {
                    attempts: 2,
                    input_bytes: 1024,
                    output_bytes: 2048,
                    navigation_bytes: 512,
                    retained_bytes: 4096,
                },
                class: BudgetClass::Closeout,
            }],
        };

        assert_eq!(
            decision(&dec).unwrap(),
            fingerprint_serialized(&RefCanonical(&dec)).unwrap()
        );
    }
}
