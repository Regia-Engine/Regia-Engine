// SPDX-License-Identifier: MPL-2.0
//! A small example agent for the editor's Agent panel (`home-editor`).
//!
//! It speaks the panel's child protocol (`book/agents/agent-panel.md`): JSON lines on stdin and
//! stdout, tool calls over the scoped connection. It knows one task and no language model is
//! involved: it finds the boulders, proposes a plan, and after approval settles them on the ground.
//! Every number it reports comes from the editor's answers.

use std::io::{BufRead, Write};

use anyhow::{Context, Result};
use regia_agent::client::Client;
use serde_json::{Value, json};

/// Entity name glob of the rocks the agent works on.
const ROCKS: &str = "Boulder*";

/// Writes one protocol line; the editor reads stdout as it is flushed.
fn say(out: &mut impl Write, line: &Value) -> Result<()> {
    writeln!(out, "{line}").context("write to the editor")?;
    out.flush().context("flush to the editor")
}

/// Ids of the named entities in a `scene.query_entities` answer.
fn entity_ids(answer: &Value) -> Vec<Value> {
    answer["entities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row.get("entity").cloned())
        .collect()
}

/// The largest distance any entity moved, in metres, from an `editor.drop_to_floor` answer.
fn largest_drop(answer: &Value) -> f64 {
    let height = |row: &Value, key: &str| row[key][1].as_f64().unwrap_or(0.0);
    answer["placed"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| (height(row, "from") - height(row, "to")).abs())
        .fold(0.0, f64::max)
}

/// Runs until the editor closes stdin.
pub fn run() -> Result<()> {
    let (mut client, _) = Client::connect_tool_from_env().context("connect to the editor")?;
    let mut out = std::io::stdout().lock();
    let mut rocks: Vec<Value> = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let line = line.context("read from the editor")?;
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match event["kind"].as_str() {
            Some("message") => {
                let answer = client.call("scene.query_entities", json!({ "name": ROCKS }))?;
                rocks = entity_ids(&answer);
                let text = format!("I found {} boulders in the level.", rocks.len());
                say(&mut out, &json!({ "kind": "message", "text": text }))?;
                if rocks.is_empty() {
                    say(&mut out, &json!({ "kind": "turn_end" }))?;
                } else {
                    let steps = ["Drop each boulder to the terrain", "Report how far they moved"];
                    say(&mut out, &json!({ "kind": "plan", "steps": steps }))?;
                }
            }
            Some("plan_decision") => {
                let text = if event["approved"] == true {
                    match client.call(
                        "editor.drop_to_floor",
                        json!({ "entities": rocks, "align": false }),
                    ) {
                        Ok(answer) => format!(
                            "Settled {} boulders on the terrain. The largest move was {:.2} m. Undo restores them in one step.",
                            answer["placed"].as_array().map_or(0, Vec::len),
                            largest_drop(&answer),
                        ),
                        Err(error) => format!("The editor refused the change: {error}"),
                    }
                } else {
                    "Nothing changed.".to_owned()
                };
                say(&mut out, &json!({ "kind": "message", "text": text }))?;
                say(&mut out, &json!({ "kind": "turn_end" }))?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_read_by_field() {
        let found = json!({ "entities": [{ "entity": 7, "name": "Boulder A" }, { "entity": 9 }] });
        assert_eq!(entity_ids(&found), [json!(7), json!(9)]);
        assert!(entity_ids(&json!({})).is_empty());
        let moved = json!({ "placed": [
            { "from": [0.0, 5.0, 0.0], "to": [0.0, 4.5, 0.0] },
            { "from": [0.0, 1.0, 0.0], "to": [0.0, 3.0, 0.0] },
        ] });
        assert!((largest_drop(&moved) - 2.0).abs() < 1e-9);
        assert_eq!(largest_drop(&json!({})), 0.0);
    }

    #[test]
    fn each_event_is_one_line() {
        let mut out = Vec::new();
        say(&mut out, &json!({ "kind": "message", "text": "two\nlines" })).expect("write");
        assert_eq!(out.iter().filter(|b| **b == b'\n').count(), 1);
    }
}
