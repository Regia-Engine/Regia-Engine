// SPDX-License-Identifier: MPL-2.0
//! `logs.sharing_status`, `logs.sharing_set` and `logs.send`: opt-in log sharing with the Regia
//! team (`docs/specs/28-log-contract.md` § 10, ADR-10631, `book/agents/log-sharing.md`).
//!
//! The default is no. `logs.sharing_set` and `logs.send` need the `review` permission (not in the
//! default profile) because turning sharing on or sending a report is the user's own decision:
//! an assistant asks the user, then calls these (or runs `regia logs on|send`). `logs.send`
//! without `confirm: true` only previews. A confirmed send is queued and flushed on a background
//! thread, so the frame never waits for the network; `logs.sharing_status` shows the outbox.

use regia_crash::relay::send::{LogSharing, Prepared, SharingError, Status};
use regia_crash::relay::{self, Reason, outbox::HttpRelay, scrub::Scrubber};
use serde_json::{Value, json};

use crate::params::{check_known_and_types, opt_bool, opt_str};
use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError, UNSUPPORTED};

const GUIDE: &str = "see book/agents/log-sharing.md";

fn sharing_error(error: &SharingError) -> RpcError {
    let code = match error {
        SharingError::Unsupported => UNSUPPORTED,
        SharingError::NoConfigDir => NOT_FOUND,
        SharingError::Io(_) => crate::protocol::INTERNAL_ERROR,
    };
    RpcError::new(
        code,
        error.code(),
        regia_core::privacy::scrub_report(&error.to_string()),
        GUIDE,
    )
}

fn status_json(status: &Status) -> Value {
    json!({
        "setting": status.setting(),
        "answer": status.consent.answer.as_str(),
        "enabled": status.consent.enabled(),
        "supported": status.supported,
        "install": status.consent.install_short(),
        "tester": status.consent.tester,
        "question": relay::consent::QUESTION,
        "outbox": status.outbox.iter().map(|q| json!({
            "id": q.id, "reason": q.reason.as_str(), "bytes": q.bytes,
            "attempts": q.attempts, "next_due_unix": q.next_due_unix,
        })).collect::<Vec<_>>(),
    })
}

fn detect() -> Result<LogSharing, RpcError> {
    LogSharing::detect().map_err(|e| sharing_error(&e))
}

/// `logs.sharing_status {}`.
#[doc(hidden)]
pub fn sharing_status(params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("logs.sharing_status", params, &[])?;
    if !relay::supported() {
        return Ok(json!({ "setting": "unsupported", "enabled": false, "supported": false, "outbox": [] }));
    }
    Ok(status_json(&detect()?.status()))
}

/// `logs.sharing_set { enabled, user_answered, tester?, dry_run? }`.
#[doc(hidden)]
pub fn sharing_set(params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("logs.sharing_set", params, &[])?;
    let enabled = opt_bool(params, "enabled")?.ok_or_else(|| {
        RpcError::new(
            INVALID_PARAMS,
            "logs_bad_params",
            "logs.sharing_set needs `enabled`",
            GUIDE,
        )
    })?;
    if opt_bool(params, "user_answered")? != Some(true) {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "logs_needs_user_answer",
            "logs.sharing_set records the user's own answer: ask them \"Send crash and error logs to the Regia team? (default: no)\" and pass user_answered: true",
            GUIDE,
        ));
    }
    let tester = opt_str(params, "tester")?;
    if let Some(tester) = tester
        && !relay::consent::is_tester_login(tester)
    {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "logs_bad_tester",
            "tester is a GitHub login: letters, digits and hyphens, at most 40",
            GUIDE,
        ));
    }
    let sharing = detect()?;
    set_with(
        &sharing,
        enabled,
        tester,
        opt_bool(params, "dry_run")?.unwrap_or(false),
    )
}

/// [`sharing_set`] on explicit locations (tests).
#[doc(hidden)]
pub fn set_with(
    sharing: &LogSharing,
    enabled: bool,
    tester: Option<&str>,
    dry_run: bool,
) -> Result<Value, RpcError> {
    let before = sharing.status().setting();
    if dry_run {
        let mut value = status_json(&sharing.status());
        value["dry_run"] = json!(true);
        value["would_set"] = json!(if enabled { "on" } else { "off" });
        value["changed"] = json!(false);
        return Ok(value);
    }
    let result = if enabled {
        sharing.turn_on(tester)
    } else {
        sharing.turn_off()
    };
    result.map_err(|e| sharing_error(&e))?;
    let status = sharing.status();
    let mut value = status_json(&status);
    value["changed"] = json!(before != status.setting());
    Ok(value)
}

fn preview(prepared: &Prepared) -> Value {
    json!({
        "zip_bytes": prepared.bundle.zip.len(),
        "files": prepared.bundle.files.iter().map(|f| json!({
            "name": f.name, "bytes": f.bytes, "trimmed": f.trimmed,
        })).collect::<Vec<_>>(),
        "skipped_entries": prepared.bundle.skipped,
        "trimmed_bytes": prepared.bundle.trimmed_bytes,
        "manifest": serde_json::from_str::<Value>(&prepared.manifest.to_json()).unwrap_or(Value::Null),
    })
}

/// `logs.send { summary?, confirm? }`.
#[doc(hidden)]
pub fn send(params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("logs.send", params, &[])?;
    let summary = opt_str(params, "summary")?;
    let confirm = opt_bool(params, "confirm")?.unwrap_or(false);
    let sharing = detect()?;
    let result = send_with(&sharing, summary, confirm, &Scrubber::detect())?;
    if result["queued"].as_bool() == Some(true) {
        let spawned = std::thread::Builder::new()
            .name("regia-log-relay-send".into())
            .spawn(move || {
                let summary = sharing.flush(&HttpRelay::from_env());
                tracing::info!(target: "regia_agent", sent = summary.sent.len(), kept = summary.kept.len(), "logs.send flush done");
            });
        if let Err(error) = spawned {
            tracing::warn!(target: "regia_agent", %error, "logs.send: the report waits for the next launch");
        }
    }
    Ok(result)
}

/// [`send`] without the background flush (tests): previews, or queues when `confirm`.
pub(crate) fn send_with(
    sharing: &LogSharing,
    summary: Option<&str>,
    confirm: bool,
    scrubber: &Scrubber,
) -> Result<Value, RpcError> {
    let prepared = sharing
        .prepare(Reason::Manual, summary, &[], scrubber)
        .map_err(|e| sharing_error(&e))?;
    if !confirm {
        return Ok(json!({ "queued": false, "preview": preview(&prepared) }));
    }
    let id = sharing.enqueue(&prepared).map_err(|e| sharing_error(&e))?;
    Ok(json!({ "queued": true, "id": id, "preview": preview(&prepared) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_sharing(label: &str) -> LogSharing {
        let root = regia_test_utils::unique_temp_dir(label);
        let logs = root.join("data/regia-editor/logs");
        std::fs::create_dir_all(&logs).expect("logs");
        std::fs::write(
            logs.join("crash-2026-11-23_18-00-00.txt"),
            "panic: boom at /home/zed/x",
        )
        .expect("crash");
        std::fs::write(logs.join("feedback-1.zip"), "screenshot").expect("feedback");
        LogSharing {
            consent_path: root.join("config/regia/log-sharing.txt"),
            relay_dir: root.join("data/log-relay"),
            log_dirs: vec![logs],
        }
    }

    /// Where log sharing is not offered (ADR-10631: Linux, Windows and macOS only), the call is
    /// refused with `logs_unsupported_platform`; returns whether that was the case.
    fn refused_off_the_supported_platforms(result: &Result<Value, RpcError>) -> bool {
        if relay::supported() {
            return false;
        }
        let error = result.as_ref().expect_err("refused off the supported platforms");
        assert_eq!(
            error.data.as_ref().map(|d| d["code"].clone()),
            Some(json!("logs_unsupported_platform"))
        );
        true
    }

    #[test]
    fn set_needs_the_users_own_answer_and_dry_run_writes_nothing() {
        let error = sharing_set(&json!({ "enabled": true })).expect_err("no user answer");
        assert_eq!(
            error.data.as_ref().map(|d| d["code"].clone()),
            Some(json!("logs_needs_user_answer"))
        );
        let error = sharing_set(&json!({ "enabled": true, "user_answered": true, "tester": "a b" }))
            .expect_err("bad login");
        assert_eq!(
            error.data.as_ref().map(|d| d["code"].clone()),
            Some(json!("logs_bad_tester"))
        );
        let sharing = temp_sharing("agent-log-sharing-dry");
        let dry = set_with(&sharing, true, None, true).expect("dry");
        assert_eq!(dry["would_set"], "on");
        assert!(!sharing.consent_path.exists(), "a dry run writes nothing");
    }

    #[test]
    fn set_on_then_off_round_trips_and_off_clears_the_outbox() {
        let sharing = temp_sharing("agent-log-sharing-set");
        let on = set_with(&sharing, true, Some("octo-cat"), false);
        if refused_off_the_supported_platforms(&on) {
            return;
        }
        let on = on.expect("on");
        assert_eq!(
            (on["setting"].as_str(), on["changed"].as_bool()),
            (Some("on"), Some(true))
        );
        assert_eq!(on["install"].as_str().map(str::len), Some(8));
        send_with(&sharing, None, true, &Scrubber::default()).expect("queued");
        assert_eq!(sharing.status().outbox.len(), 1);
        let off = set_with(&sharing, false, None, false).expect("off");
        assert_eq!(off["setting"], "off");
        assert_eq!(off["install"], Value::Null);
        assert_eq!(off["outbox"], json!([]));
    }

    #[test]
    fn send_previews_without_confirm_and_never_lists_files_outside_the_allowlist() {
        let sharing = temp_sharing("agent-log-sharing-send");
        let preview = send_with(&sharing, Some("froze"), false, &Scrubber::default());
        if refused_off_the_supported_platforms(&preview) {
            return;
        }
        let preview = preview.expect("preview");
        assert_eq!(preview["queued"], false);
        let names: Vec<&str> = preview["preview"]["files"]
            .as_array()
            .expect("files")
            .iter()
            .filter_map(|f| f["name"].as_str())
            .collect();
        assert_eq!(names, ["regia-editor/crash-2026-11-23_18-00-00.txt"]);
        assert_eq!(preview["preview"]["manifest"]["reason"], "manual");
        assert!(sharing.status().outbox.is_empty(), "a preview queues nothing");
        let queued = send_with(&sharing, None, true, &Scrubber::default()).expect("queued");
        assert_eq!(queued["queued"], true);
        assert_eq!(sharing.status().outbox.len(), 1);
    }
}
