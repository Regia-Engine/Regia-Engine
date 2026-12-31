// SPDX-License-Identifier: MPL-2.0
//! `ai.goap_validate` (audit gap BA-1, `book/agents/goap-editor.md`): checks a `.goap.ron` (a project
//! file, or RON `text`) the way the runtime loads it and answers the compiled shape or the first
//! problem's code.
//!
//! A file that is read but refused is an answer (`ok: false` with `code` and `message`), not an error.
//! Errors are `F0002` with `data.reason` (`missing_param`, `bad_path`) and `F0003` with
//! `data.reason` `not_found` for a file that cannot be read.

use regia_ai::goap_asset::{GOAP_SUFFIX, GoapDef, GoapDefError, MAX_GOAP_TEXT_BYTES};
use regia_app::prelude::*;
use regia_core::project_path::{ProjectPathError, resolve_read};
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

fn refused(reason: &str, message: impl Into<String>, hint: &str) -> RpcError {
    let mut error = RpcError::new(protocol::INVALID_PARAMS, "F0002", message, hint);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    error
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
    let bad_path = |message: String| {
        refused(
            "bad_path",
            message,
            "use a path like assets/ai/woodcutter.goap.ron (no `..`), inside the project",
        )
    };
    if !rel.to_ascii_lowercase().ends_with(GOAP_SUFFIX) {
        return Err(bad_path(format!(
            "{rel:?} is not a project-relative .goap.ron path"
        )));
    }
    let unreadable = || {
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
    };
    let root = crate::req_path::project_root(world);
    let full = resolve_read(&root, rel).map_err(|e| match e {
        ProjectPathError::Io(_) => unreadable(),
        e => bad_path(format!("{rel:?} is not a project-relative .goap.ron path: {e}")),
    })?;
    if std::fs::metadata(&full).is_ok_and(|m| m.is_file() && m.len() > MAX_GOAP_TEXT_BYTES as u64) {
        return Ok((json!(rel), None));
    }
    let text = crate::req_path::read_file_capped(&full, MAX_GOAP_TEXT_BYTES as u64)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(unreadable)?;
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

    /// A link does not lead the check out of the project, and a pipe is not waited for.
    #[cfg(unix)]
    #[test]
    fn goap_validate_stays_in_the_project() {
        let base = regia_test_utils::unique_temp_dir("goap-confine");
        let project = base.join("project");
        std::fs::create_dir_all(&project).expect("project");
        std::fs::create_dir_all(base.join("outside")).expect("outside");
        std::fs::write(base.join("outside/secret.goap.ron"), "( nope").expect("write");
        std::fs::write(project.join("own.goap.ron"), "( nope").expect("write");
        std::os::unix::fs::symlink(base.join("outside"), project.join("away")).expect("link");
        let mut world = World::new();
        world.insert_resource(
            regia_asset::AssetServer::open(regia_asset::AssetServerSettings {
                project_root: project.clone(),
                platform: "linux".into(),
                content_dir: None,
            })
            .expect("asset server"),
        );
        let own = goap_validate(&mut world, &json!({ "path": "own.goap.ron" })).expect("answers");
        assert_eq!(own["code"], "parse");
        let err =
            goap_validate(&mut world, &json!({ "path": "away/secret.goap.ron" })).expect_err("a link out");
        assert_eq!(reason(&err), "bad_path");
        let refused = crate::req_path::pipes::answers(move || {
            crate::req_path::pipes::pipe(&project.join("pipe.goap.ron"));
            goap_validate(&mut world, &json!({ "path": "pipe.goap.ron" })).is_err()
        });
        assert_eq!(refused, Some(true));
    }

    /// The path rule of every request path: no link out of the project, no pipe, and the agent's
    /// project folder when there is no asset server.
    #[cfg(unix)]
    #[test]
    fn a_goap_path_stays_in_the_project_and_is_a_regular_file() {
        const FILE: &str = "(format_version: 1)";
        let base = regia_test_utils::unique_temp_dir("agent-goap-path");
        let project = base.join("project");
        std::fs::create_dir_all(&project).expect("project");
        std::fs::write(base.join("outside.goap.ron"), FILE).expect("outside");
        std::fs::write(project.join("own.goap.ron"), FILE).expect("own");
        std::fs::File::create(project.join("large.goap.ron"))
            .and_then(|file| file.set_len(MAX_GOAP_TEXT_BYTES as u64 + 1))
            .expect("large");
        std::os::unix::fs::symlink(base.join("outside.goap.ron"), project.join("link.goap.ron"))
            .expect("link");
        crate::req_path::plant_fifo(&project.join("pipe.goap.ron"), FILE.as_bytes());
        let mut world = World::new();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(project),
        });
        let mut validate = |path: &str| goap_validate(&mut world, &json!({ "path": path }));
        assert_eq!(
            reason(&validate("link.goap.ron").expect_err("a link out")),
            "bad_path"
        );
        assert_eq!(
            reason(&validate("pipe.goap.ron").expect_err("a pipe")),
            "not_found"
        );
        assert_eq!(validate("own.goap.ron").expect("read")["path"], "own.goap.ron");
        assert_eq!(
            validate("large.goap.ron").expect("answer")["code"],
            "text_too_large"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
