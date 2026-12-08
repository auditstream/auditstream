//! `transport::decode` on any SQL text: it returns `Absent`, `Invalid` or `Valid` and never panics,
//! and a valid actor converts to an `Actor` or fails with an error.

#![no_main]

use auditstream_core::{DecodedActor, decode};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|sql: &str| {
    let decoded = decode(sql);
    if matches!(decoded, DecodedActor::Valid { .. }) {
        let _ = decoded.into_actor();
    }
});
