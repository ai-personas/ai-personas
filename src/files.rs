//! Shared strict JSON parsing (rejecting duplicate keys) and canonical relative path validation.
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{map::Entry as MapEntry, Map, Number, Value};
use std::{cell::Cell, fmt};
use thiserror::Error;

pub(crate) fn canonical_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path
            .chars()
            .any(|c| c.is_control() || c == '\\' || c == ':')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum JsonProfileError {
    #[error("invalid UTF-8 JSON or non-scalar string escape")]
    InvalidJson,
    #[error("duplicate decoded object member name")]
    DuplicateKey,
}

#[derive(Clone, Copy)]
struct UniqueJson<'a> {
    duplicate_key: &'a Cell<bool>,
}

impl<'de> DeserializeSeed<'de> for UniqueJson<'_> {
    type Value = Value;

    #[inline]
    fn deserialize<D>(self, deserializer: D) -> Result<Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for UniqueJson<'_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JSON with unique decoded member names")
    }

    #[inline]
    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    #[inline]
    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Number(Number::from(value)))
    }

    #[inline]
    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Number(Number::from(value)))
    }

    #[inline]
    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite JSON number"))
    }

    #[inline]
    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    #[inline]
    fn visit_none<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    #[inline]
    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    #[inline]
    fn visit_string<E: de::Error>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    #[inline]
    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Value, A::Error> {
        let mut values = match sequence.size_hint() {
            Some(hint) => Vec::with_capacity(hint.min(4096)),
            None => Vec::new(),
        };
        while let Some(value) = sequence.next_element_seed(self)? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    #[inline]
    fn visit_map<A: MapAccess<'de>>(self, mut object: A) -> Result<Value, A::Error> {
        let mut values = Map::new();
        while let Some(key) = object.next_key::<String>()? {
            match values.entry(key) {
                MapEntry::Occupied(_) => {
                    self.duplicate_key.set(true);
                    return Err(de::Error::custom("duplicate decoded object member name"));
                }
                MapEntry::Vacant(vacant) => {
                    let value = object.next_value_seed(self)?;
                    vacant.insert(value);
                }
            }
        }
        Ok(Value::Object(values))
    }
}

/// Independent strict parser. Checks duplicate member names after JSON decoding,
/// recursively, and rejects invalid UTF-8, unpaired surrogates, excessive nesting
/// depth, and trailing data.
pub fn parse_json_unique(bytes: &[u8]) -> Result<Value, JsonProfileError> {
    let text = std::str::from_utf8(bytes).map_err(|_| JsonProfileError::InvalidJson)?;
    let duplicate_key = Cell::new(false);
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let value = match (UniqueJson {
        duplicate_key: &duplicate_key,
    })
    .deserialize(&mut deserializer)
    {
        Ok(value) => value,
        Err(_) if duplicate_key.get() => return Err(JsonProfileError::DuplicateKey),
        Err(_) => return Err(JsonProfileError::InvalidJson),
    };
    deserializer
        .end()
        .map_err(|_| JsonProfileError::InvalidJson)?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::{canonical_relative_path, parse_json_unique, JsonProfileError};

    #[test]
    fn parse_json_unique_rejects_duplicate_keys() {
        assert_eq!(
            parse_json_unique(br#"{"a":1,"a":2}"#),
            Err(JsonProfileError::DuplicateKey)
        );
        assert!(parse_json_unique(br#"{"a":1,"b":{"c":2}}"#).is_ok());
    }

    #[test]
    fn canonical_relative_path_checks_traversal() {
        assert!(canonical_relative_path("a/b/c.txt"));
        assert!(!canonical_relative_path("../escape"));
        assert!(!canonical_relative_path("/abs/path"));
    }
}
