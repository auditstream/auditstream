use std::fs;
use std::path::PathBuf;
use std::str::FromStr;

use auditstream_core::{
    Actor, ActorPayload, ActorSource, ActorType, Batch, CURRENT_SCHEMA_VERSION, Context, CoreError,
    Cursor, Event, MAX_PAYLOAD_BYTES, NestedActor, Op, RawJson, Source, validate_actor_payload,
};
use proptest::prelude::*;
use serde_json::Value;
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};
use uuid::Uuid;

fn spec_dir() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from)
        .join("../..")
        .join("spec")
}

fn load_schema(rel: &str) -> jsonschema::Validator {
    let raw = fs::read_to_string(spec_dir().join(rel)).expect("read schema file");
    let schema: Value = serde_json::from_str(&raw).expect("parse schema JSON");
    jsonschema::validator_for(&schema).expect("compile JSON schema")
}

fn raw_json(s: &str) -> RawJson {
    RawJson::from_string(s.to_owned()).expect("valid raw json")
}

#[test]
fn actor_matches_spec_schema_and_key_order() {
    let validator = load_schema("schemas/actor.schema.json");

    let actor = Actor {
        actor_type: ActorType::AiAgent,
        id: "billing-agent".to_owned(),
        on_behalf_of: Some(NestedActor::new(ActorType::User, "usr_42")),
        tenant: Some("org_acme".to_owned()),
    };
    let context = Context {
        request_id: Some("req_01".to_owned()),
        source: Some("api".to_owned()),
        ip: None,
        user_agent: None,
    };

    let json = validate_actor_payload(&actor, Some(&context)).expect("valid payload");
    assert_eq!(
        json,
        r#"{"type":"ai_agent","id":"billing-agent","onBehalfOf":{"type":"user","id":"usr_42"},"tenant":"org_acme","context":{"requestId":"req_01","source":"api"}}"#
    );

    let value: Value = serde_json::from_str(&json).expect("parse serialized actor payload");
    assert!(
        validator.is_valid(&value),
        "actor payload failed actor.schema.json"
    );

    // Also validate bare Actor without context.
    let actor_json = serde_json::to_string(&actor).expect("serialize actor");
    assert_eq!(
        actor_json,
        r#"{"type":"ai_agent","id":"billing-agent","onBehalfOf":{"type":"user","id":"usr_42"},"tenant":"org_acme"}"#
    );
    let actor_val: Value = serde_json::from_str(&actor_json).expect("parse actor json");
    assert!(validator.is_valid(&actor_val));
}

#[test]
fn nested_on_behalf_of_fails_to_deserialize() {
    let deep = r#"{
        "type": "ai_agent",
        "id": "agent_a",
        "onBehalfOf": {
            "type": "ai_agent",
            "id": "agent_b",
            "onBehalfOf": { "type": "user", "id": "usr_1" }
        }
    }"#;
    let err = serde_json::from_str::<Actor>(deep).expect_err("deep onBehalfOf must fail");
    assert!(
        err.to_string().contains("onBehalfOf"),
        "unexpected error: {err}"
    );
}

#[test]
fn actor_ignores_unknown_keys_for_forward_compatibility() {
    let raw = r#"{
        "type": "user",
        "id": "usr_42",
        "futureField": 123,
        "onBehalfOf": { "type": "service", "id": "svc_1", "extra": true },
        "context": { "requestId": "req_1", "futureCtx": "ok" }
    }"#;
    let payload: ActorPayload = serde_json::from_str(raw).expect("unknown keys must be ignored");
    assert_eq!(payload.actor_type, ActorType::User);
    assert_eq!(payload.id, "usr_42");
    assert_eq!(
        payload.on_behalf_of.as_ref().map(|n| n.id.as_str()),
        Some("svc_1")
    );
    assert_eq!(
        payload
            .context
            .as_ref()
            .and_then(|c| c.request_id.as_deref()),
        Some("req_1")
    );
}

#[test]
fn payload_size_limit_enforces_exact_512_and_513_utf8_bytes() {
    // '{"type":"user","id":""}' = 23 bytes; 244 * "é" (488 bytes) + "a" (1 byte) = 512 bytes.
    let mut id_512 = "é".repeat(244);
    id_512.push('a');

    let actor_512 = Actor::new(ActorType::User, id_512.clone());
    let json_512 = validate_actor_payload(&actor_512, None).expect("512 bytes must pass");
    assert_eq!(json_512.len(), MAX_PAYLOAD_BYTES);

    let mut id_513 = id_512;
    id_513.push('b');
    let actor_513 = Actor::new(ActorType::User, id_513);
    let err = validate_actor_payload(&actor_513, None).expect_err("513 bytes must fail");
    assert!(
        matches!(
            err,
            CoreError::PayloadTooLarge {
                size: 513,
                limit: 512
            }
        ),
        "unexpected error: {err:?}"
    );
}

#[test]
fn actor_and_context_reject_nul_characters_across_all_fields() {
    let bad_id = Actor::new(ActorType::User, "usr\0_1");
    assert!(matches!(
        bad_id.validate(),
        Err(CoreError::NullByteInField { field: "actor.id" })
    ));

    let mut bad_tenant = Actor::new(ActorType::User, "usr_1");
    bad_tenant.tenant = Some("org\0acme".to_owned());
    assert!(matches!(
        bad_tenant.validate(),
        Err(CoreError::NullByteInField {
            field: "actor.tenant"
        })
    ));

    let mut bad_obo_id = Actor::new(ActorType::AiAgent, "agent_1");
    bad_obo_id.on_behalf_of = Some(NestedActor::new(ActorType::User, "usr\0_2"));
    assert!(matches!(
        bad_obo_id.validate(),
        Err(CoreError::NullByteInField {
            field: "onBehalfOf.id"
        })
    ));

    let mut bad_obo_tenant_nested = NestedActor::new(ActorType::User, "usr_2");
    bad_obo_tenant_nested.tenant = Some("t\u{0000}1".to_owned());
    let mut bad_obo_tenant = Actor::new(ActorType::AiAgent, "agent_1");
    bad_obo_tenant.on_behalf_of = Some(bad_obo_tenant_nested);
    assert!(matches!(
        bad_obo_tenant.validate(),
        Err(CoreError::NullByteInField {
            field: "onBehalfOf.tenant"
        })
    ));

    let valid_actor = Actor::new(ActorType::User, "usr_1");
    for (ctx, expected_field) in [
        (
            Context {
                request_id: Some("req\0_1".to_owned()),
                ..Context::default()
            },
            "context.requestId",
        ),
        (
            Context {
                source: Some("api\0".to_owned()),
                ..Context::default()
            },
            "context.source",
        ),
        (
            Context {
                ip: Some("127.0.0.1\0".to_owned()),
                ..Context::default()
            },
            "context.ip",
        ),
        (
            Context {
                user_agent: Some("ua\0/1".to_owned()),
                ..Context::default()
            },
            "context.userAgent",
        ),
    ] {
        let err = validate_actor_payload(&valid_actor, Some(&ctx)).expect_err("NUL must fail");
        assert!(
            matches!(err, CoreError::NullByteInField { field } if field == expected_field),
            "expected NullByteInField({expected_field}), got {err:?}"
        );
    }
}

#[test]
fn deserialization_and_op_reject_nul_characters() {
    // Deserialization must also reject NUL characters in keys, known fields, or unknown values.
    assert!(serde_json::from_str::<Actor>(r#"{"type":"user","id":"u\u00001"}"#).is_err());
    assert!(
        serde_json::from_str::<Actor>(r#"{"type":"user","id":"u1","bad\u0000key":1}"#).is_err()
    );
    assert!(
        serde_json::from_str::<Actor>(r#"{"type":"user","id":"u1","extra":"a\u0000b"}"#).is_err()
    );
    assert!(
        serde_json::from_str::<Actor>(
            r#"{"type":"user","id":"u1","context":{"requestId":"r\u00001"}}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<ActorPayload>(
            r#"{"type":"user","id":"u1","extra":{"bad\u0000k":"v"}}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<ActorPayload>(r#"{"type":"user","id":"u1","extra":["a\u0000b"]}"#)
            .is_err()
    );
    assert!(
        serde_json::from_str::<NestedActor>(r#"{"type":"user","id":"u2","extra":"a\u0000b"}"#)
            .is_err()
    );
    assert!(serde_json::from_str::<Context>(r#"{"requestId":"r\u00001"}"#).is_err());
    assert!(serde_json::from_str::<Context>(r#"{"bad\u0000key":"v"}"#).is_err());
    assert!(serde_json::from_str::<Context>(r#"{"extra":"a\u0000b"}"#).is_err());
    assert!(serde_json::from_str::<Context>(r#"{"requestId":"r1","requestId":"r2"}"#).is_err());

    // Application event action must also reject NUL characters.
    assert!(matches!(
        Op::app("invoice\0exported"),
        Err(CoreError::NullByteInField { field: "action" })
    ));
}

#[test]
fn actor_schema_rejects_nul_in_keys_and_nested_values_while_allowing_escaped_backslash() {
    let actor_validator = load_schema("schemas/actor.schema.json");
    for invalid in [
        serde_json::json!({"type": "user", "id": "u\u{0000}1"}),
        serde_json::json!({"type": "user", "id": "u1", "bad\u{0000}key": 1}),
        serde_json::json!({"type": "user", "id": "u1", "extra": "a\u{0000}b"}),
        serde_json::json!({
            "type": "ai_agent",
            "id": "a1",
            "onBehalfOf": {"type": "user", "id": "u2", "extra": "a\u{0000}b"}
        }),
        serde_json::json!({
            "type": "user",
            "id": "u1",
            "context": {"requestId": "r\u{0000}1"}
        }),
        serde_json::json!({
            "type": "user",
            "id": "u1",
            "context": {"extra": ["a\u{0000}b"], "nested": {"k\u{0000}1": "v"}}
        }),
    ] {
        assert!(
            !actor_validator.is_valid(&invalid),
            "actor.schema.json must reject {invalid}"
        );
    }
    assert!(actor_validator.is_valid(&serde_json::json!({
        "type": "user",
        "id": "usuário\\u0000\n🚀",
        "extra": {"empty": "", "list": [1, true, null, "ok"]}
    })));
}

#[test]
fn op_maps_dml_variants_and_app_actions_in_both_directions() {
    for (wire, expected) in [
        ("INSERT", Op::Insert),
        ("UPDATE", Op::Update),
        ("DELETE", Op::Delete),
        ("TRUNCATE", Op::Truncate),
        ("invoice.exported", Op::App("invoice.exported".to_owned())),
    ] {
        let parsed: Op = serde_json::from_str(&format!("\"{wire}\"")).expect("deserialize op");
        assert_eq!(parsed, expected);
        assert_eq!(Op::from_str(wire).expect("from_str"), expected);
        assert_eq!(parsed.as_str(), wire);
        assert_eq!(
            serde_json::to_string(&parsed).expect("serialize op"),
            format!("\"{wire}\"")
        );
    }

    assert!(matches!(
        Op::app("INSERT"),
        Err(CoreError::ReservedAction { .. })
    ));
    assert!(matches!(
        Op::app(" INSERT "),
        Err(CoreError::ReservedAction { .. })
    ));
    assert!(matches!(
        Op::app("delete"),
        Err(CoreError::ReservedAction { .. })
    ));
    assert!(matches!(Op::app("   "), Err(CoreError::EmptyAction)));
    assert!(matches!(Op::from_str("   "), Err(CoreError::EmptyAction)));
    assert!(matches!(
        Op::from_str("insert"),
        Err(CoreError::ReservedAction { .. })
    ));
    assert!(matches!(
        Op::from_str(" UPDATE "),
        Err(CoreError::ReservedAction { .. })
    ));
    assert!(matches!(
        Op::app("a".repeat(65)),
        Err(CoreError::ActionTooLong { len: 65, max: 64 })
    ));
    assert_eq!(
        Op::app("invoice.exported").expect("valid app action"),
        Op::App("invoice.exported".to_owned())
    );
    assert_eq!(
        Op::app("invoice exported").expect("internal space allowed"),
        Op::App("invoice exported".to_owned())
    );
}

#[test]
fn op_rejects_control_characters_whitespace_only_padded_dml_and_edge_whitespace() {
    assert!(matches!(Op::app("\n\t\r"), Err(CoreError::EmptyAction)));
    assert!(matches!(
        Op::app("\u{00A0}\u{3000}"),
        Err(CoreError::EmptyAction)
    ));
    assert!(matches!(
        Op::app("\tINSERT"),
        Err(CoreError::ReservedAction { .. })
    ));
    assert!(matches!(
        Op::app("\u{00A0}delete\n"),
        Err(CoreError::ReservedAction { .. })
    ));
    for control_action in [
        "invoice\nexported",
        "invoice\rexported",
        "invoice\texported",
        "invoice\x0bexported",
        "invoice\x0cexported",
        "invoice\x01exported",
        "invoice\x1fexported",
        "invoice\x7fexported",
        "invoice\u{0085}exported",
        "invoice\u{009B}exported",
    ] {
        assert!(
            matches!(
                Op::app(control_action),
                Err(CoreError::InvalidAction {
                    reason: "must not contain control characters",
                    ..
                })
            ),
            "expected control-char InvalidAction for {control_action:?}"
        );
        assert!(
            Op::from_str(control_action).is_err(),
            "Op::from_str must reject {control_action:?}"
        );
    }
    for padded_action in [
        " invoice.exported",
        "invoice.exported ",
        " invoice.exported ",
        "\u{00A0}invoice.exported",
        "invoice.exported\u{2003}",
        "invoice.exported\u{3000}",
        "\u{2028}invoice.exported",
        "invoice.exported\u{2029}",
    ] {
        assert!(
            matches!(
                Op::app(padded_action),
                Err(CoreError::InvalidAction {
                    reason: "must not have leading or trailing whitespace",
                    ..
                })
            ),
            "expected whitespace InvalidAction for {padded_action:?}"
        );
        assert!(
            Op::from_str(padded_action).is_err(),
            "Op::from_str must reject {padded_action:?}"
        );
    }
}

#[test]
fn op_control_and_whitespace_sets_match_postgres_log_event_across_all_unicode() {
    // Exact character sets used by `auditstream.log_event()` in PostgreSQL.
    const PG_TRIM_WHITESPACE: &[char] = &[
        ' ', '\t', '\n', '\r', '\x0c', '\x0b', '\u{0085}', '\u{00A0}', '\u{1680}', '\u{2000}',
        '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}', '\u{2006}', '\u{2007}',
        '\u{2008}', '\u{2009}', '\u{200A}', '\u{2028}', '\u{2029}', '\u{202F}', '\u{205F}',
        '\u{3000}',
    ];

    for ch in '\u{0000}'..=char::MAX {
        let pg_is_control = matches!(ch, '\u{0000}'..='\u{001F}' | '\u{007F}'..='\u{009F}');
        assert_eq!(
            ch.is_control(),
            pg_is_control,
            "control parity mismatch for U+{:04X}",
            u32::from(ch)
        );
        let pg_is_whitespace = PG_TRIM_WHITESPACE.contains(&ch);
        assert_eq!(
            ch.is_whitespace(),
            pg_is_whitespace,
            "whitespace parity mismatch for U+{:04X}",
            u32::from(ch)
        );
    }
}

/// Actions that `log_event()` of Auditstream 0.1.x accepted (1 to 64 characters, not only spaces,
/// no reserved name after trimming spaces) and the current write rule rejects.
const LEGACY_ACTIONS: [&str; 11] = [
    " user.login",
    "user.login ",
    "user\u{1b}[31m.login",
    "user\u{0085}.login",
    "\u{00A0}user.login",
    "user.login\u{3000}",
    "\t",
    "\n\t\r",
    "insert\t",
    "\tINSERT",
    "INSERT\u{1b}",
];

#[test]
fn stored_legacy_actions_decode_deserialize_and_validate_exactly_as_stored() {
    let validator = load_schema("schemas/event.schema.json");
    let base_raw =
        fs::read_to_string(spec_dir().join("schemas/examples/event/valid/app-event.json"))
            .expect("read app-event.json");
    let base: Value = serde_json::from_str(&base_raw).expect("parse app-event.json");

    for action in LEGACY_ACTIONS {
        assert!(Op::app(action).is_err(), "writes stay strict: {action:?}");
        assert!(
            Op::from_str(action).is_err(),
            "writes stay strict: {action:?}"
        );

        let stored = Op::from_stored(action);
        assert_eq!(stored, Op::App(action.to_owned()));
        assert_eq!(stored.as_str(), action);
        assert!(stored.is_legacy_action(), "{action:?}");

        let wire = serde_json::to_string(&stored).expect("serialize stored op");
        assert_eq!(
            serde_json::from_str::<Op>(&wire).expect("deserialize stored op"),
            stored
        );

        let mut exported = base.clone();
        exported["op"] = serde_json::json!(action);
        assert!(
            validator.is_valid(&exported),
            "event.schema.json must accept the stored op {action:?}"
        );
        let parsed: Event =
            serde_json::from_value(exported).expect("an exported legacy event deserializes");
        assert_eq!(parsed.op, stored);
    }

    for (stored, expected) in [
        ("INSERT", Op::Insert),
        ("UPDATE", Op::Update),
        ("DELETE", Op::Delete),
        ("TRUNCATE", Op::Truncate),
        ("invoice.exported", Op::App("invoice.exported".to_owned())),
        ("invoice exported", Op::App("invoice exported".to_owned())),
    ] {
        let op = Op::from_stored(stored);
        assert_eq!(op, expected);
        assert!(!op.is_legacy_action(), "{stored:?}");
    }

    // The bounds of specification 0.1.x stay: 1 to 64 characters and no NUL.
    for bad_op in [
        String::new(),
        "a".repeat(65),
        "invoice\u{0000}exported".to_owned(),
    ] {
        let mut invalid = base.clone();
        invalid["op"] = serde_json::json!(bad_op);
        assert!(
            !validator.is_valid(&invalid),
            "event.schema.json must reject op={bad_op:?}"
        );
    }
    assert!(serde_json::from_str::<Op>("\"invoice\\u0000exported\"").is_err());
}

#[test]
fn event_preserves_arbitrary_precision_numeric_and_validates_against_event_schema() {
    let validator = load_schema("schemas/event.schema.json");
    let occurred_at = PrimitiveDateTime::new(
        Date::from_calendar_date(2026, Month::November, 24).expect("valid date"),
        Time::from_hms_micro(10, 15, 30, 123_456).expect("valid time"),
    )
    .assume_utc();

    let event = Event {
        event_id: Uuid::parse_str("019ab123-4567-7000-8000-000000000001").expect("valid uuid"),
        occurred_at,
        source: Source::Db,
        schema_name: Some("public".to_owned()),
        table_name: Some("invoice".to_owned()),
        op: Op::Update,
        record_id: Some(raw_json(r#"{"id":101}"#)),
        before: Some(raw_json(
            r#"{"id":101,"total":12345678901234567890.123456789}"#,
        )),
        after: Some(raw_json(
            r#"{"id":101,"total":12345678901234567890.987654321}"#,
        )),
        changed: Some(vec!["total".to_owned()]),
        actor: Some(raw_json(r#"{"type":"user","id":"usr_42"}"#)),
        context: Some(raw_json(r#"{"requestId":"req_1","source":"api"}"#)),
        actor_source: Some(ActorSource::Comment),
        db_user: "app_user".to_owned(),
        schema_version: CURRENT_SCHEMA_VERSION,
    };

    let serialized = serde_json::to_string(&event).expect("serialize event");
    assert!(
        serialized.contains("12345678901234567890.123456789"),
        "arbitrary-precision number in before was altered: {serialized}"
    );
    assert!(
        serialized.contains("2026-11-24T10:15:30.123456Z"),
        "occurred_at must use UTC microsecond RFC 3339 format: {serialized}"
    );

    let value: Value = serde_json::from_str(&serialized).expect("parse serialized event");
    assert!(
        validator.is_valid(&value),
        "serialized Event failed event.schema.json"
    );

    // Closed actor.type enum parity in event.schema.json (top-level and nested onBehalfOf).
    let mut bad_actor = value.clone();
    bad_actor["actor"] = serde_json::json!({"type": "bot", "id": "b_1"});
    assert!(
        !validator.is_valid(&bad_actor),
        "event.schema.json must reject unknown actor.type"
    );
    let mut bad_obo = value.clone();
    bad_obo["actor"] = serde_json::json!({
        "type": "ai_agent",
        "id": "a_1",
        "onBehalfOf": {"type": "bot", "id": "b_1"}
    });
    assert!(
        !validator.is_valid(&bad_obo),
        "event.schema.json must reject unknown actor.onBehalfOf.type"
    );
    assert_event_schema_rejects_nul(&validator, &value);
    assert!(serde_json::from_str::<Op>("\"invoice\\u0000exported\"").is_err());
    let mut bad_op_event = value.clone();
    bad_op_event["op"] = serde_json::json!("invoice\u{0000}exported");
    assert!(serde_json::from_value::<Event>(bad_op_event).is_err());

    let round_tripped: Event = serde_json::from_str(&serialized).expect("deserialize event");
    assert_eq!(round_tripped, event);
    assert!(
        round_tripped
            .before
            .as_ref()
            .expect("before present")
            .get()
            .contains("12345678901234567890.123456789")
    );
}

fn assert_event_schema_rejects_nul(validator: &jsonschema::Validator, base_event: &Value) {
    for (field, payload) in [
        ("op", serde_json::json!("invoice\u{0000}exported")),
        ("schema_name", serde_json::json!("pub\u{0000}lic")),
        ("table_name", serde_json::json!("inv\u{0000}oice")),
        ("changed", serde_json::json!(["to\u{0000}tal"])),
        ("db_user", serde_json::json!("app\u{0000}user")),
        ("record_id", serde_json::json!({"id": "1\u{0000}2"})),
        ("before", serde_json::json!({"k\u{0000}1": 1})),
        ("after", serde_json::json!({"nested": ["a\u{0000}b"]})),
        (
            "actor",
            serde_json::json!({"type": "user", "id": "u\u{0000}1"}),
        ),
        (
            "actor",
            serde_json::json!({"type": "user", "id": "u1", "bad\u{0000}k": 1}),
        ),
        (
            "actor",
            serde_json::json!({"type": "user", "id": "u1", "extra": "a\u{0000}b"}),
        ),
        ("context", serde_json::json!({"requestId": "r\u{0000}1"})),
        ("context", serde_json::json!({"extra": ["a\u{0000}b"]})),
    ] {
        let mut bad_nul = base_event.clone();
        bad_nul[field] = payload;
        assert!(
            !validator.is_valid(&bad_nul),
            "event.schema.json must reject NUL in {field}: {bad_nul}"
        );
    }
}

#[test]
fn unknown_fields_with_wide_integers_and_arbitrary_precision_round_trip_through_from_value() {
    let raw = r#"{
        "type": "user",
        "id": "u1",
        "u64_val": 42,
        "i64_val": -42,
        "neg_zero": -0,
        "float_val": 1.5,
        "u128_val": 18446744073709551616,
        "i128_val": -9223372036854775809,
        "huge_dec": 123456789012345678901234567890.123456789,
        "bool_val": true,
        "null_val": null,
        "arr_val": [18446744073709551616, -9223372036854775809, "ok", null],
        "obj_val": {"nested_u128": 18446744073709551616},
        "context": {
            "requestId": "r1",
            "big_u128": 18446744073709551616,
            "big_i128": -9223372036854775809
        }
    }"#;

    let from_str_actor: Actor = serde_json::from_str(raw).expect("from_str Actor");
    assert_eq!(from_str_actor.id, "u1");

    let value: Value = serde_json::from_str(raw).expect("parse Value");
    let from_val_actor: Actor = serde_json::from_value(value.clone()).expect("from_value Actor");
    assert_eq!(from_val_actor, from_str_actor);

    let from_val_payload: ActorPayload =
        serde_json::from_value(value.clone()).expect("from_value ActorPayload");
    assert_eq!(from_val_payload.id, "u1");
    assert_eq!(
        from_val_payload
            .context
            .as_ref()
            .and_then(|c| c.request_id.as_deref()),
        Some("r1")
    );

    let from_val_ctx: Context =
        serde_json::from_value(value["context"].clone()).expect("from_value Context");
    assert_eq!(from_val_ctx.request_id.as_deref(), Some("r1"));

    // Verify DecodedActor::into_actor() via transport::decode with u128 unknown field.
    let decoded = auditstream_core::transport::decode(
        "UPDATE t SET x=1 /*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidTEiLCJzZXEiOjE4NDQ2NzQ0MDczNzA5NTUxNjE2fQ'*/",
    );
    let actor = decoded
        .into_actor()
        .expect("DecodedActor::into_actor must handle u128 unknown fields")
        .expect("valid actor");
    assert_eq!(actor.id, "u1");
}

#[test]
fn cursor_orders_by_xact_id_then_id_and_batch_holds_cursor() {
    let c1 = Cursor::new(100, 50);
    let c2 = Cursor::new(100, 51);
    let c3 = Cursor::new(101, 1);

    assert!(c1 < c2);
    assert!(c2 < c3);
    assert!(c1 < c3);

    let empty = Batch::new(vec![], None);
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.cursor, None);
}

fn assert_invalid_actor_examples(actor_validator: &jsonschema::Validator) {
    let actor_invalid_dir = spec_dir().join("schemas/examples/actor/invalid");
    let mut actor_invalid_count = 0usize;
    for entry in fs::read_dir(&actor_invalid_dir).expect("read actor/invalid") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let raw = fs::read_to_string(&path).expect("read invalid actor example");
        let ok = serde_json::from_str::<ActorPayload>(&raw)
            .ok()
            .and_then(|p| p.validate().ok())
            .is_some();
        assert!(
            !ok,
            "invalid actor example {} unexpectedly passed",
            path.display()
        );
        if let Ok(val) = serde_json::from_str::<Value>(&raw)
            && !path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains("oversized"))
        {
            assert!(
                !actor_validator.is_valid(&val),
                "invalid actor example {} unexpectedly passed actor.schema.json",
                path.display()
            );
        }
        actor_invalid_count += 1;
    }
    assert!(actor_invalid_count >= 7);
}

#[test]
fn deserializes_every_spec_example_and_validates_schemas_on_disk() {
    let actor_validator = load_schema("schemas/actor.schema.json");
    let event_validator = load_schema("schemas/event.schema.json");

    // Inline example from spec/actor.md.
    let handbook_example = r#"{
        "type": "ai_agent",
        "id": "billing-agent",
        "onBehalfOf": { "type": "user", "id": "usr_42" },
        "tenant": "org_acme"
    }"#;
    let parsed_handbook: ActorPayload =
        serde_json::from_str(handbook_example).expect("deserialize spec/actor.md example");
    let reserialized = parsed_handbook.validate().expect("validate example");
    let val: Value = serde_json::from_str(&reserialized).expect("parse json");
    assert!(actor_validator.is_valid(&val));

    // Every valid actor example on disk.
    let actor_valid_dir = spec_dir().join("schemas/examples/actor/valid");
    let mut actor_valid_count = 0usize;
    for entry in fs::read_dir(&actor_valid_dir).expect("read actor/valid") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let raw = fs::read_to_string(&path).expect("read actor example");
        let parsed: ActorPayload = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("failed to deserialize {}: {e}", path.display()));
        let canonical = parsed
            .validate()
            .unwrap_or_else(|e| panic!("failed to validate {}: {e}", path.display()));
        let v: Value = serde_json::from_str(&canonical).expect("parse canonical");
        assert!(
            actor_validator.is_valid(&v),
            "reserialized {} failed actor.schema.json",
            path.display()
        );
        actor_valid_count += 1;
    }
    assert!(actor_valid_count >= 7);

    // Every invalid actor example on disk must fail deserialization, validation, and actor.schema.json.
    assert_invalid_actor_examples(&actor_validator);

    // Every valid event example on disk.
    let event_valid_dir = spec_dir().join("schemas/examples/event/valid");
    let mut event_valid_count = 0usize;
    for entry in fs::read_dir(&event_valid_dir).expect("read event/valid") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let raw = fs::read_to_string(&path).expect("read event example");
        let event: Event = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("failed to deserialize {}: {e}", path.display()));
        let encoded = serde_json::to_string(&event).expect("serialize event");
        let v: Value = serde_json::from_str(&encoded).expect("parse event json");
        assert!(
            event_validator.is_valid(&v),
            "reserialized {} failed event.schema.json",
            path.display()
        );
        let round_tripped: Event = serde_json::from_str(&encoded).expect("round-trip event");
        assert_eq!(round_tripped, event);
        event_valid_count += 1;
    }
    assert_eq!(event_valid_count, 4);

    // Every invalid event example on disk must fail deserialization.
    let event_invalid_dir = spec_dir().join("schemas/examples/event/invalid");
    let mut event_invalid_count = 0usize;
    for entry in fs::read_dir(&event_invalid_dir).expect("read event/invalid") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let raw = fs::read_to_string(&path).expect("read invalid event example");
        assert!(
            serde_json::from_str::<Event>(&raw).is_err(),
            "invalid event example {} unexpectedly deserialized",
            path.display()
        );
        event_invalid_count += 1;
    }
    assert_eq!(event_invalid_count, 2);
}

fn arb_actor_type() -> impl Strategy<Value = ActorType> {
    prop_oneof![
        Just(ActorType::User),
        Just(ActorType::ApiKey),
        Just(ActorType::AiAgent),
        Just(ActorType::Service),
        Just(ActorType::System),
    ]
}

fn arb_non_empty_string() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9_.:-]{1,24}"
}

fn arb_nested_actor() -> impl Strategy<Value = NestedActor> {
    (
        arb_actor_type(),
        arb_non_empty_string(),
        proptest::option::of(arb_non_empty_string()),
    )
        .prop_map(|(actor_type, id, tenant)| NestedActor {
            actor_type,
            id,
            tenant,
        })
}

fn arb_actor() -> impl Strategy<Value = Actor> {
    (
        arb_actor_type(),
        arb_non_empty_string(),
        proptest::option::of(arb_nested_actor()),
        proptest::option::of(arb_non_empty_string()),
    )
        .prop_map(|(actor_type, id, on_behalf_of, tenant)| Actor {
            actor_type,
            id,
            on_behalf_of,
            tenant,
        })
}

fn arb_context() -> impl Strategy<Value = Context> {
    (
        proptest::option::of(arb_non_empty_string()),
        proptest::option::of(arb_non_empty_string()),
        proptest::option::of(arb_non_empty_string()),
        proptest::option::of(arb_non_empty_string()),
    )
        .prop_map(|(request_id, source, ip, user_agent)| Context {
            request_id,
            source,
            ip,
            user_agent,
        })
}

fn arb_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        Just(Op::Insert),
        Just(Op::Update),
        Just(Op::Delete),
        Just(Op::Truncate),
        "[a-z]{2,12}\\.[a-z]{2,12}".prop_map(Op::App),
    ]
}

fn arb_source() -> impl Strategy<Value = Source> {
    prop_oneof![Just(Source::Db), Just(Source::App)]
}

fn arb_actor_source() -> impl Strategy<Value = ActorSource> {
    prop_oneof![
        Just(ActorSource::SetConfig),
        Just(ActorSource::Comment),
        Just(ActorSource::Jwt),
        Just(ActorSource::Invalid),
    ]
}

fn arb_timestamp() -> impl Strategy<Value = OffsetDateTime> {
    (0_i64..=2_500_000_000_i64, 0_u32..=999_999_u32).prop_map(|(secs, micros)| {
        OffsetDateTime::from_unix_timestamp_nanos(
            i128::from(secs) * 1_000_000_000 + i128::from(micros) * 1_000,
        )
        .expect("valid timestamp")
    })
}

fn arb_raw_obj() -> impl Strategy<Value = RawJson> {
    (arb_non_empty_string(), -10_000_i64..=10_000_i64)
        .prop_map(|(k, v)| raw_json(&format!(r#"{{"{k}":{v}}}"#)))
}

fn arb_event() -> impl Strategy<Value = Event> {
    (
        (
            any::<u128>(),
            arb_timestamp(),
            arb_source(),
            proptest::option::of(arb_non_empty_string()),
            proptest::option::of(arb_non_empty_string()),
            arb_op(),
            proptest::option::of(arb_raw_obj()),
            proptest::option::of(arb_raw_obj()),
        ),
        (
            proptest::option::of(arb_raw_obj()),
            proptest::option::of(proptest::collection::vec(arb_non_empty_string(), 0..4)),
            proptest::option::of(arb_raw_obj()),
            proptest::option::of(arb_raw_obj()),
            proptest::option::of(arb_actor_source()),
            arb_non_empty_string(),
            1_u16..=10_u16,
        ),
    )
        .prop_map(
            |(
                (event_id, occurred_at, source, schema_name, table_name, op, record_id, before),
                (after, changed, actor, context, actor_source, db_user, schema_version),
            )| Event {
                event_id: Uuid::from_u128(event_id),
                occurred_at,
                source,
                schema_name,
                table_name,
                op,
                record_id,
                before,
                after,
                changed,
                actor,
                context,
                actor_source,
                db_user,
                schema_version,
            },
        )
}

fn arb_cursor() -> impl Strategy<Value = Cursor> {
    (any::<u64>(), any::<i64>()).prop_map(|(xact_id, id)| Cursor::new(xact_id, id))
}

proptest! {
    #[test]
    fn round_trips_actor(actor in arb_actor()) {
        let json = serde_json::to_string(&actor).expect("serialize actor");
        let parsed: Actor = serde_json::from_str(&json).expect("deserialize actor");
        prop_assert_eq!(parsed, actor);
    }

    #[test]
    fn round_trips_context(context in arb_context()) {
        let json = serde_json::to_string(&context).expect("serialize context");
        let parsed: Context = serde_json::from_str(&json).expect("deserialize context");
        prop_assert_eq!(parsed, context);
    }

    #[test]
    fn round_trips_event(event in arb_event()) {
        let json = serde_json::to_string(&event).expect("serialize event");
        let parsed: Event = serde_json::from_str(&json).expect("deserialize event");
        prop_assert_eq!(parsed, event);
    }

    #[test]
    fn write_json_matches_serde_json(event in arb_event()) {
        let mut written = Vec::new();
        event.write_json(&mut written).expect("write event");
        let serialized = serde_json::to_vec(&event).expect("serialize event");
        prop_assert_eq!(String::from_utf8(written), String::from_utf8(serialized));
    }

    #[test]
    fn round_trips_cursor(cursor in arb_cursor()) {
        let json = serde_json::to_string(&cursor).expect("serialize cursor");
        let parsed: Cursor = serde_json::from_str(&json).expect("deserialize cursor");
        prop_assert_eq!(parsed, cursor);
    }
}

/// `serde_json` gives `$serde_json::private::RawValue` and `$serde_json::private::Number` a meaning
/// of their own, but a stored row may use them as ordinary keys (GHSA-57h7-mmc4-6h35).
#[test]
fn write_json_keeps_keys_that_serde_json_reserves() {
    let reserved = r#"{"$serde_json::private::RawValue":"[1]"}"#;
    let number = r#"{"$serde_json::private::Number":"1"}"#;
    let event = Event {
        event_id: Uuid::from_u128(7),
        occurred_at: OffsetDateTime::UNIX_EPOCH,
        source: Source::Db,
        schema_name: Some("public".to_owned()),
        table_name: Some("doc".to_owned()),
        op: Op::Update,
        record_id: Some(raw_json(r#"{"id":1}"#)),
        before: Some(raw_json(number)),
        after: Some(raw_json(reserved)),
        changed: Some(vec!["$serde_json::private::RawValue".to_owned()]),
        actor: Some(raw_json(&format!(
            r#"{{"type":"user","id":"u_1","x":{reserved}}}"#
        ))),
        context: Some(raw_json(reserved)),
        actor_source: Some(ActorSource::Comment),
        db_user: "app_user".to_owned(),
        schema_version: CURRENT_SCHEMA_VERSION,
    };

    assert!(serde_json::to_vec(&event).is_err());
    let mut written = Vec::new();
    event.write_json(&mut written).expect("write event");
    let line = String::from_utf8(written).expect("UTF-8");
    assert_eq!(
        line,
        format!(
            concat!(
                r#"{{"event_id":"00000000-0000-0000-0000-000000000007","#,
                r#""occurred_at":"1970-01-01T00:00:00.000000Z","source":"db","#,
                r#""schema_name":"public","table_name":"doc","op":"UPDATE","#,
                r#""record_id":{{"id":1}},"before":{number},"after":{reserved},"#,
                r#""changed":["$serde_json::private::RawValue"],"#,
                r#""actor":{{"type":"user","id":"u_1","x":{reserved}}},"context":{reserved},"#,
                r#""actor_source":"comment","db_user":"app_user","schema_version":1}}"#
            ),
            number = number,
            reserved = reserved,
        )
    );
}
