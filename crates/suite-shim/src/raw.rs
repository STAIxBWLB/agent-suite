//! A captured result held as compact JSON text and shared between equal
//! results (#162). Only the result a request needs is parsed.

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeSeed, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Value, value::RawValue};
use std::{cell::RefCell, fmt, sync::Arc};

/// One captured result. Equality compares parsed JSON, so key order and
/// spacing do not count. The text never holds a line break, so it can be
/// written into a newline-delimited frame as is.
#[derive(Clone)]
pub struct Raw(Arc<RawValue>);

thread_local! {
    /// Results already held while a snapshot loads, for sharing equal text.
    static INTERNED: RefCell<Option<Vec<Arc<RawValue>>>> = const { RefCell::new(None) };
}

impl Raw {
    pub fn get(&self) -> &str {
        self.0.get()
    }

    pub fn as_raw(&self) -> &RawValue {
        &self.0
    }

    /// Parse the result where a field is read or a comparison needs it.
    pub fn to_value(&self) -> Value {
        serde_json::from_str(self.0.get()).expect("a raw result is valid JSON")
    }

    /// Whether both hold the same allocation.
    pub fn shares(&self, other: &Raw) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    fn new(raw: Box<RawValue>) -> Self {
        let raw = if raw.get().contains(['\n', '\r']) {
            let value: Value = serde_json::from_str(raw.get()).expect("valid JSON");
            serde_json::value::to_raw_value(&value).expect("a value serializes")
        } else {
            raw
        };
        INTERNED.with(|interned| {
            let mut interned = interned.borrow_mut();
            let Some(held) = interned.as_mut() else {
                return Raw(Arc::from(raw));
            };
            if let Some(existing) = held.iter().find(|held| held.get() == raw.get()) {
                return Raw(existing.clone());
            }
            let raw: Arc<RawValue> = Arc::from(raw);
            held.push(raw.clone());
            Raw(raw)
        })
    }
}

/// Rewrite JSON text into serde_json's compact form while it streams, with no
/// tree: the form a `Value` serializes to, so `0.000001` becomes `1e-6`.
pub fn compact(text: &str) -> Option<String> {
    let mut output = Vec::with_capacity(text.len());
    let mut deserializer = serde_json::Deserializer::from_str(text);
    Writer(&mut output).deserialize(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    String::from_utf8(output).ok()
}

struct Writer<'a>(&'a mut Vec<u8>);

impl Writer<'_> {
    fn put<T: Serialize + ?Sized, E: serde::de::Error>(self, value: &T) -> Result<(), E> {
        serde_json::to_writer(&mut *self.0, value).map_err(E::custom)
    }
}

impl<'de> DeserializeSeed<'de> for Writer<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Writer<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JSON")
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<(), E> {
        self.put(&value)
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<(), E> {
        self.put(&value)
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<(), E> {
        self.put(&value)
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<(), E> {
        // The same number form `Value` writes.
        self.put(&Value::from(value))
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<(), E> {
        self.put(value)
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        self.0.extend_from_slice(b"null");
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        self.0.push(b'[');
        let mut first = true;
        loop {
            let at = self.0.len();
            if !first {
                self.0.push(b',');
            }
            if seq.next_element_seed(Writer(&mut *self.0))?.is_none() {
                self.0.truncate(at);
                break;
            }
            first = false;
        }
        self.0.push(b']');
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        self.0.push(b'{');
        let mut first = true;
        loop {
            let at = self.0.len();
            if !first {
                self.0.push(b',');
            }
            if map.next_key_seed(Writer(&mut *self.0))?.is_none() {
                self.0.truncate(at);
                break;
            }
            self.0.push(b':');
            map.next_value_seed(Writer(&mut *self.0))?;
            first = false;
        }
        self.0.push(b'}');
        Ok(())
    }
}

/// Parse a snapshot without a `Value` tree of the whole file, holding equal
/// results once.
pub fn parse_snapshot(bytes: &[u8]) -> serde_json::Result<crate::Snapshot> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            INTERNED.with(|interned| interned.borrow_mut().take());
        }
    }
    INTERNED.with(|interned| *interned.borrow_mut() = Some(Vec::new()));
    let _reset = Reset;
    serde_json::from_slice(bytes)
}

impl From<Value> for Raw {
    fn from(value: Value) -> Self {
        Raw(Arc::from(
            serde_json::value::to_raw_value(&value).expect("a value serializes"),
        ))
    }
}

impl PartialEq for Raw {
    fn eq(&self, other: &Self) -> bool {
        self.shares(other) || self.get() == other.get() || self.to_value() == other.to_value()
    }
}

impl fmt::Debug for Raw {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.get())
    }
}

impl fmt::Display for Raw {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.get())
    }
}

impl Serialize for Raw {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Raw {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Box::<RawValue>::deserialize(deserializer).map(Raw::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn equal_results_share_one_allocation_and_line_breaks_are_removed() {
        let text = br#"{"lazy":true,"initialize":{"a":{"initialize":{"x":1},"tools_list":{"tools":[1]}},"b":{"initialize":{"x":2},"tools_list":{"tools":[1]}}},"stateless_tools_list":{"tools":
 [1]},"skills_list":{"tools":[1]}}"#;
        let snapshot = parse_snapshot(text).unwrap();
        let a = &snapshot.initialize["a"].tools_list;
        assert!(a.shares(&snapshot.initialize["b"].tools_list));
        assert!(a.shares(snapshot.skills_list.as_ref().unwrap()));
        let stateless = snapshot.stateless_tools_list.as_ref().unwrap();
        assert!(!stateless.get().contains('\n'));
        assert_eq!(stateless, a);
        // Outside a load nothing is interned.
        let again: Raw = serde_json::from_str(r#"{"tools":[1]}"#).unwrap();
        assert!(!again.shares(a));
        assert_eq!(
            Raw::from(json!({"b":1,"a":2})),
            serde_json::from_str::<Raw>(r#"{"a":2, "b":1}"#).unwrap()
        );
    }
}
