// SPDX-License-Identifier: MPL-2.0
//! Debounced change detection for `regia://logs/recent` and `regia://diagnostics/latest`
//! (specs/23 § 3.7, spec 146 § 10, ADR-16399).
//!
//! The quiet window is one thousand milliseconds on a caller-supplied clock. The first
//! observation after subscribe is a baseline and does not notify. A later change to the
//! error projection starts the window; the same projection still present when the window
//! ends notifies once. Polling the resource body is separate and always returns the latest
//! text.

use serde_json::{Value, json};

/// MCP URI of the recent log resource (specs/23 § 3.8).
pub const LOGS_RECENT_URI: &str = "regia://logs/recent";

/// MCP URI of the composed diagnostics resource (spec 146 § 10).
pub const DIAGNOSTICS_LATEST_URI: &str = "regia://diagnostics/latest";

/// Quiet time before one notification, in milliseconds.
pub const DEBOUNCE_MS: u64 = 1000;

/// Most kind names one `accepts` line may list.
pub const MAX_ACCEPT_KINDS: usize = 32;

/// Most bytes in one accepted kind name.
pub const MAX_KIND_BYTES: usize = 32;

/// Kind name a hosted child lists when it wants diagnostics lines.
pub const DIAGNOSTICS_KIND: &str = "diagnostics";

/// Which subscribable resource a URI names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushResource {
    /// `logs.read` records.
    Logs,
    /// Editor, Lua and build diagnostics composed into one document.
    Diagnostics,
}

/// Why subscribe or unsubscribe refused a URI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushError {
    /// The URI is not one of the two subscribable resources.
    NotSubscribable,
}

impl std::fmt::Display for PushError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSubscribable => {
                formatter.write_str("resource is not subscribable (logs/recent or diagnostics/latest)")
            }
        }
    }
}

impl std::error::Error for PushError {}

/// How an `accepts` line should be treated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceptsLine {
    /// Not an `accepts` line. The caller parses the line as ordinary child output.
    NotAccepts,
    /// A valid list of kind names.
    Valid(Vec<String>),
    /// `kind` is `accepts` but the fields are not the documented shape.
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pending {
    fingerprint: String,
    since_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Slot {
    baseline: Option<String>,
    pending: Option<Pending>,
}

/// Per-URI subscription state. The clock is the `now_ms` argument, not wall time.
#[derive(Debug, Default, Clone)]
pub struct PushWatch {
    slots: std::collections::BTreeMap<String, Slot>,
}

impl PushWatch {
    /// An empty watch. Nothing is subscribed.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// True when at least one resource is subscribed.
    #[must_use]
    pub fn has_subscribers(&self) -> bool {
        !self.slots.is_empty()
    }

    /// Start watching `uri`. A second subscribe keeps the existing baseline.
    ///
    /// # Errors
    ///
    /// [`PushError::NotSubscribable`] when `uri` is not a logs or diagnostics resource.
    pub fn subscribe(&mut self, uri: &str) -> Result<(), PushError> {
        let uri = canonical_uri(uri).ok_or(PushError::NotSubscribable)?;
        self.slots.entry(uri.to_string()).or_insert(Slot {
            baseline: None,
            pending: None,
        });
        Ok(())
    }

    /// Stop watching `uri`. Unsubscribing a resource that is not watched succeeds.
    ///
    /// # Errors
    ///
    /// [`PushError::NotSubscribable`] when `uri` is not a logs or diagnostics resource.
    pub fn unsubscribe(&mut self, uri: &str) -> Result<(), PushError> {
        let uri = canonical_uri(uri).ok_or(PushError::NotSubscribable)?;
        self.slots.remove(uri);
        Ok(())
    }

    /// Feed one resource body. Returns true once, when the error projection has been
    /// stable and different from the baseline for [`DEBOUNCE_MS`].
    ///
    /// An unsubscribed or unknown URI returns false.
    #[must_use]
    pub fn observe(&mut self, uri: &str, body: &Value, now_ms: u64) -> bool {
        let Some(uri) = canonical_uri(uri) else {
            return false;
        };
        let Some(slot) = self.slots.get_mut(uri) else {
            return false;
        };
        let fingerprint = error_projection(uri, body);
        if slot.baseline.is_none() {
            slot.baseline = Some(fingerprint);
            slot.pending = None;
            return false;
        }
        if slot.baseline.as_deref() == Some(fingerprint.as_str()) {
            slot.pending = None;
            return false;
        }
        match &slot.pending {
            Some(pending) if pending.fingerprint == fingerprint => {
                if now_ms.saturating_sub(pending.since_ms) >= DEBOUNCE_MS {
                    slot.baseline = Some(fingerprint);
                    slot.pending = None;
                    true
                } else {
                    false
                }
            }
            _ => {
                slot.pending = Some(Pending {
                    fingerprint,
                    since_ms: now_ms,
                });
                false
            }
        }
    }
}

/// `regia://` or the legacy scheme, mapped to the canonical URI.
#[must_use]
pub fn parse_push_resource(uri: &str) -> Option<PushResource> {
    let path = uri
        .strip_prefix("regia://")
        .or_else(|| uri.strip_prefix("ferrite://"))?;
    match path {
        "logs/recent" => Some(PushResource::Logs),
        "diagnostics/latest" => Some(PushResource::Diagnostics),
        _ => None,
    }
}

fn canonical_uri(uri: &str) -> Option<&'static str> {
    match parse_push_resource(uri)? {
        PushResource::Logs => Some(LOGS_RECENT_URI),
        PushResource::Diagnostics => Some(DIAGNOSTICS_LATEST_URI),
    }
}

/// Error-level fingerprint. Log info records and GPU counters are not part of it, so a
/// quiet info line or a frame counter does not notify.
#[must_use]
pub fn error_projection(uri: &str, body: &Value) -> String {
    match parse_push_resource(uri) {
        Some(PushResource::Logs) => logs_projection(body),
        Some(PushResource::Diagnostics) => diagnostics_projection(body),
        None => String::new(),
    }
}

fn logs_projection(body: &Value) -> String {
    let Some(records) = body.get("records").and_then(Value::as_array) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for record in records {
        if record.get("level").and_then(Value::as_str) == Some("error") {
            parts.push(compact(record));
        }
    }
    parts.join("\n")
}

fn diagnostics_projection(body: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(errors) = body.pointer("/lua/errors").and_then(Value::as_array) {
        for error in errors {
            parts.push(compact(error));
        }
    }
    if let Some(diagnostics) = body.pointer("/build/diagnostics").and_then(Value::as_array) {
        for diagnostic in diagnostics {
            if diagnostic.get("level").and_then(Value::as_str) == Some("error") {
                parts.push(compact(diagnostic));
            }
        }
    }
    let editor = &body["editor"];
    if !editor.is_null() {
        if let Some(crash) = editor.get("crash").filter(|value| !value.is_null()) {
            parts.push(compact(crash));
        }
        if let Some(crash_error) = editor.get("crash_error").filter(|value| !value.is_null()) {
            parts.push(compact(crash_error));
        }
        if let Some(suspects) = editor.pointer("/gpu/suspects").and_then(Value::as_array)
            && !suspects.is_empty()
        {
            parts.push(compact(&Value::Array(suspects.clone())));
        }
        if let Some(status) = editor.get("status").and_then(Value::as_str) {
            let lower = status.to_ascii_lowercase();
            if lower.contains("fail") || lower.contains("error") || lower.contains("lost") {
                parts.push(status.to_string());
            }
        }
    }
    parts.join("\n")
}

fn compact(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
}

/// One diagnostics document from the three protocol results. A missing section is JSON null.
#[must_use]
pub fn compose_diagnostics(editor: Option<&Value>, lua: Option<&Value>, build: Option<&Value>) -> Value {
    json!({
        "editor": editor.cloned().unwrap_or(Value::Null),
        "lua": lua.cloned().unwrap_or(Value::Null),
        "build": build.cloned().unwrap_or(Value::Null),
    })
}

/// One build diagnostic in the `agent.build_game` shape. Cargo's hot-reload parser has no
/// code, column or suggestion, so those fields are null.
#[must_use]
pub fn build_diagnostic_value(level: &str, message: &str, file: Option<&str>, line: Option<u32>) -> Value {
    json!({
        "level": level,
        "message": message,
        "code": Value::Null,
        "file": file,
        "line": line,
        "column": Value::Null,
        "suggestion": Value::Null,
    })
}

/// The child line for a diagnostics body that has at least one error, or `None` when it does not.
#[must_use]
pub fn child_diagnostics_line(body: &Value) -> Option<Value> {
    let mut items = Vec::new();
    if let Some(errors) = body.pointer("/lua/errors").and_then(Value::as_array) {
        items.extend(errors.iter().cloned());
    }
    if let Some(diagnostics) = body.pointer("/build/diagnostics").and_then(Value::as_array) {
        items.extend(
            diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.get("level").and_then(Value::as_str) == Some("error"))
                .cloned(),
        );
    }
    if let Some(crash) = body.pointer("/editor/crash").filter(|value| !value.is_null()) {
        items.push(crash.clone());
    }
    let first = items.first()?.clone();
    let errors = u64::try_from(items.len()).unwrap_or(u64::MAX);
    Some(json!({
        "kind": DIAGNOSTICS_KIND,
        "errors": errors,
        "first": first,
    }))
}

/// Classify a decoded child line. Extra keys, a bad `kinds` array, an empty name, whitespace,
/// more than [`MAX_ACCEPT_KINDS`] names, or a name longer than [`MAX_KIND_BYTES`] is invalid.
#[must_use]
pub fn classify_accepts(value: &Value) -> AcceptsLine {
    if value.get("kind").and_then(Value::as_str) != Some("accepts") {
        return AcceptsLine::NotAccepts;
    }
    let Some(object) = value.as_object() else {
        return AcceptsLine::Invalid;
    };
    if object.len() != 2 || !object.contains_key("kinds") {
        return AcceptsLine::Invalid;
    }
    let Some(kinds) = object.get("kinds").and_then(Value::as_array) else {
        return AcceptsLine::Invalid;
    };
    if kinds.is_empty() || kinds.len() > MAX_ACCEPT_KINDS {
        return AcceptsLine::Invalid;
    }
    let mut names = Vec::with_capacity(kinds.len());
    for kind in kinds {
        let Some(name) = kind.as_str() else {
            return AcceptsLine::Invalid;
        };
        if name.is_empty()
            || name.len() > MAX_KIND_BYTES
            || name.bytes().any(|byte| byte.is_ascii_whitespace())
        {
            return AcceptsLine::Invalid;
        }
        names.push(name.to_string());
    }
    AcceptsLine::Valid(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_diag() -> Value {
        json!({
            "editor": null,
            "lua": {"errors": []},
            "build": {"diagnostics": []}
        })
    }

    fn lua_error(message: &str) -> Value {
        json!({
            "editor": null,
            "lua": {"errors": [{
                "mod": "game",
                "call": "update",
                "code": "lua_runtime",
                "message": message
            }]},
            "build": {"diagnostics": []}
        })
    }

    #[test]
    fn a_new_lua_error_produces_exactly_one_notification() {
        let mut watch = PushWatch::new();
        watch.subscribe(DIAGNOSTICS_LATEST_URI).expect("subscribe");
        let mut notifications = 0;
        if watch.observe(DIAGNOSTICS_LATEST_URI, &empty_diag(), 0) {
            notifications += 1;
        }
        if watch.observe(DIAGNOSTICS_LATEST_URI, &lua_error("nil index"), 0) {
            notifications += 1;
        }
        if watch.observe(DIAGNOSTICS_LATEST_URI, &lua_error("nil index"), 999) {
            notifications += 1;
        }
        if watch.observe(DIAGNOSTICS_LATEST_URI, &lua_error("nil index"), 1000) {
            notifications += 1;
        }
        if watch.observe(DIAGNOSTICS_LATEST_URI, &lua_error("nil index"), 2500) {
            notifications += 1;
        }
        assert_eq!(notifications, 1);
    }

    #[test]
    fn nothing_changed_produces_no_notification() {
        let mut watch = PushWatch::new();
        watch.subscribe(DIAGNOSTICS_LATEST_URI).expect("subscribe");
        let body = empty_diag();
        for now in [0, 1, 1000, 5000, 10_000] {
            assert!(
                !watch.observe(DIAGNOSTICS_LATEST_URI, &body, now),
                "notified at {now}"
            );
        }
    }

    #[test]
    fn a_burst_notifies_once_after_the_quiet_window() {
        let mut watch = PushWatch::new();
        watch.subscribe(DIAGNOSTICS_LATEST_URI).expect("subscribe");
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &empty_diag(), 0));
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &lua_error("a"), 0));
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &lua_error("b"), 200));
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &lua_error("b"), 400));
        // "b" became pending at t=200, so the quiet window ends at t=1200.
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &lua_error("b"), 1199));
        assert!(watch.observe(DIAGNOSTICS_LATEST_URI, &lua_error("b"), 1200));
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &lua_error("b"), 2400));
    }

    #[test]
    fn unsubscribe_and_unknown_uris_do_not_notify() {
        let mut watch = PushWatch::new();
        assert_eq!(
            watch.subscribe("regia://project"),
            Err(PushError::NotSubscribable)
        );
        watch.subscribe(DIAGNOSTICS_LATEST_URI).expect("subscribe");
        watch.unsubscribe(DIAGNOSTICS_LATEST_URI).expect("unsubscribe");
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &lua_error("x"), 0));
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &lua_error("x"), 1000));
        assert!(watch.unsubscribe(LOGS_RECENT_URI).is_ok());
    }

    #[test]
    fn an_info_log_does_not_notify_and_an_error_log_does() {
        let mut watch = PushWatch::new();
        watch.subscribe(LOGS_RECENT_URI).expect("subscribe");
        let info = json!({"records": [{"seq": 1, "level": "info", "message": "ready"}]});
        let error = json!({"records": [
            {"seq": 1, "level": "info", "message": "ready"},
            {"seq": 2, "level": "error", "message": "boom"}
        ]});
        assert!(!watch.observe(LOGS_RECENT_URI, &info, 0));
        assert!(!watch.observe(LOGS_RECENT_URI, &info, 5000));
        assert!(!watch.observe(LOGS_RECENT_URI, &error, 5000));
        assert!(watch.observe(LOGS_RECENT_URI, &error, 6000));
        assert!(!watch.observe(LOGS_RECENT_URI, &error, 7000));
    }

    #[test]
    fn a_warning_diagnostic_does_not_notify() {
        let mut watch = PushWatch::new();
        watch.subscribe(DIAGNOSTICS_LATEST_URI).expect("subscribe");
        let warning = json!({
            "editor": null,
            "lua": {"errors": []},
            "build": {"diagnostics": [{
                "level": "warning",
                "message": "unused",
                "file": "src/lib.rs",
                "line": 3
            }]}
        });
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &empty_diag(), 0));
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &warning, 0));
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &warning, 1000));
    }

    #[test]
    fn gpu_counters_do_not_notify_and_a_suspect_does() {
        let mut watch = PushWatch::new();
        watch.subscribe(DIAGNOSTICS_LATEST_URI).expect("subscribe");
        let counters = json!({
            "editor": {"gpu": {"submitted": 1, "completed": 1, "suspects": []}, "status": "ok"},
            "lua": {"errors": []},
            "build": {"diagnostics": []}
        });
        let later = json!({
            "editor": {"gpu": {"submitted": 9, "completed": 8, "suspects": []}, "status": "ok"},
            "lua": {"errors": []},
            "build": {"diagnostics": []}
        });
        let suspect = json!({
            "editor": {"gpu": {"submitted": 9, "completed": 8, "suspects": ["ssao"]}, "status": "ok"},
            "lua": {"errors": []},
            "build": {"diagnostics": []}
        });
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &counters, 0));
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &later, 0));
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &later, 1000));
        assert!(!watch.observe(DIAGNOSTICS_LATEST_URI, &suspect, 1000));
        assert!(watch.observe(DIAGNOSTICS_LATEST_URI, &suspect, 2000));
    }

    #[test]
    fn the_child_line_names_the_first_lua_error() {
        let line = child_diagnostics_line(&lua_error("nil index")).expect("line");
        assert_eq!(line["kind"], "diagnostics");
        assert_eq!(line["errors"], 1);
        assert_eq!(line["first"]["message"], "nil index");
        assert_eq!(line["first"]["file"], Value::Null);
        assert!(child_diagnostics_line(&empty_diag()).is_none());
    }

    #[test]
    fn a_build_error_keeps_file_and_line() {
        let body = json!({
            "editor": null,
            "lua": {"errors": []},
            "build": {"diagnostics": [
                build_diagnostic_value("error", "cannot find type `Mover`", Some("src/lib.rs"), Some(12))
            ]}
        });
        let line = child_diagnostics_line(&body).expect("line");
        assert_eq!(line["first"]["file"], "src/lib.rs");
        assert_eq!(line["first"]["line"], 12);
        assert_eq!(line["errors"], 1);
    }

    #[test]
    fn accepts_lines_follow_the_field_rules() {
        let ok = json!({"kind": "accepts", "kinds": ["diagnostics", "other"]});
        assert_eq!(
            classify_accepts(&ok),
            AcceptsLine::Valid(vec!["diagnostics".into(), "other".into()])
        );
        assert_eq!(
            classify_accepts(&json!({"kind": "message", "text": "hi"})),
            AcceptsLine::NotAccepts
        );
        assert_eq!(
            classify_accepts(&json!({"kind": "accepts", "kinds": ["diagnostics"], "extra": 1})),
            AcceptsLine::Invalid
        );
        assert_eq!(
            classify_accepts(&json!({"kind": "accepts", "kinds": []})),
            AcceptsLine::Invalid
        );
        assert_eq!(
            classify_accepts(&json!({"kind": "accepts", "kinds": ["has space"]})),
            AcceptsLine::Invalid
        );
        assert_eq!(
            classify_accepts(&json!({"kind": "accepts", "kinds": ["123456789012345678901234567890123"]})),
            AcceptsLine::Invalid
        );
        let mut many = Vec::new();
        for index in 0..33 {
            many.push(format!("k{index}"));
        }
        assert_eq!(
            classify_accepts(&json!({"kind": "accepts", "kinds": many})),
            AcceptsLine::Invalid
        );
    }

    #[test]
    fn the_legacy_scheme_is_the_same_resource() {
        assert_eq!(
            parse_push_resource("ferrite://diagnostics/latest"),
            Some(PushResource::Diagnostics)
        );
        assert_eq!(
            parse_push_resource("ferrite://logs/recent"),
            Some(PushResource::Logs)
        );
    }
}
