// SPDX-License-Identifier: MPL-2.0
//! The JSON Schema of a method's answer (spec 23 § 2, ADR-16828), read from the one-line result
//! text of its schema row: `{ entity, name?, state: "idle"|"run", rows: [{ id: string }] }`.
//!
//! The text is the source, so the schema claims no more than it says: a key without a type is a
//! property without one, no key is `required`, further keys are allowed, and words the reader does
//! not know become a `description`.

use serde_json::{Map, Value, json};

/// Methods an answer may hand on to (`as render.stats`) before the reader stops.
const MAX_HOPS: usize = 3;

/// Adds `result_schema` to a method's row, read from its `result` text. A row that brings its own
/// (an extension's method) keeps it.
#[doc(hidden)]
pub fn publish(row: &mut Value) {
    let Some(row) = row.as_object_mut() else {
        return;
    };
    if row.get("result_schema").is_some_and(|own| !own.is_null()) {
        return;
    }
    let schema = match (row.get("name"), row.get("result")) {
        (Some(Value::String(name)), Some(Value::String(text))) => of(name, text, MAX_HOPS),
        (_, Some(Value::String(text))) => value(text),
        _ => return,
    };
    row.insert("result_schema".into(), schema);
}

/// The schema of `method`'s result text. Prose that names one other method takes that method's.
fn of(method: &str, text: &str, hops: usize) -> Value {
    let text = text.trim();
    if text.starts_with(['{', '[']) {
        return value(text);
    }
    let mut named = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
        .map(|word| word.trim_matches('.'))
        .filter(|word| word.contains('.') && *word != method)
        .filter_map(crate::schema::method);
    if let (true, Some(other)) = (hops > 0, named.next())
        && named.all(|row| row.name == other.name)
    {
        let mut schema = of(other.name, other.result, hops - 1);
        if let Some(schema) = schema.as_object_mut() {
            schema.insert("description".into(), text.into());
        }
        return schema;
    }
    json!({ "description": text })
}

/// Splits `text` at each `at` outside brackets and quotes.
fn split_top(text: &str, at: &[char]) -> Vec<String> {
    let (mut parts, mut part) = (Vec::new(), String::new());
    let (mut depth, mut quoted) = (0_usize, false);
    for c in text.chars() {
        match c {
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 && !quoted && at.contains(&c) {
            parts.push(std::mem::take(&mut part));
        } else {
            part.push(c);
        }
    }
    parts.push(part);
    parts
}

/// The inside of the bracket `text` starts with and what follows the closing one.
fn bracketed(text: &str) -> Option<(&str, &str)> {
    let (mut depth, mut quoted) = (0_usize, false);
    for (at, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some((text.get(1..at)?, text.get(at + c.len_utf8()..)?.trim()));
                }
            }
            _ => {}
        }
    }
    None
}

/// The schema of one value.
fn value(text: &str) -> Value {
    let text = text.trim();
    let cases = split_top(text, &['|']);
    if cases.len() > 1 {
        return json!({ "anyOf": cases.iter().map(|case| value(case)).collect::<Vec<_>>() });
    }
    if let Some((inside, rest)) = text.starts_with(['{', '[']).then(|| bracketed(text)).flatten() {
        let mut schema = if text.starts_with('{') {
            object(inside)
        } else {
            array(inside)
        };
        // `{ … } or { … }`: the first shape is only one of the possible ones.
        if rest.contains('{') || rest.split_whitespace().any(|word| word == "or") {
            return json!({ "anyOf": [schema, { "description": rest }] });
        }
        if let (false, Some(schema)) = (rest.is_empty(), schema.as_object_mut()) {
            schema.insert("description".into(), rest.into());
        }
        return schema;
    }
    if let Some(literal) = text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .filter(|literal| !literal.contains('"'))
    {
        return json!({ "const": literal });
    }
    match text {
        "" => json!({}),
        "string" | "number" | "integer" | "boolean" | "null" | "object" | "array" => json!({ "type": text }),
        "bool" => json!({ "type": "boolean" }),
        "true" => json!({ "const": true }),
        "false" => json!({ "const": false }),
        other => json!({ "description": other }),
    }
}

/// `[item]`; a list of several names (`[x, y, z]`) says what each place holds.
fn array(inside: &str) -> Value {
    let inside = inside.trim();
    let items: Vec<String> = split_top(inside, &[','])
        .into_iter()
        .filter(|item| !matches!(item.trim(), "" | "..." | "…"))
        .collect();
    match items.as_slice() {
        [] => json!({ "type": "array" }),
        [item] => json!({ "type": "array", "items": value(item) }),
        _ => json!({ "type": "array", "description": format!("[{inside}]") }),
    }
}

/// `{ key, key?, a/b: shape, key (note) }`.
fn object(inside: &str) -> Value {
    let mut properties = Map::new();
    for field in split_top(inside, &[',', ';']) {
        let (key, shape) = match split_top(&field, &[':']).split_first() {
            Some((key, shape)) if !shape.is_empty() => (key.trim().to_owned(), Some(shape.join(":"))),
            _ => (field.trim().to_owned(), None),
        };
        // `key (note)`, `key = value` and `key [unit]` name one key and say something of it.
        let (names, note) = match key.find(char::is_whitespace) {
            Some(at) if key[at..].trim_start().starts_with(['(', '=', '[']) => key.split_at(at),
            Some(_) => continue,
            None => (key.as_str(), ""),
        };
        for name in names.split('/') {
            let optional = name.ends_with('?');
            let name = name.trim_end_matches('?').trim_matches(['`', '"']);
            let whole = name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
            if !whole || !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
                continue;
            }
            let mut schema = shape.as_deref().map_or_else(|| json!({}), value);
            if let Some(schema) = schema.as_object_mut() {
                let mut words: Vec<String> = Vec::new();
                if optional {
                    words.push("optional".into());
                }
                if !note.trim().is_empty() {
                    words.push(note.trim().into());
                }
                if let Some(Value::String(own)) = schema.get("description") {
                    words.push(own.clone());
                }
                if !words.is_empty() {
                    schema.insert("description".into(), words.join("; ").into());
                }
            }
            properties.insert(name.into(), schema);
        }
    }
    json!({ "type": "object", "properties": properties })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_text_reads_as_a_schema() {
        assert_eq!(
            value("{ entity, name?, state: \"idle\"|\"run\", rows: [{ id: string, at: [x, y] }], ok: bool }"),
            json!({ "type": "object", "properties": {
                "entity": {},
                "name": { "description": "optional" },
                "state": { "anyOf": [{ "const": "idle" }, { "const": "run" }] },
                "rows": { "type": "array", "items": { "type": "object", "properties": {
                    "id": { "type": "string" },
                    "at": { "type": "array", "description": "[x, y]" },
                } } },
                "ok": { "type": "boolean" },
            } })
        );
        assert_eq!(
            value("{ lo/hi: number, size (bytes), ...Shared, two words }"),
            json!({ "type": "object", "properties": {
                "lo": { "type": "number" },
                "hi": { "type": "number" },
                "size": { "description": "(bytes)" },
            } })
        );
    }

    #[test]
    fn a_text_with_several_shapes_claims_none_of_them() {
        let either = value("{ a } or { b }");
        assert_eq!(either["anyOf"][0]["properties"], json!({ "a": {} }));
        assert_eq!(either["anyOf"][1], json!({ "description": "or { b }" }));
        assert_eq!(value("{ a } | null")["anyOf"][1], json!({ "type": "null" }));
    }

    #[test]
    fn unbalanced_and_plain_texts_do_not_fail() {
        for text in ["", "{", "}", "{ a: [ }", "\"", "[", "a ] b", "{ é: ü }"] {
            assert!(value(text).is_object(), "{text}");
        }
        assert_eq!(
            of("x.y", "the frame it ran on", MAX_HOPS),
            json!({ "description": "the frame it ran on" })
        );
        let other = &crate::schema::METHODS[0];
        let handed = of("x.y", &format!("as {}", other.name), MAX_HOPS);
        assert_eq!(handed["description"], json!(format!("as {}", other.name)));
    }

    #[test]
    fn a_row_keeps_the_schema_it_brings() {
        let mut row = json!({ "name": "a.b", "result": "{ c }", "result_schema": { "type": "string" } });
        publish(&mut row);
        assert_eq!(row["result_schema"], json!({ "type": "string" }));
        let mut row = json!({ "name": "a.b", "result": "{ c }" });
        publish(&mut row);
        assert_eq!(row["result_schema"]["properties"], json!({ "c": {} }));
    }
}
