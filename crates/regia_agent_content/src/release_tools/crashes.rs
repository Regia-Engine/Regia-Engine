// SPDX-License-Identifier: MPL-2.0
//! Crash classification and grouping for offline crash bundles (ADR-11298).
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) fn classify(message: &str) -> &'static str {
    let m = message.to_ascii_lowercase();
    if m.trim().is_empty() {
        return "unknown";
    }
    for (kind, needles) in [
        (
            "divide-by-zero",
            &["divide by zero", "dividing by zero", "division by zero"][..],
        ),
        ("index-out-of-bounds", &["index out of bounds", "slice index"]),
        ("unwrap-none", &["option::unwrap", "option::expect"]),
        ("unwrap-err", &["result::unwrap", "result::expect"]),
        ("expect-failed", &["expect("]),
        ("assert-failed", &["assertion", "debug_assert"]),
        (
            "stack-overflow",
            &["stack overflow", "overflowed its stack", "overflowed the stack"],
        ),
        (
            "out-of-memory",
            &["out of memory", "memory allocation of", "capacity overflow"],
        ),
        ("overflow", &["overflowed", "with overflow"]),
        ("already-borrowed", &["already borrowed", "refcell"]),
        ("poisoned-lock", &["poisoned", "mutex"]),
        (
            "not-implemented",
            &["not implemented", "unimplemented", "not yet implemented"],
        ),
        ("unreachable", &["entered unreachable", "unreachable code"]),
        ("abort", &["abort"]),
    ] {
        if needles.iter().any(|s| m.contains(s)) {
            return kind;
        }
    }
    if m.contains("panicked") {
        "explicit-panic"
    } else {
        "other"
    }
}

fn symbol(frame: &str) -> String {
    let mut f = frame.trim();
    if f.get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("frame"))
        && f.as_bytes()
            .get(5)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'#' || b.is_ascii_digit())
    {
        f = f[5..].trim_start();
    }
    let indexed = f.strip_prefix('#').unwrap_or(f);
    let digits = indexed.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0
        && indexed
            .as_bytes()
            .get(digits)
            .is_some_and(|b| b":.)-".contains(b))
    {
        f = indexed[digits + 1..].trim_start();
    }
    f = f
        .split(" at ")
        .next()
        .unwrap_or(f)
        .split(" (")
        .next()
        .unwrap_or(f);
    let mut out = Vec::new();
    for word in f.split_whitespace() {
        if word.starts_with("0x") || word.starts_with("0X") || word == "-" {
            continue;
        }
        let word = word
            .rsplit_once("::h")
            .filter(|(_, h)| h.len() >= 8 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .map_or(word, |(s, _)| s);
        if word.bytes().all(|b| b.is_ascii_digit()) {
            out.push("#".to_owned());
        } else {
            let mut chars = word.chars().peekable();
            let mut normalized = String::new();
            while let Some(ch) = chars.next() {
                if ch.is_ascii_digit() {
                    let mut digits = String::from(ch);
                    while chars.peek().is_some_and(char::is_ascii_digit) {
                        if let Some(next) = chars.next() {
                            digits.push(next);
                        }
                    }
                    let identifier = |c: char| c.is_ascii_alphanumeric() || c == '_';
                    if normalized.chars().last().is_some_and(identifier)
                        || chars.peek().copied().is_some_and(identifier)
                    {
                        normalized.push_str(&digits);
                    } else {
                        normalized.push('#');
                    }
                } else {
                    normalized.push(ch.to_ascii_lowercase());
                }
            }
            out.push(normalized);
        }
    }
    if out.is_empty() {
        "unknown".into()
    } else {
        out.join(" ")
    }
}

// A runtime frame belongs to the standard library or the C runtime. Demangled trait impls on
// runtime types start with `<`, optional `&`/`&mut`/`dyn`, then the runtime path, as in
// `<alloc::vec::Vec<my_game::Item> as core::ops::index::Index<usize>>::index`; they stay runtime
// even when a generic argument names project code.
fn runtime_frame(frame: &str) -> bool {
    let mut normalized = symbol(frame);
    loop {
        let trimmed = normalized
            .strip_prefix('<')
            .or_else(|| normalized.strip_prefix('&'))
            .or_else(|| normalized.strip_prefix("mut "))
            .or_else(|| normalized.strip_prefix("dyn "))
            .map(str::to_owned);
        match trimmed {
            Some(rest) => normalized = rest,
            None => break,
        }
    }
    [
        "std::",
        "core::",
        "alloc::",
        "__rust",
        "__libc",
        "rust_begin_unwind",
        "_start",
    ]
    .iter()
    .any(|prefix| normalized.starts_with(prefix))
}

fn top(frames: &[String], markers: &[String]) -> String {
    frames
        .iter()
        .find(|frame| !runtime_frame(frame) && markers.iter().any(|marker| symbol(frame).contains(marker)))
        .or_else(|| frames.iter().find(|frame| !runtime_frame(frame)))
        .or_else(|| frames.first())
        .cloned()
        .unwrap_or_else(|| "unknown".into())
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn member(files: &BTreeMap<String, String>, names: &[&str]) -> String {
    files
        .iter()
        .find(|(p, _)| names.contains(&p.rsplit('/').next().unwrap_or(p).to_ascii_lowercase().as_str()))
        .map(|(_, s)| s.clone())
        .unwrap_or_default()
}

/// Keys that hold the panic text in a named crash JSON file, in lookup order.
const PANIC_KEYS: [&str; 4] = ["panic", "message", "msg", "error"];

/// The first JSON object among the named crash files with non-empty text in a `PANIC_KEYS` field.
/// Names are tried in order (`panic.json`, then `crash.json`), and within a name in path order, so
/// a field-less metadata object such as `crash.json` `{"id": ...}` never hides a `panic.json`.
fn named_crash_json(files: &BTreeMap<String, String>) -> Option<Value> {
    ["panic.json", "crash.json"].iter().find_map(|name| {
        files
            .iter()
            .filter(|(p, _)| p.rsplit('/').next().unwrap_or(p).eq_ignore_ascii_case(name))
            .filter_map(|(_, s)| serde_json::from_str::<Value>(s).ok())
            .find(|v| v.is_object() && !panic_field(v).is_empty())
    })
}

/// The text of the first `PANIC_KEYS` field that holds a string or string array; empty if none.
fn panic_field(value: &Value) -> String {
    PANIC_KEYS
        .iter()
        .map(|key| text(&value[*key]))
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

/// Analyze text bundles `{name, files: {relative_name: text}}` into deterministic reports and groups.
/// JSON crash files, panic/backtrace/build files and Regia's sectioned crash text are accepted.
/// Missing fields are explicit, never a successful crash diagnosis. Outputs use the report scrubber.
///
/// # Errors
/// `logs_triage_input` for invalid bundles; `logs_triage_limit` above 64 MiB or 4096 members;
/// `logs_triage_empty` when no bundles are supplied.
#[tracing::instrument(skip_all)]
pub fn crash_bundles(bundles: &Value) -> Result<Value, &'static str> {
    with_markers(bundles, &["regia".into()])
}

#[doc(hidden)]
pub fn with_markers(bundles: &Value, markers: &[String]) -> Result<Value, &'static str> {
    if markers.is_empty() || markers.len() > 64 || markers.iter().any(|m| m.is_empty() || m.len() > 256) {
        return Err("logs_triage_input");
    }
    let markers: Vec<_> = markers.iter().map(|m| m.to_ascii_lowercase()).collect();
    let bundles = bundles.as_array().ok_or("logs_triage_input")?;
    if bundles.is_empty() {
        return Err("logs_triage_empty");
    }
    let mut total = 0usize;
    let mut entries = 0usize;
    let mut reports = Vec::new();
    for bundle in bundles {
        let name = bundle["name"].as_str().ok_or("logs_triage_input")?;
        let raw = bundle["files"].as_object().ok_or("logs_triage_input")?;
        let mut files = BTreeMap::new();
        for (path, data) in raw {
            if !super::super::log_triage::safe_path(path) {
                return Err("logs_triage_path");
            }
            let content = if let Some(s) = data.as_str() {
                s.to_owned()
            } else {
                let bytes: Vec<u8> =
                    serde_json::from_value(data["bytes"].clone()).map_err(|_| "logs_triage_input")?;
                String::from_utf8_lossy(&bytes).into_owned()
            };
            total = total.saturating_add(path.len()).saturating_add(content.len());
            entries = entries.saturating_add(1);
            if total > 64 * 1024 * 1024 || entries > 4096 {
                return Err("logs_triage_limit");
            }
            files.insert(path.clone(), content);
        }
        // The named crash files describe the crash; any other JSON in the folder (summaries, notes,
        // upload metadata) is only a fallback, so a stray `message` key never replaces the panic.
        let named = named_crash_json(&files);
        let structured = named.clone().unwrap_or_else(|| {
            files
                .values()
                .filter_map(|s| serde_json::from_str::<Value>(s).ok())
                .find(|v| v.get("panic").is_some() || v.get("message").is_some())
                .unwrap_or(Value::Null)
        });
        let mut panic = named.as_ref().map(panic_field).unwrap_or_default();
        if panic.is_empty() {
            panic = member(
                &files,
                &["panic.txt", "panic.log", "message.txt", "crash.txt", "crash.log"],
            );
        }
        // Sectioned `crash-*` text only: a `crash-*` member holding a JSON object is read through
        // `structured` below, not as raw text.
        if panic.is_empty() {
            panic = files
                .iter()
                .find(|(p, s)| {
                    p.rsplit('/')
                        .next()
                        .is_some_and(|name| name.starts_with("crash-"))
                        && !serde_json::from_str::<Value>(s).is_ok_and(|v| v.is_object())
                })
                .map(|(_, s)| s.clone())
                .unwrap_or_default();
        }
        if panic.is_empty() {
            panic = text(&structured["panic"]);
        }
        if panic.is_empty() {
            panic = text(&structured["message"]);
        }
        let mut backtrace = text(&structured["backtrace"]);
        if backtrace.is_empty() {
            backtrace = text(&structured["stack"]);
        }
        if backtrace.is_empty() {
            backtrace = text(&structured["frames"]);
        }
        if backtrace.is_empty() {
            backtrace = member(
                &files,
                &[
                    "backtrace.txt",
                    "backtrace.log",
                    "backtrace.json",
                    "stacktrace.txt",
                    "stack_trace.txt",
                    "trace.txt",
                    "trace.log",
                ],
            );
        }
        let sectioned = panic.clone();
        if let Some((before, after)) = panic.split_once("backtrace:\n") {
            backtrace = after.split("recent logs").next().unwrap_or(after).to_owned();
            panic = before
                .lines()
                .find_map(|l| l.strip_prefix("panic: "))
                .unwrap_or(before)
                .to_owned();
        }
        if let Ok(value) = serde_json::from_str::<Value>(&backtrace) {
            let nested = if value.is_array() {
                &value
            } else {
                ["backtrace", "frames", "stack", "trace"]
                    .iter()
                    .find_map(|key| value.get(*key))
                    .unwrap_or(&Value::Null)
            };
            let decoded = text(nested);
            if !decoded.is_empty() {
                backtrace = decoded;
            }
        }
        let frames: Vec<_> = backtrace
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with("at "))
            .map(str::to_owned)
            .collect();
        let top_frame = top(&frames, &markers);
        let build_text = member(
            &files,
            &[
                "build.toml",
                "build.txt",
                "build.cfg",
                "build.info",
                "version.txt",
            ],
        );
        let mut version = structured["build"]["version"].as_str().unwrap_or("").to_owned();
        if version.is_empty() {
            version = sectioned
                .lines()
                .find_map(|line| line.trim().strip_prefix("version: "))
                .unwrap_or("")
                .to_owned();
        }
        if version.is_empty() {
            version = build_text
                .lines()
                .find_map(|line| {
                    line.split_once('=')
                        .filter(|(k, _)| k.trim() == "version")
                        .map(|(_, v)| v.trim().trim_matches(['\'', '"']).to_owned())
                })
                .unwrap_or_else(|| "unknown".into());
        }
        let system_text = member(&files, &["system.json", "sysinfo.json", "system.txt"]);
        let mut system = if structured["system"].is_object() {
            structured["system"].clone()
        } else {
            serde_json::from_str(&system_text).unwrap_or(Value::Null)
        };
        if system.is_null() && sectioned.contains("\nsystem:\n") {
            let mut fields = serde_json::Map::new();
            if let Some((_, body)) = sectioned.split_once("\nsystem:\n") {
                for line in body.lines().take_while(|line| !line.trim().is_empty()) {
                    if let Some((key, value)) = line.trim().split_once(": ") {
                        fields.insert(key.into(), json!(value));
                    }
                }
            }
            if !fields.is_empty() {
                system = Value::Object(fields);
            }
        }
        if version == "unknown" {
            version = system["build"]["version"]
                .as_str()
                .or_else(|| system["host"]["version"].as_str())
                .or_else(|| structured["summary"]["host"]["version"].as_str())
                .unwrap_or("unknown")
                .to_owned();
        }
        let mut log_text = text(&structured["log"]);
        if let Some((_, body)) = sectioned.split_once("recent logs (") {
            log_text = body.split_once("\n").map_or("", |(_, text)| text).to_owned();
        }
        if log_text.is_empty() {
            log_text = text(&structured["log_tail"]);
        }
        if log_text.is_empty() {
            log_text = member(
                &files,
                &[
                    "log_tail.log",
                    "log_tail.txt",
                    "last_30s.log",
                    "tail.log",
                    "lastlines.log",
                    "last_events.jsonl",
                ],
            );
        }
        let log_lines = log_text.lines().count();
        let log_errors: Vec<_> = log_text
            .lines()
            .filter(|line| {
                ["ERROR", "PANIC", "FATAL", "panicked"]
                    .iter()
                    .any(|s| line.contains(s))
            })
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let gpu = system
            .get("gpus")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .unwrap_or(&Value::Null);
        let gpu_name = gpu["name"]
            .as_str()
            .or_else(|| system["gpu"].as_str())
            .unwrap_or("unknown");
        let driver = gpu["driver"]
            .as_str()
            .or_else(|| gpu["driver_version"].as_str())
            .or_else(|| system["driver"].as_str())
            .unwrap_or("unknown");
        let tier = ["data_tier", "tier", "quality_tier"]
            .iter()
            .find_map(|key| system[*key].as_str())
            .unwrap_or("unknown");
        let kind = classify(&panic);
        let key = format!("{kind}@{}@{version}", symbol(&top_frame));
        let mut missing = Vec::new();
        if panic.is_empty() {
            missing.push("panic");
        }
        if frames.is_empty() {
            missing.push("backtrace");
        }
        if log_text.is_empty() {
            missing.push("log");
        }
        if system.is_null() {
            missing.push("system");
        }
        if version == "unknown" {
            missing.push("build");
        }
        reports.push(json!({"name":name,"panic_kind":kind,"panic_message":panic.lines().next().unwrap_or(""),"top_frame":top_frame,"frames":frames,"version":version,"dedupe_key":key,"system":system,"gpu":gpu_name,"driver":driver,"tier":tier,"log_lines":log_lines,"log_errors":log_errors,"missing":missing}));
    }
    // Scrub before grouping so secrets and private paths cannot appear in keys or object names.
    for report in &mut reports {
        super::super::log_triage::scrub_value(report);
    }
    reports.sort_by(|a, b| {
        (a["dedupe_key"].as_str(), a["name"].as_str()).cmp(&(b["dedupe_key"].as_str(), b["name"].as_str()))
    });
    let mut grouped: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for report in &reports {
        grouped
            .entry(report["dedupe_key"].as_str().unwrap_or("unknown").into())
            .or_default()
            .push(report["name"].clone());
    }
    let mut groups: Vec<_> = grouped
        .into_iter()
        .map(|(key, names)| json!({"dedupe_key":key,"count":names.len(),"bundles":names}))
        .collect();
    groups.sort_by(|a, b| {
        b["count"]
            .as_u64()
            .cmp(&a["count"].as_u64())
            .then_with(|| a["dedupe_key"].as_str().cmp(&b["dedupe_key"].as_str()))
    });
    Ok(json!({"ok":true,"reports":reports,"groups":groups}))
}
