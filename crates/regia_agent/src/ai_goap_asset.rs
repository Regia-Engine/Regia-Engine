// SPDX-License-Identifier: MPL-2.0
//! `ai.goap_validate` (audit gap BA-1, `book/agents/goap-editor.md`): checks a `.goap.ron` (a project
//! file, or RON `text`) the way the runtime loads it and answers the compiled shape or the first
//! problem's code.
//!
//! A file that is read but refused is an answer (`ok: false` with `code` and `message`), not an error.
//! Errors are `F0002` with `data.reason` (`missing_param`, `bad_path`) and `F0003` with
//! `data.reason` `not_found` for a file that cannot be read.

use std::path::PathBuf;

use regia_ai::goap_asset::{GOAP_SUFFIX, GoapDef, GoapDefError, MAX_GOAP_TEXT_BYTES};
use regia_app::prelude::*;
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

fn refused(reason: &str, message: impl Into<String>, hint: &str) -> RpcError {
    let mut error = RpcError::new(protocol::INVALID_PARAMS, "F0002", message, hint);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    error
}

fn project_root(world: &World) -> PathBuf {
    world
        .get_resource::<regia_asset::AssetServer>()
        .map_or_else(|| PathBuf::from("."), |s| s.project_root().to_path_buf())
}

/// Reads the text to check: `text`, or the project file `path` (`None`: the file is larger than the
/// runtime reads).
fn source(world: &World, params: &Value) -> Result<(Value, Option<String>), RpcError> {
    if let Some(text) = crate::params::opt_str(params, "text")? {
        return Ok((Value::Null, Some(text.to_string())));
    }
    let rel = params.get("path").and_then(Value::as_str).ok_or_else(|| {
        refused(
            "missing_param",
            "pass `path` (a project-relative .goap.ron) or `text`",
            "see book/agents/goap-editor.md",
        )
    })?;
    let clean = regia_core::project_path::check_relative(rel)
        .ok()
        .filter(|_| rel.to_ascii_lowercase().ends_with(GOAP_SUFFIX));
    let Some(rel_path) = clean else {
        return Err(refused(
            "bad_path",
            format!("{rel:?} is not a project-relative .goap.ron path"),
            "use a path like assets/ai/woodcutter.goap.ron (no `..`)",
        ));
    };
    let full = project_root(world).join(rel_path);
    let too_large = std::fs::metadata(&full).is_ok_and(|m| m.len() > MAX_GOAP_TEXT_BYTES as u64);
    if too_large {
        return Ok((json!(rel), None));
    }
    let text = std::fs::read_to_string(&full).map_err(|_| {
        let mut error = RpcError::new(
            protocol::NOT_FOUND,
            "F0003",
            format!("{rel}: cannot be read"),
            "check the path with assets.list",
        );
        if let Some(Value::Object(data)) = error.data.as_mut() {
            data.insert("reason".into(), json!("not_found"));
        }
        error
    })?;
    Ok((json!(rel), Some(text)))
}

/// `ai.goap_validate { path | text }`: the runtime's verdict on a `.goap.ron`.
///
/// # Errors
///
/// `F0002` (`missing_param`, `bad_path`) or `F0003` (`not_found`).
pub fn goap_validate(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (label, text) = source(world, params)?;
    let _span = tracing::debug_span!(target: "regia_agent", "ai_goap_validate").entered();
    let checked = text
        .ok_or(GoapDefError::TextTooLarge {
            bytes: MAX_GOAP_TEXT_BYTES + 1,
            max: MAX_GOAP_TEXT_BYTES,
        })
        .and_then(|text| GoapDef::from_ron(&text))
        .and_then(|def| def.compile_asset().map(|asset| (def, asset)));
    Ok(match checked {
        Ok((def, asset)) => json!({
            "path": label,
            "ok": true,
            "code": Value::Null,
            "message": Value::Null,
            "name": def.name,
            "bool_facts": asset.facts().bool_names(),
            "int_facts": asset.facts().int_names(),
            "actions": def.actions.iter().map(|a| json!({ "name": a.name, "cost": a.cost, "leaf": a.leaf })).collect::<Vec<_>>(),
            "goals": def.goals.iter().map(|g| json!({ "name": g.name, "priority": g.priority })).collect::<Vec<_>>(),
        }),
        Err(error) => json!({
            "path": label,
            "ok": false,
            "code": error.code(),
            "message": error.to_string(),
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn goap_validate_answers_the_shape_or_the_code() {
        let mut world = World::new();
        let ok = goap_validate(
            &mut world,
            &json!({ "text": r#"(format_version: 1, facts: [(name: "a", kind: Bool), (name: "n", kind: Int)],
                actions: [(name: "x", cost: 1.0, effects: [Set("a", true)], leaf: Some("game::X"))],
                goals: [(name: "g", priority: 2.0, conditions: [Is("a", true)])])"# }),
        )
        .expect("answers");
        assert_eq!(ok["ok"], true, "{ok}");
        assert_eq!(ok["bool_facts"], json!(["a"]));
        assert_eq!(ok["int_facts"], json!(["n"]));
        assert_eq!(ok["actions"][0]["leaf"], "game::X");
        assert_eq!(ok["goals"][0]["priority"], 2.0);

        for (text, code) in [
            ("( nope", "parse"),
            ("(format_version: 2)", "newer_version"),
            (
                r#"(format_version: 1, actions: [(name: "x", cost: 1.0, requires: [Is("ghost", true)])])"#,
                "unknown_fact",
            ),
            (
                r#"(format_version: 1, actions: [(name: "x", cost: -1.0)])"#,
                "bad_cost",
            ),
        ] {
            let answer = goap_validate(&mut world, &json!({ "text": text })).expect("answers");
            assert_eq!(answer["ok"], false);
            assert_eq!(answer["code"], code, "{text}");
        }

        let err = goap_validate(&mut world, &json!({})).expect_err("nothing to check");
        assert_eq!(reason(&err), "missing_param");
        for path in ["../x.goap.ron", "/abs/x.goap.ron", "assets/ai/x.bt.ron"] {
            let err = goap_validate(&mut world, &json!({ "path": path })).expect_err("bad path");
            assert_eq!(reason(&err), "bad_path", "{path}");
        }
        let err = goap_validate(
            &mut world,
            &json!({ "path": "assets/ai/none-such-1d2f.goap.ron" }),
        )
        .expect_err("missing");
        assert_eq!(
            err.data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str),
            Some("F0003")
        );
        assert_eq!(reason(&err), "not_found");
    }
}
