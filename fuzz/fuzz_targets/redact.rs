//! Redaction of `before` and `after` on any two JSON values.
//!
//! Input: the two texts separated by a `0xFF` byte. Each of the two modes runs on an `UPDATE`
//! event that carries them. When redaction succeeds, every top-level key it names holds
//! `"[redacted]"` (mask) or is gone, also from `changed` (remove); when it fails, the event is
//! unchanged.

#![no_main]

use auditstream_core::json::to_value;
use auditstream_core::redact::{MASK_PLACEHOLDER, Redaction, RedactionMode, RedactionRule};
use auditstream_core::{CURRENT_SCHEMA_VERSION, Event, Op, RawJson, Source};
use libfuzzer_sys::fuzz_target;
use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

// Blank column names are rejected by `Redaction::validate`.
const COLUMNS: [&str; 6] = [
    "ssn",
    "token",
    "a",
    "0",
    "é",
    "$serde_json::private::Number",
];

fn event(before: &RawJson, after: &RawJson) -> Event {
    Event {
        event_id: Uuid::from_u128(1),
        occurred_at: OffsetDateTime::UNIX_EPOCH,
        source: Source::Db,
        schema_name: Some("public".to_owned()),
        table_name: Some("invoice".to_owned()),
        op: Op::Update,
        record_id: None,
        before: Some(before.clone()),
        after: Some(after.clone()),
        changed: Some(
            COLUMNS
                .iter()
                .map(|c| (*c).to_owned())
                .chain(["other".to_owned()])
                .collect(),
        ),
        actor: None,
        context: None,
        actor_source: None,
        db_user: "app_user".to_owned(),
        schema_version: CURRENT_SCHEMA_VERSION,
    }
}

fn top_level(raw: Option<&RawJson>) -> Option<serde_json::Map<String, Value>> {
    match to_value(raw?.get())? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fuzz_target!(|data: &[u8]| {
    let mut parts = data.splitn(2, |byte| *byte == 0xFF);
    let raw = |part: Option<&[u8]>| {
        let text = std::str::from_utf8(part?).ok()?;
        RawJson::from_string(text.to_owned()).ok()
    };
    let (Some(before), Some(after)) = (raw(parts.next()), raw(parts.next())) else {
        return;
    };

    for mode in [RedactionMode::Mask, RedactionMode::Remove] {
        let redaction = Redaction::new(vec![RedactionRule::for_all(COLUMNS, mode)]);
        let compiled = redaction.compile().expect("the rule is valid");
        let original = event(&before, &after);
        let mut redacted = original.clone();
        if compiled.apply(&mut redacted).is_err() {
            assert_eq!(redacted, original, "a failed redaction changed the event");
            continue;
        }
        for side in [redacted.before.as_ref(), redacted.after.as_ref()] {
            // Values nested deeper than to_value's limit cannot be checked here.
            let Some(map) = top_level(side) else { continue };
            for column in COLUMNS {
                match mode {
                    RedactionMode::Mask => assert!(
                        map.get(column)
                            .is_none_or(|v| v.as_str() == Some(MASK_PLACEHOLDER)),
                        "{column} not masked in {side:?}"
                    ),
                    RedactionMode::Remove => {
                        assert!(
                            !map.contains_key(column),
                            "{column} not removed from {side:?}"
                        );
                    }
                }
            }
        }
        if mode == RedactionMode::Remove {
            let changed = redacted.changed.unwrap_or_default();
            assert!(
                COLUMNS.iter().all(|c| !changed.iter().any(|k| k == c)),
                "{changed:?}"
            );
        }
    }
});
