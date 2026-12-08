//! The CLI's terminal sanitizer on any text.
//!
//! The output has no control character, no bidirectional override or isolate, and no line or
//! paragraph separator; it is never longer than the input; sanitizing it again changes nothing;
//! and text without any of those characters comes back unchanged.

#![no_main]

#[path = "../../crates/auditstream/src/commands/sanitize.rs"]
mod sanitize;

use libfuzzer_sys::fuzz_target;
use sanitize::sanitize_terminal;

const fn is_unsafe(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}')
}

fuzz_target!(|raw: &str| {
    let out = sanitize_terminal(raw);
    assert!(!out.chars().any(is_unsafe), "{raw:?} -> {out:?}");
    assert!(out.len() <= raw.len(), "{raw:?} -> {out:?}");
    assert_eq!(sanitize_terminal(&out), out, "{raw:?}");
    if !raw.chars().any(is_unsafe) {
        assert_eq!(out, raw);
    }
});
