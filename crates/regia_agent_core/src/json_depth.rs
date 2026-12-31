// SPDX-License-Identifier: MPL-2.0
//! A nesting budget for JSON that arrives from outside, checked on the text before it is parsed
//! (ADR-16904).
//!
//! A recursive parser spends stack on each open array or object. The scan here is one pass over the
//! bytes with no allocation and no recursion, so a text of any size and shape is refused at the
//! first bracket over the budget and nothing is built from it.

/// Most arrays and objects open at once in a JSON text the protocol reads. It is the deepest text
/// `serde_json` accepts, so the scan refuses no text the parser takes.
pub const MAX_JSON_DEPTH: usize = 127;

/// The error code of a text nested past [`MAX_JSON_DEPTH`].
pub const JSON_TOO_DEEP: &str = "json_too_deep";

/// Whether `text` opens more than `budget` arrays and objects at once. Brackets inside strings do
/// not count. The text need not be valid JSON: the answer is then about the brackets it has, and the
/// parser reports what is wrong with it.
#[must_use]
pub fn nested_past(text: &str, budget: usize) -> bool {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for byte in text.bytes() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'[' | b'{' => {
                depth += 1;
                if depth > budget {
                    return true;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nested(depth: usize) -> String {
        format!("{}{}", "[".repeat(depth), "]".repeat(depth))
    }

    #[test]
    fn the_budget_is_the_deepest_text_the_parser_takes() {
        for depth in [1, MAX_JSON_DEPTH - 1, MAX_JSON_DEPTH, MAX_JSON_DEPTH + 1, 5000] {
            let text = nested(depth);
            assert_eq!(
                nested_past(&text, MAX_JSON_DEPTH),
                serde_json::from_str::<serde_json::Value>(&text).is_err(),
                "{depth} levels"
            );
        }
    }

    #[test]
    fn only_open_brackets_outside_strings_count() {
        assert!(!nested_past(r#"{"a":"[[[[","b":"\"[[[[","c":"\\"}"#, 1));
        assert!(nested_past(r#"{"a":"\\","b":[1]}"#, 1));
        // Side by side is not nested.
        assert!(!nested_past(&format!("[{}[]]", "[],".repeat(1000)), 2));
        assert!(!nested_past("]]]][", 1));
        assert!(!nested_past("", 0));
    }
}
