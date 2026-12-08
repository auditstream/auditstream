//! An actor and its context deserialized from any JSON text, encoded in the SQL comment and
//! decoded again.
//!
//! When the payload deserializes and encodes, the tagged statement decodes to the same actor and
//! context, and encoding them again gives the same text: the encoding is canonical.

#![no_main]

use auditstream_core::{ActorPayload, DecodedActor, decode, encode_with_context, tag_with_context};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &str| {
    let Ok(payload) = serde_json::from_str::<ActorPayload>(text) else {
        return;
    };
    let (actor, context) = payload.into_parts();
    let Ok(encoded) = encode_with_context(&actor, context.as_ref()) else {
        return;
    };
    let sql = tag_with_context("SELECT 1", &actor, context.as_ref())
        .expect("encodes like encode_with_context");
    assert!(sql.contains(&encoded), "{sql}");

    let decoded = decode(&sql);
    let DecodedActor::Valid {
        context: decoded_context,
        ..
    } = &decoded
    else {
        panic!("{sql} decodes to {decoded:?}");
    };
    let expected_context = context
        .as_ref()
        .map(|c| serde_json::to_value(c).expect("serialize"));
    assert_eq!(decoded_context, &expected_context, "{sql}");
    let decoded_actor = decoded
        .into_actor()
        .expect("a decoded actor deserializes")
        .expect("valid");
    assert_eq!(decoded_actor, actor, "{sql}");

    let again = encode_with_context(&decoded_actor, context.as_ref()).expect("encodes again");
    assert_eq!(again, encoded);
});
