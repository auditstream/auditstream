//! Terminal sanitizer for untrusted text that the CLI prints.
//!
//! It uses nothing else from the crate, so that the fuzz target `sanitize_terminal` (`fuzz/`) can
//! include this file as is.

const fn is_bidi_control(ch: char) -> bool {
    matches!(ch, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

const fn is_unicode_line_separator(ch: char) -> bool {
    matches!(ch, '\u{2028}' | '\u{2029}')
}

fn skip_csi_body(chars: &mut std::str::Chars<'_>) {
    while matches!(chars.as_str().chars().next(), Some('\x30'..='\x3F')) {
        let _ = chars.next();
    }
    while matches!(chars.as_str().chars().next(), Some('\x20'..='\x2F')) {
        let _ = chars.next();
    }
    if matches!(chars.as_str().chars().next(), Some('\x40'..='\x7E')) {
        let _ = chars.next();
    }
}

fn skip_string_sequence(chars: &mut std::str::Chars<'_>) {
    while let Some(c) = chars.as_str().chars().next() {
        match c {
            '\x07' | '\u{009C}' => {
                let _ = chars.next();
                break;
            }
            '\x1b' => {
                if chars.as_str().starts_with("\x1b\\") {
                    let _ = chars.next();
                    let _ = chars.next();
                }
                break;
            }
            _ => {
                let _ = chars.next();
            }
        }
    }
}

fn skip_esc_sequence(chars: &mut std::str::Chars<'_>) {
    let Some(next) = chars.as_str().chars().next() else {
        return;
    };
    match next {
        '[' => {
            let _ = chars.next();
            skip_csi_body(chars);
        }
        ']' | 'P' | 'X' | '^' | '_' => {
            let _ = chars.next();
            skip_string_sequence(chars);
        }
        '\x20'..='\x2F' => {
            while matches!(chars.as_str().chars().next(), Some('\x20'..='\x2F')) {
                let _ = chars.next();
            }
            if matches!(chars.as_str().chars().next(), Some('\x30'..='\x7E')) {
                let _ = chars.next();
            }
        }
        '\x30'..='\x7E' => {
            let _ = chars.next();
        }
        _ => {}
    }
}

/// Neutralizes untrusted text for safe terminal rendering.
///
/// Strips ANSI CSI/OSC/DCS/SOS/PM/APC/ESC escape sequences (both 7-bit and 8-bit C1 forms),
/// strips all other C0/C1 control characters and Unicode bidirectional override/isolate controls
/// (`U+202A..=U+202E`, `U+2066..=U+2069`), and maps `\n`, `\r`, `\t`, and Unicode line/paragraph
/// separators (`U+2028`, `U+2029`) to spaces.
pub(crate) fn sanitize_terminal(raw: &str) -> String {
    if !raw
        .chars()
        .any(|ch| ch.is_control() || is_bidi_control(ch) || is_unicode_line_separator(ch))
    {
        return raw.to_owned();
    }

    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();

    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => skip_esc_sequence(&mut chars),
            '\u{009B}' => skip_csi_body(&mut chars),
            '\u{0090}' | '\u{0098}' | '\u{009D}' | '\u{009E}' | '\u{009F}' => {
                skip_string_sequence(&mut chars);
            }
            '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => out.push(' '),
            other if other.is_control() || is_bidi_control(other) => {}
            other => out.push(other),
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::sanitize_terminal;

    #[test]
    fn sanitize_terminal_strips_escapes_controls_and_bidi_while_preserving_safe_text() {
        assert_eq!(
            sanitize_terminal("plain José — €10.50 ✓"),
            "plain José — €10.50 ✓"
        );
        assert_eq!(sanitize_terminal("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(sanitize_terminal("\x1b[2J\x1b[Hhello"), "hello");
        assert_eq!(sanitize_terminal("\u{009B}31mcsi8\u{009B}0m"), "csi8");
        assert_eq!(sanitize_terminal("\x1b]52;c;YWJj\x07safe"), "safe");
        assert_eq!(
            sanitize_terminal("\x1b]8;;https://evil.example\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
        assert_eq!(sanitize_terminal("\u{009D}0;title\u{009C}ok"), "ok");
        assert_eq!(sanitize_terminal("prefix\x1b]52;c;unterminated"), "prefix");
        assert_eq!(sanitize_terminal("\x1bP1$r\x1b\\dcs"), "dcs");
        assert_eq!(sanitize_terminal("\x1bcreset\x1b(Bdone\x1b"), "resetdone");
        assert_eq!(sanitize_terminal("a\rb\nc\td"), "a b c d");
        assert_eq!(sanitize_terminal("a\u{2028}b\u{2029}c"), "a b c");
        assert_eq!(sanitize_terminal("ok\x08\x07\x00\x7f\u{0085}!"), "ok!");
        assert_eq!(
            sanitize_terminal(
                "user\u{202A}\u{202B}\u{202C}\u{202D}\u{202E}name\u{2066}\u{2067}\u{2068}\u{2069}"
            ),
            "username"
        );
        // Deeply repeated unterminated OSC sequences must not overflow the stack.
        let nested = format!("{}tail", "\x1b]".repeat(20_000));
        assert_eq!(sanitize_terminal(&nested), "");
    }
}
