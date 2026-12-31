// SPDX-License-Identifier: MPL-2.0
//! `privacy.scrub_preview` (book `agents/crash-reports.md`, `agents/feedback.md`): run a text
//! through the same redaction a crash report, a log tail or a settings file gets before it is
//! written into a report or a feedback bundle, so an agent can check what a game's registered
//! secrets and code prefixes hide without making the game crash.

use serde_json::{Value, json};

use crate::params::opt_str;
use crate::protocol::RpcError;

/// The redaction pipelines the method can preview, by their `mode` name.
const MODES: [&str; 3] = ["crash", "log", "settings"];

/// `privacy.scrub_preview`: `{ text, mode? }` → `{ text, mode, changed }`.
///
/// `crash` is the crash-report pipeline (it never waits for the secret registry and adds a
/// `[registry busy]` line when it could not read it), `log` the feedback log-tail pipeline and
/// `settings` the settings-file pipeline (secret keys in TOML or RON lose their values).
#[doc(hidden)]
pub fn scrub_preview(params: &Value) -> Result<Value, RpcError> {
    let text = opt_str(params, "text")?.ok_or_else(|| RpcError::invalid_params("`text` is required"))?;
    let mode = opt_str(params, "mode")?.unwrap_or("log");
    let scrubbed = match mode {
        "crash" => regia_core::privacy::scrub_crash(text),
        "log" => regia_core::privacy::scrub_log(text),
        "settings" => regia_core::privacy::scrub_settings(text, None),
        other => {
            return Err(RpcError::invalid_params(format!(
                "unknown mode `{other}`; expected one of {}",
                MODES.join(", ")
            )));
        }
    };
    Ok(json!({ "changed": scrubbed != text, "mode": mode, "text": scrubbed }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_mode_hides_what_its_pipeline_hides() {
        regia_core::privacy::add_secret("preview-secret-9z3");
        let log = scrub_preview(&json!({ "text": "joined preview-secret-9z3 ok" })).expect("log");
        assert_eq!(log["text"], "joined [redacted] ok");
        assert_eq!(log["mode"], "log");
        assert_eq!(log["changed"], true);

        let settings = scrub_preview(&json!({
            "text": "(\n    token: \"tok-1234\",\n    volume: 0.5,\n)\n",
            "mode": "settings",
        }))
        .expect("settings");
        assert_eq!(
            settings["text"],
            "(\n    token: \"[redacted]\",\n    volume: 0.5,\n)\n"
        );

        let crash =
            scrub_preview(&json!({ "text": "id 76561190000000000", "mode": "crash" })).expect("crash");
        assert!(
            crash["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("id [account-id]")),
            "{crash}"
        );

        let plain = scrub_preview(&json!({ "text": "frame 7 ok", "mode": "crash" })).expect("plain");
        assert_eq!(plain["changed"], false);
    }

    #[test]
    fn a_missing_text_or_an_unknown_mode_is_a_parameter_error() {
        let missing = scrub_preview(&json!({ "mode": "log" })).expect_err("missing text");
        assert_eq!(
            missing.data.as_ref().map(|d| d["code"].clone()),
            Some(json!("F0002"))
        );
        let unknown = scrub_preview(&json!({ "text": "x", "mode": "upload" })).expect_err("bad mode");
        assert!(
            unknown.message.contains("crash, log, settings"),
            "{}",
            unknown.message
        );
    }
}
