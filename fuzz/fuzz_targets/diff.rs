//! `diff::changed` on any two JSON values.
//!
//! Input: the two texts separated by a `0xFF` byte. Checks that a value has no change against
//! itself, that the changed keys are the same in both directions, and that they come in `jsonb`
//! key order without repeats.

#![no_main]

use std::cmp::Ordering;

use auditstream_core::RawJson;
use auditstream_core::diff::{changed, jsonb_key_cmp};
use libfuzzer_sys::fuzz_target;
use serde_json::Value;

fuzz_target!(|data: &[u8]| {
    let mut parts = data.splitn(2, |byte| *byte == 0xFF);
    let raw = |part: Option<&[u8]>| {
        let text = std::str::from_utf8(part?).ok()?;
        RawJson::from_string(text.to_owned()).ok()
    };
    let (Some(before), Some(after)) = (raw(parts.next()), raw(parts.next())) else {
        return;
    };

    for value in [&before, &after] {
        let itself = changed(Some(value), Some(value));
        if matches!(
            auditstream_core::json::to_value(value.get()),
            Some(Value::Object(_))
        ) {
            assert_eq!(itself, Some(Vec::new()), "{value:?}");
        } else {
            assert_eq!(itself, None, "{value:?}");
        }
    }

    let forward = changed(Some(&before), Some(&after));
    let backward = changed(Some(&after), Some(&before));
    assert_eq!(forward, backward, "{before:?} {after:?}");
    if let Some(keys) = forward {
        assert!(
            keys.windows(2)
                .all(|pair| jsonb_key_cmp(&pair[0], &pair[1]) == Ordering::Less),
            "{keys:?}"
        );
    }
});
