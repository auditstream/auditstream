//! The JSON parsers of the reader and the reference decoder on any text.
//!
//! - `RawJson::from_string` accepts every value that `to_value` accepts (`to_value` only adds a
//!   nesting limit and rejects escapes that are not Unicode scalar values), and keeps the same
//!   text when given its own output.
//! - Without `serde_json`'s reserved keys, `to_value` gives the same result as
//!   `serde_json::from_str::<Value>`, and rejects the same texts.

#![no_main]

use auditstream_core::RawJson;
use auditstream_core::json::to_value;
use libfuzzer_sys::fuzz_target;
use serde_json::Value;

fuzz_target!(|text: &str| {
    let value = to_value(text);
    let raw = RawJson::from_string(text.to_owned());
    if value.is_some() {
        assert!(
            raw.is_ok(),
            "to_value accepts what RawJson rejects: {text:?}"
        );
    }
    if let Ok(raw) = &raw {
        let again =
            RawJson::from_string(raw.get().to_owned()).expect("RawJson accepts its own text");
        assert_eq!(again.get(), raw.get());
    }
    let parsed = serde_json::from_str::<Value>(text).ok();
    match &value {
        Some(value) if !has_reserved_key(value) => {
            assert_eq!(
                Some(value),
                parsed.as_ref(),
                "to_value and serde_json differ on {text:?}"
            );
        }
        // A reserved key may be written with `\u` escapes.
        None if !text.contains("serde_json") && !text.contains("\\u") => {
            assert_eq!(
                parsed, None,
                "serde_json accepts what to_value rejects: {text:?}"
            );
        }
        _ => {}
    }
});

/// Whether `value` has a key that `serde_json` treats specially when it comes first in an object.
fn has_reserved_key(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(has_reserved_key),
        Value::Object(map) => map
            .iter()
            .any(|(key, item)| key.starts_with("$serde_json::private::") || has_reserved_key(item)),
        _ => false,
    }
}
