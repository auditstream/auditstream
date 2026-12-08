//! `resolve_precedence` on any SQL text, `auditstream.actor` setting and `request.jwt.claims`.
//!
//! Input: the three values separated by a `0xFF` byte, which UTF-8 never contains; a part that is
//! missing or not UTF-8 is `None`.
//!
//! Checks that an actor comes with a source that carries one, and that a resolved actor and
//! context, sent back as the `auditstream.actor` setting, resolve to the same values.

#![no_main]

use auditstream_core::{ActorSource, resolve_precedence};
use libfuzzer_sys::fuzz_target;
use serde_json::Value;

fuzz_target!(|data: &[u8]| {
    let mut parts = data
        .split(|byte| *byte == 0xFF)
        .map(|part| std::str::from_utf8(part).ok());
    let sql = parts.next().flatten().unwrap_or("");
    let set_config = parts.next().flatten();
    let jwt_claims = parts.next().flatten();

    let resolved = resolve_precedence(sql, set_config, jwt_claims);
    let carries_actor = matches!(
        resolved.actor_source,
        Some(ActorSource::SetConfig | ActorSource::Comment | ActorSource::Jwt)
    );
    assert_eq!(resolved.actor.is_some(), carries_actor, "{resolved:?}");
    assert!(
        resolved.context.is_none() || resolved.actor.is_some(),
        "{resolved:?}"
    );

    let Some(Value::Object(mut payload)) = resolved.actor.clone() else {
        return;
    };
    for key in ["type", "id"] {
        assert!(
            payload
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty()),
            "{key} of {payload:?}"
        );
    }
    if let Some(context) = resolved.context.clone() {
        payload.insert("context".to_owned(), context);
    }
    let setting = serde_json::to_string(&Value::Object(payload)).expect("serialize");
    let again = resolve_precedence("", Some(&setting), None);
    assert_eq!(
        again.actor_source,
        Some(ActorSource::SetConfig),
        "{setting}"
    );
    assert_eq!(
        (again.actor, again.context),
        (resolved.actor, resolved.context),
        "{setting}"
    );
});
