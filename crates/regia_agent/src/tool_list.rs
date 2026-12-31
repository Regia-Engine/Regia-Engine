// SPDX-License-Identifier: MPL-2.0
//! Short tool entries and method tags (ADR-16775).
//!
//! `tools/list` and `agent.find_tool` say what a tool is for in one line and which parameters it
//! takes; `agent.describe_tool` answers the full entry. A tag is the name of a guide topic whose
//! text names the method, so the tags follow the guide and need no table of their own.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::{Map, Value, json};

/// Most bytes of a short summary, the closing ellipsis included.
pub const SUMMARY_MAX_BYTES: usize = 120;

/// The tools, by MCP tool name, whose listed entry stays whole: a client needs them to read every
/// other tool's full entry, and to read the rest of a capped reply.
pub const FULL_ENTRY_TOOLS: &[&str] = &[
    "find_tool",
    "describe_tool",
    "call_tool",
    "toolsets",
    "find_methods",
    "reply_page",
    "steps",
];

/// The first sentence of `description`, at most [`SUMMARY_MAX_BYTES`] bytes. A longer sentence is
/// cut at a word and ends in `...`.
#[must_use]
pub fn short_summary(description: &str) -> String {
    let line = description.trim().lines().next().unwrap_or("").trim_end();
    // A sentence ends at a period before a space and a capital: `e.g. a` and `0.5` do not end one.
    let mut end = line.len();
    for (at, _) in line.match_indices(". ") {
        if line[at + 2..]
            .chars()
            .next()
            .is_some_and(|c| c.is_uppercase() || c == '`')
        {
            end = at + 1;
            break;
        }
    }
    let sentence = &line[..end];
    if sentence.len() <= SUMMARY_MAX_BYTES {
        return sentence.to_owned();
    }
    let mut cut = SUMMARY_MAX_BYTES - 3;
    while !sentence.is_char_boundary(cut) {
        cut -= 1;
    }
    let head = &sentence[..cut];
    let head = head.rfind(' ').map_or(head, |space| &head[..space]);
    format!("{}...", head.trim_end_matches([' ', ',', ';', ':', '(', '.']))
}

/// The short form of a parameter schema: every parameter's name, its type and enum values, and the
/// required ones. Descriptions, nested shapes and bounds are in the full entry.
#[must_use]
pub fn short_schema(schema: &Map<String, Value>) -> Map<String, Value> {
    let mut short = Map::new();
    short.insert("type".into(), json!("object"));
    if let Some(Value::Object(properties)) = schema.get("properties") {
        let properties: Map<String, Value> = properties
            .iter()
            .map(|(name, shape)| {
                let mut kept = Map::new();
                for key in ["type", "enum"] {
                    if let Some(value) = shape.get(key) {
                        kept.insert(key.into(), value.clone());
                    }
                }
                (name.clone(), Value::Object(kept))
            })
            .collect();
        if !properties.is_empty() {
            short.insert("properties".into(), Value::Object(properties));
        }
    }
    if let Some(Value::Array(required)) = schema.get("required")
        && !required.is_empty()
    {
        short.insert("required".into(), Value::Array(required.clone()));
    }
    short
}

/// Most segments a dotted name can have and still be indexed.
const MAX_SEGMENTS: usize = 4;

/// Dotted names in the guide texts → the topics naming them, as ascending indices into
/// [`crate::GUIDE_TOPICS`]. One pass over the texts, where a [`crate::mentions_token`] scan per
/// method would read every text once per method.
fn topic_index() -> &'static HashMap<&'static str, Vec<usize>> {
    static INDEX: OnceLock<HashMap<&'static str, Vec<usize>>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut index: HashMap<&'static str, Vec<usize>> = HashMap::new();
        for (topic, entry) in crate::GUIDE_TOPICS.iter().enumerate() {
            for run in entry
                .text
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
            {
                // Every run of 2 to `MAX_SEGMENTS` segments: a name matches as a whole identifier
                // inside a longer dotted path too, as in `mentions_token`.
                let mut starts = vec![0];
                starts.extend(run.match_indices('.').map(|(at, _)| at + 1));
                for (first, &from) in starts.iter().enumerate() {
                    for last in first + 1..(first + MAX_SEGMENTS).min(starts.len()) {
                        let to = starts.get(last + 1).map_or(run.len(), |next| next - 1);
                        let topics = index.entry(&run[from..to]).or_default();
                        if topics.last() != Some(&topic) {
                            topics.push(topic);
                        }
                    }
                }
            }
        }
        index
    })
}

/// The guide topics whose text names `method`, as indices into [`crate::GUIDE_TOPICS`].
pub(crate) fn topics_of(method: &str) -> &'static [usize] {
    topic_index().get(method).map_or(&[], Vec::as_slice)
}

/// The tags of `method`: the names of the guide topics whose text names it, in guide order.
#[must_use]
pub fn tags(method: &str) -> Vec<&'static str> {
    topics_of(method)
        .iter()
        .filter_map(|&topic| crate::GUIDE_TOPICS.get(topic))
        .map(|topic| topic.name)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summary_is_the_first_sentence_cut_at_a_word() {
        assert_eq!(
            short_summary("Spawn an entity. It is placed."),
            "Spawn an entity."
        );
        assert_eq!(
            short_summary("Scale by 0.5, e.g. a half. Then more."),
            "Scale by 0.5, e.g. a half."
        );
        assert_eq!(short_summary("One line\nand another"), "One line");
        assert_eq!(short_summary(""), "");
        let long = short_summary(&"wörd ".repeat(60));
        assert!(
            long.len() <= SUMMARY_MAX_BYTES && long.ends_with("wörd..."),
            "{long}"
        );
        // One word longer than the limit is cut inside the word, at a character boundary.
        let word = short_summary(&"é".repeat(200));
        assert!(
            word.len() <= SUMMARY_MAX_BYTES && word.ends_with("é..."),
            "{word}"
        );
    }

    #[test]
    fn a_short_schema_keeps_names_types_enums_and_required() {
        let full = json!({
            "type": "object", "additionalProperties": false, "required": ["mode"],
            "properties": {
                "mode": { "type": "string", "enum": ["a", "b"], "description": "Long text." },
                "items": { "type": "array", "items": { "type": "object" } },
                "any": { "description": "Anything." },
            },
        });
        let short = short_schema(full.as_object().expect("object"));
        assert_eq!(
            Value::Object(short),
            json!({
                "type": "object", "required": ["mode"],
                "properties": {
                    "mode": { "type": "string", "enum": ["a", "b"] },
                    "items": { "type": "array" },
                    "any": {},
                },
            })
        );
        let none = json!({ "type": "object", "properties": {}, "required": [] });
        assert_eq!(
            Value::Object(short_schema(none.as_object().expect("object"))),
            json!({ "type": "object" })
        );
    }

    /// The index answers what a scan of every text answers.
    #[test]
    fn the_topic_index_agrees_with_a_text_scan() {
        for method in crate::schema::METHODS.iter().step_by(97) {
            let scanned: Vec<&str> = crate::GUIDE_TOPICS
                .iter()
                .filter(|topic| crate::mentions_token(topic.text, method.name))
                .map(|topic| topic.name)
                .collect();
            assert_eq!(tags(method.name), scanned, "{}", method.name);
        }
        assert!(tags("no.such_method").is_empty());
    }

    #[test]
    fn full_entry_tools_are_built_in_tools() {
        for tool in FULL_ENTRY_TOOLS {
            assert!(crate::schema::method_by_tool(tool).is_some(), "{tool}");
        }
    }
}
