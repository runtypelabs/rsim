//! Optional text semantics for bound callers. Other frozen and standalone checks keep their existing behavior.
use serde::{Deserialize, Serialize, de::IgnoredAny};
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(super) enum Profile {
    #[serde(rename = "utf16")]
    Utf16,
}

pub(super) fn valid_json(profile: Option<Profile>, reply: &str) -> bool {
    match profile {
        // Syntax only: skip the value iteratively, without converting numbers or constructing a recursive tree.
        Some(Profile::Utf16) => serde_json::from_str::<IgnoredAny>(reply).is_ok(),
        None => serde_json::from_str::<serde_json::Value>(reply.trim()).is_ok(),
    }
}

/// Only the separate flags field can change matching modes: it also controls line normalization.
pub(super) fn supports_pattern(pattern: &str, flags: &str) -> bool {
    if pattern.len() > 8192 || flags.contains('i') {
        return false;
    }
    let mut bytes = pattern.bytes().peekable();
    let mut classes = 0usize;
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' => {
                bytes.next();
            }
            b'[' => {
                classes += 1;
                // A closing bracket in first position (including after negation) is a literal class member.
                bytes.next_if_eq(&b'^');
                bytes.next_if_eq(&b']');
            }
            b']' => classes = classes.saturating_sub(1),
            b'(' if classes == 0 && bytes.next_if_eq(&b'?').is_some() => {
                // Non-capturing and named groups don't change modes. The regex compiler still checks syntax.
                if !matches!(bytes.peek(), Some(b':' | b'<' | b'P')) {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

pub(super) fn pattern_input(profile: Option<Profile>, reply: &str, multiline: bool) -> Cow<'_, str> {
    if profile.is_none() || (reply.is_ascii() && (!multiline || !reply.contains('\r'))) {
        return Cow::Borrowed(reply);
    }
    // A regex engine expects scalar values. Represent each surrogate unit in a distinct unused range.
    Cow::Owned(
        reply
            .encode_utf16()
            .map(|unit| {
                let code = match unit {
                    0xd800..=0xdfff => 0x10000 + u32::from(unit - 0xd800),
                    13 | 0x2028 | 0x2029 if multiline => 10,
                    _ => u32::from(unit),
                };
                char::from_u32(code).expect("non-surrogate code unit")
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syntax_accepts_full_json_numbers_strings_and_deep_values_not_extra_whitespace() {
        let valid = |s: &str| valid_json(Some(Profile::Utf16), s);
        for text in [" \t{}\r\n", "null", "1e500", r#""\ud801""#, r#"{"a":null,"a":true}"#] {
            assert!(valid(text));
        }
        for text in ["", "\u{a0}{}", "{}\u{3000}", "00", "[]{}", "1.e+2", "1e++2", "[1 2]", "[true,]", r#""\q""#, r#""\ud8zz""#] {
            assert!(!valid(text), "{text}");
        }
        let mut nested = format!("{}0{}", "[".repeat(50_000), "]".repeat(50_000));
        assert!(valid(&nested));
        nested.pop();
        assert!(!valid(&nested));
        assert!(valid_json(None, "\u{a0}{}"));
        assert!(!valid_json(None, "1e500"));
        assert!(!valid_json(None, r#""\ud801""#));
    }

    #[test]
    fn map_surrogate_units_injectively_and_normalize_only_for_line_matching() {
        let sample = "x😀\u{10000}\r\n\u{2028}\u{2029}z";
        assert_eq!(pattern_input(None, sample, true), sample);
        assert_eq!(pattern_input(Some(Profile::Utf16), sample, false), "x\u{1003d}\u{10600}\u{10000}\u{10400}\r\n\u{2028}\u{2029}z");
        assert_eq!(pattern_input(Some(Profile::Utf16), sample, true), "x\u{1003d}\u{10600}\u{10000}\u{10400}\n\n\n\nz");
        assert!(matches!(pattern_input(Some(Profile::Utf16), "abc", true), Cow::Borrowed(_)));
    }
}
