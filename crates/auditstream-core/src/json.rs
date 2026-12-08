//! JSON read from PostgreSQL, kept as the exact text the database returned.
//!
//! `serde_json` reserves two object keys for its own use, `$serde_json::private::RawValue` and
//! `$serde_json::private::Number`. `RawValue::from_string` rejects an object whose first key is the
//! first of them (`serde_json` 1.0.157 and later), and parsing into `serde_json::Value` turns an
//! object with either key into another value. An audited row may hold any key, so stored JSON
//! never goes through those paths: [`RawJson`] checks the text with its own scanner and keeps it
//! verbatim, and [`to_value`] builds a `serde_json::Value` in which every key is just a key.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer, ser};
use serde_json::value::RawValue;
use serde_json::{Map, Number, Value};

/// Nesting limit of [`to_value`]: like `serde_json` when it parses a `Value`, it gives up on the
/// 128th nested array or object.
pub const MAX_VALUE_DEPTH: usize = 128;

/// One well-formed JSON value, kept as text without surrounding whitespace.
///
/// [`RawJson::from_string`] accepts every JSON value, whatever its keys and however deep it is
/// nested, and never recurses, so a crafted value cannot exhaust the stack.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RawJson(Box<str>);

impl RawJson {
    /// Checks that `text` is one well-formed JSON value and keeps it without the whitespace
    /// around it.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidJson`] when `text` is not exactly one JSON value.
    ///
    /// # Examples
    ///
    /// ```
    /// use auditstream_core::RawJson;
    ///
    /// let raw = RawJson::from_string(r#" {"$serde_json::private::RawValue":"1"} "#.to_owned()).unwrap();
    /// assert_eq!(raw.get(), r#"{"$serde_json::private::RawValue":"1"}"#);
    /// assert!(RawJson::from_string("[1,]".to_owned()).is_err());
    /// ```
    pub fn from_string(text: String) -> Result<Self, InvalidJson> {
        let (start, end) = validate(&text)?;
        if start == 0 && end == text.len() {
            Ok(Self(text.into_boxed_str()))
        } else {
            Ok(Self(text[start..end].into()))
        }
    }

    /// Returns the JSON text.
    pub fn get(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RawJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RawJson")
            .field(&format_args!("{}", self.0))
            .finish()
    }
}

impl fmt::Display for RawJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Writes the text verbatim through `serde_json`'s `RawValue`.
///
/// `serde_json` refuses some well-formed values here (see the module documentation), and then this
/// returns an error. [`crate::Event::write_json`] writes every value.
impl Serialize for RawJson {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let raw = RawValue::from_string(self.0.to_string()).map_err(|err| {
            ser::Error::custom(format!(
                "serde_json cannot write this JSON value verbatim ({err}); use Event::write_json"
            ))
        })?;
        raw.serialize(serializer)
    }
}

/// Reads one JSON value through `serde_json`'s `RawValue`, which refuses the same values.
impl<'de> Deserialize<'de> for RawJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        Ok(Self(raw.get().into()))
    }
}

/// Text that is not exactly one well-formed JSON value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidJson {
    offset: usize,
    reason: &'static str,
}

impl InvalidJson {
    /// Byte offset in the text where the problem was found.
    pub fn offset(&self) -> usize {
        self.offset
    }
}

impl fmt::Display for InvalidJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid JSON at byte {}: {}", self.offset, self.reason)
    }
}

impl std::error::Error for InvalidJson {}

fn invalid(offset: usize, reason: &'static str) -> InvalidJson {
    InvalidJson { offset, reason }
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while matches!(bytes.get(i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        i += 1;
    }
    i
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Expect {
    Value,
    ValueOrEnd,
    Key,
    KeyOrEnd,
    CommaOrEnd,
    Done,
}

/// Checks one JSON value with an explicit stack; returns where it starts and ends.
fn validate(text: &str) -> Result<(usize, usize), InvalidJson> {
    let bytes = text.as_bytes();
    let mut open: Vec<u8> = Vec::new();
    let mut expect = Expect::Value;
    let mut i = skip_ws(bytes, 0);
    let start = i;
    loop {
        if expect != Expect::Done {
            i = skip_ws(bytes, i);
        }
        match expect {
            Expect::Value | Expect::ValueOrEnd => {
                if expect == Expect::ValueOrEnd && bytes.get(i) == Some(&b']') {
                    open.pop();
                    i += 1;
                } else {
                    match bytes.get(i) {
                        Some(b'{') => {
                            open.push(b'{');
                            i += 1;
                            expect = Expect::KeyOrEnd;
                            continue;
                        }
                        Some(b'[') => {
                            open.push(b'[');
                            i += 1;
                            expect = Expect::ValueOrEnd;
                            continue;
                        }
                        Some(b'"') => i = scan_string(bytes, i)?,
                        Some(b't') => i = scan_literal(bytes, i, b"true")?,
                        Some(b'f') => i = scan_literal(bytes, i, b"false")?,
                        Some(b'n') => i = scan_literal(bytes, i, b"null")?,
                        Some(b'-' | b'0'..=b'9') => i = scan_number(bytes, i)?,
                        Some(_) => return Err(invalid(i, "expected a value")),
                        None => return Err(invalid(i, "unexpected end, expected a value")),
                    }
                }
            }
            Expect::Key | Expect::KeyOrEnd => {
                if expect == Expect::KeyOrEnd && bytes.get(i) == Some(&b'}') {
                    open.pop();
                    i += 1;
                } else {
                    if bytes.get(i) != Some(&b'"') {
                        return Err(invalid(i, "expected an object key"));
                    }
                    i = skip_ws(bytes, scan_string(bytes, i)?);
                    if bytes.get(i) != Some(&b':') {
                        return Err(invalid(i, "expected ':' after an object key"));
                    }
                    i += 1;
                    expect = Expect::Value;
                    continue;
                }
            }
            Expect::CommaOrEnd => match (bytes.get(i), open.last()) {
                (Some(b','), Some(b'{')) => {
                    i += 1;
                    expect = Expect::Key;
                    continue;
                }
                (Some(b','), Some(_)) => {
                    i += 1;
                    expect = Expect::Value;
                    continue;
                }
                (Some(b'}'), Some(b'{')) | (Some(b']'), Some(b'[')) => {
                    open.pop();
                    i += 1;
                }
                _ => return Err(invalid(i, "expected ',' or the end of an array or object")),
            },
            Expect::Done => {
                let end = i;
                return if skip_ws(bytes, i) == bytes.len() {
                    Ok((start, end))
                } else {
                    Err(invalid(i, "trailing characters after the value"))
                };
            }
        }
        expect = if open.is_empty() {
            Expect::Done
        } else {
            Expect::CommaOrEnd
        };
    }
}

fn scan_literal(bytes: &[u8], i: usize, literal: &[u8]) -> Result<usize, InvalidJson> {
    if bytes.get(i..i + literal.len()) == Some(literal) {
        Ok(i + literal.len())
    } else {
        Err(invalid(i, "invalid literal"))
    }
}

fn scan_digits(bytes: &[u8], mut i: usize) -> usize {
    while matches!(bytes.get(i), Some(b'0'..=b'9')) {
        i += 1;
    }
    i
}

fn scan_number(bytes: &[u8], mut i: usize) -> Result<usize, InvalidJson> {
    let start = i;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    match bytes.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => i = scan_digits(bytes, i + 1),
        _ => return Err(invalid(start, "invalid number")),
    }
    if bytes.get(i) == Some(&b'.') {
        let digits = scan_digits(bytes, i + 1);
        if digits == i + 1 {
            return Err(invalid(start, "invalid number"));
        }
        i = digits;
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let digits = scan_digits(bytes, i);
        if digits == i {
            return Err(invalid(start, "invalid number"));
        }
        i = digits;
    }
    Ok(i)
}

/// Skips a string that starts at `i` (on its opening quote); returns the index after it.
fn scan_string(bytes: &[u8], mut i: usize) -> Result<usize, InvalidJson> {
    let start = i;
    i += 1;
    loop {
        match bytes.get(i) {
            Some(b'"') => return Ok(i + 1),
            Some(b'\\') => match bytes.get(i + 1) {
                Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => i += 2,
                Some(b'u') => {
                    let hex = bytes.get(i + 2..i + 6).unwrap_or_default();
                    if hex.len() != 4 || !hex.iter().all(u8::is_ascii_hexdigit) {
                        return Err(invalid(i, "invalid \\u escape"));
                    }
                    i += 6;
                }
                _ => return Err(invalid(i, "invalid escape")),
            },
            Some(0x00..=0x1f) => return Err(invalid(i, "control character in a string")),
            Some(_) => i += 1,
            None => return Err(invalid(start, "unterminated string")),
        }
    }
}

/// Parses `text` into a `serde_json::Value` in which every object key is an ordinary key.
///
/// `serde_json`'s own parser gives the reserved keys a meaning: on it,
/// `{"$serde_json::private::Number":"1"}` becomes the number `1`. This parser does not. Numbers
/// keep their text, as `serde_json`'s `arbitrary_precision` keeps it, and a key that appears twice
/// keeps its last value, as in `serde_json`. Returns `None` when `text` is not one JSON value, holds
/// an escape that is not a Unicode scalar value, or nests [`MAX_VALUE_DEPTH`] arrays or objects.
///
/// # Examples
///
/// ```
/// use auditstream_core::json::to_value;
///
/// let value = to_value(r#"{"$serde_json::private::Number":"1"}"#).unwrap();
/// assert_eq!(value["$serde_json::private::Number"], "1");
/// assert!(to_value(&"[".repeat(200)).is_none());
/// ```
pub fn to_value(text: &str) -> Option<Value> {
    let mut parser = Parser {
        text,
        bytes: text.as_bytes(),
        i: 0,
    };
    let value = parser.value(MAX_VALUE_DEPTH)?;
    parser.skip_ws();
    (parser.i == parser.bytes.len()).then_some(value)
}

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn skip_ws(&mut self) {
        self.i = skip_ws(self.bytes, self.i);
    }

    fn eat(&mut self, byte: u8) -> Option<()> {
        self.skip_ws();
        (self.bytes.get(self.i) == Some(&byte)).then(|| self.i += 1)
    }

    fn value(&mut self, remaining_depth: usize) -> Option<Value> {
        self.skip_ws();
        match self.bytes.get(self.i)? {
            b'{' => {
                let remaining = remaining_depth.checked_sub(1).filter(|d| *d > 0)?;
                self.i += 1;
                let mut map = Map::new();
                if self.eat(b'}').is_some() {
                    return Some(Value::Object(map));
                }
                loop {
                    self.skip_ws();
                    let key = self.string()?;
                    self.eat(b':')?;
                    let value = self.value(remaining)?;
                    map.insert(key, value);
                    if self.eat(b',').is_none() {
                        self.eat(b'}')?;
                        return Some(Value::Object(map));
                    }
                }
            }
            b'[' => {
                let remaining = remaining_depth.checked_sub(1).filter(|d| *d > 0)?;
                self.i += 1;
                let mut items = Vec::new();
                if self.eat(b']').is_some() {
                    return Some(Value::Array(items));
                }
                loop {
                    items.push(self.value(remaining)?);
                    if self.eat(b',').is_none() {
                        self.eat(b']')?;
                        return Some(Value::Array(items));
                    }
                }
            }
            b'"' => self.string().map(Value::String),
            b't' => self.literal("true", Value::Bool(true)),
            b'f' => self.literal("false", Value::Bool(false)),
            b'n' => self.literal("null", Value::Null),
            b'-' | b'0'..=b'9' => {
                let end = scan_number(self.bytes, self.i).ok()?;
                let number = Number::from_str(&self.text[self.i..end]).ok()?;
                self.i = end;
                Some(Value::Number(number))
            }
            _ => None,
        }
    }

    fn literal(&mut self, word: &str, value: Value) -> Option<Value> {
        self.i = scan_literal(self.bytes, self.i, word.as_bytes()).ok()?;
        Some(value)
    }

    /// Decodes the string that starts at the current position (on its opening quote).
    fn string(&mut self) -> Option<String> {
        if self.bytes.get(self.i) != Some(&b'"') {
            return None;
        }
        let end = scan_string(self.bytes, self.i).ok()?;
        let body = &self.text[self.i + 1..end - 1];
        self.i = end;
        if !body.contains('\\') {
            return Some(body.to_owned());
        }
        let mut out = String::with_capacity(body.len());
        let mut rest = body;
        while let Some(pos) = rest.find('\\') {
            out.push_str(&rest[..pos]);
            let escape = &rest[pos + 1..];
            let mut chars = escape.chars();
            let consumed = match chars.next()? {
                'u' => {
                    let first = u32::from_str_radix(escape.get(1..5)?, 16).ok()?;
                    if (0xD800..0xDC00).contains(&first) {
                        let low = escape
                            .get(5..7)
                            .filter(|s| *s == "\\u")
                            .and_then(|_| escape.get(7..11))
                            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                            .filter(|low| (0xDC00..0xE000).contains(low))?;
                        out.push(char::from_u32(
                            0x10000 + ((first - 0xD800) << 10) + (low - 0xDC00),
                        )?);
                        11
                    } else {
                        out.push(char::from_u32(first)?);
                        5
                    }
                }
                other => {
                    out.push(match other {
                        'b' => '\u{8}',
                        'f' => '\u{c}',
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        _ => other,
                    });
                    1
                }
            };
            rest = &escape[consumed..];
        }
        out.push_str(rest);
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESERVED_RAW: &str = r#"{"$serde_json::private::RawValue":"[1]"}"#;
    const RESERVED_NUMBER: &str = r#"{"$serde_json::private::Number":"1"}"#;

    fn raw(text: &str) -> Result<RawJson, InvalidJson> {
        RawJson::from_string(text.to_owned())
    }

    #[test]
    fn accepts_every_json_value_and_keeps_its_text() {
        for text in [
            "0",
            "-0.0",
            "1.10",
            "123456789012345678901234567890.1234567890",
            "1e-7",
            "-2E+30",
            "true",
            "false",
            "null",
            r#""""#,
            r#""\"\\\/\b\f\n\r\t\u00e9\uD83D\uDE00""#,
            "[]",
            "{}",
            r#"{"a":[1,{"b":null}],"c":"d"}"#,
            RESERVED_RAW,
            RESERVED_NUMBER,
            r#"{"x":{"$serde_json::private::RawValue":"not json"}}"#,
        ] {
            assert_eq!(
                raw(text).map(|r| r.get().to_owned()),
                Ok(text.to_owned()),
                "{text}"
            );
        }
    }

    #[test]
    fn strips_surrounding_whitespace_only() {
        let value = raw(" \n\t{ \"a\" : [ 1 , 2 ] }\r\n").expect("valid");
        assert_eq!(value.get(), "{ \"a\" : [ 1 , 2 ] }");
    }

    #[test]
    fn rejects_text_that_is_not_one_json_value() {
        for text in [
            "",
            " ",
            "[1,]",
            "[1 2]",
            "{\"a\"}",
            "{\"a\":}",
            "{\"a\":1,}",
            "{1:2}",
            "[}",
            "{]",
            "[[]",
            "]",
            "01",
            "1.",
            ".5",
            "-",
            "1e",
            "+1",
            "tru",
            "nul",
            "\"abc",
            "\"\\x\"",
            "\"\\u12G4\"",
            "\"a\u{1}b\"",
            "1 2",
            "{} {}",
            "NaN",
        ] {
            assert!(raw(text).is_err(), "{text:?} must be rejected");
        }
    }

    #[test]
    fn deep_nesting_is_checked_without_recursion() {
        let depth = 200_000;
        let text = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        assert!(raw(&text).is_ok());
        let objects = format!("{}1{}", "{\"a\":".repeat(depth), "}".repeat(depth));
        assert!(raw(&objects).is_ok());
        assert!(raw(&"[".repeat(depth)).is_err());
    }

    #[test]
    fn serializes_through_raw_value_when_serde_json_accepts_the_text() {
        let value = raw(r#"{"a":1.10}"#).expect("valid");
        assert_eq!(
            serde_json::to_string(&value).expect("serialize"),
            r#"{"a":1.10}"#
        );
        let back: RawJson = serde_json::from_str(r#" {"a":1.10} "#).expect("deserialize");
        assert_eq!(back.get(), r#"{"a":1.10}"#);
        let reserved = raw(RESERVED_RAW).expect("valid");
        assert!(serde_json::to_string(&reserved).is_err());
    }

    #[test]
    fn to_value_gives_reserved_keys_no_meaning() {
        let number = to_value(RESERVED_NUMBER).expect("object");
        assert_eq!(
            number,
            serde_json::json!({"$serde_json::private::Number": "1"})
        );
        let nested = to_value(RESERVED_RAW).expect("object");
        assert_eq!(
            nested,
            serde_json::json!({"$serde_json::private::RawValue": "[1]"})
        );
        assert_eq!(
            serde_json::to_string(&nested).expect("serialize"),
            RESERVED_RAW
        );
    }

    #[test]
    fn to_value_matches_serde_json_on_ordinary_json() {
        for text in [
            r#"{"a":[1,2.50,-0.0,1e+2,123456789012345678901234567890.1],"b":{"c":null,"d":true}}"#,
            r#"{"dup":1,"dup":2}"#,
            r#"["\u00e9\uD83D\uDE00\n\"",false]"#,
            "  [ 1 , { \"x\" : \"y\" } ]  ",
            "1E+2",
        ] {
            let expected: Value = serde_json::from_str(text).expect("serde_json parses it");
            let actual = to_value(text).expect("parses");
            assert_eq!(actual, expected, "{text}");
            assert_eq!(actual.to_string(), expected.to_string(), "{text}");
        }
    }

    #[test]
    fn to_value_stops_at_the_depth_serde_json_stops_at() {
        let at = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let deepest = MAX_VALUE_DEPTH - 1;
        assert!(to_value(&at(deepest)).is_some());
        assert!(serde_json::from_str::<Value>(&at(deepest)).is_ok());
        assert!(to_value(&at(MAX_VALUE_DEPTH)).is_none());
        assert!(serde_json::from_str::<Value>(&at(MAX_VALUE_DEPTH)).is_err());
    }

    #[test]
    fn to_value_rejects_invalid_text_and_lone_surrogates() {
        for text in [
            "",
            "[1,]",
            "{\"a\":1",
            "\"\\uD800\"",
            "\"\\uDC00\"",
            "\"\\uD800\\u0041\"",
            "1 2",
        ] {
            assert!(to_value(text).is_none(), "{text:?}");
        }
    }
}
