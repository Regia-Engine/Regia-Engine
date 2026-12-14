// SPDX-License-Identifier: MPL-2.0
#![cfg(test)]

use super::crashes::classify;
use super::*;
use serde_json::json;

#[test]
fn crashes_group_across_addresses_hashes_and_frame_indices_but_not_versions() {
    let bundles = ["1: 0x123 regia_game::tick::h1234567890 at src/a.rs:8", "FRAME #9) 0X999 regia_game::tick::habcdef1234 at src/a.rs:90"]
        .map(|frame| json!({"name":"bundle", "files":{"panic.txt":"index out of bounds: len 5 index 9", "backtrace.txt":format!("0: std::panicking::begin\n{frame}"), "build.toml":"version = \"1.0\""}}));
    let result = crash_bundles(&json!(bundles)).expect("triage");
    assert_eq!(result["groups"].as_array().expect("groups").len(), 1);
    assert_eq!(result["groups"][0]["count"], 2);
    assert_eq!(result["reports"][0]["panic_kind"], "index-out-of-bounds");
    let mut changed = json!(bundles);
    changed[1]["files"]["build.toml"] = json!("version = \"2.0\"");
    assert_eq!(
        crash_bundles(&changed).expect("triage")["groups"]
            .as_array()
            .expect("groups")
            .len(),
        2
    );
}

#[test]
fn crash_json_runtime_fallback_missing_and_privacy() {
    let result = crash_bundles(&json!([{"name":"x", "files":{"crash.json":json!({"panic":"called Option::unwrap() on a None value", "backtrace":["0: core::panic", "1: game::render"], "build":{"version":"3"}}).to_string()}}])).expect("triage");
    assert_eq!(result["reports"][0]["panic_kind"], "unwrap-none");
    assert_eq!(result["reports"][0]["top_frame"], "1: game::render");
    assert!(
        result["reports"][0]["missing"]
            .as_array()
            .expect("missing")
            .contains(&json!("system"))
    );
    assert_eq!(classify("attempt to divide by zero"), "divide-by-zero");
    assert_eq!(classify("memory allocation of 900 bytes failed"), "out-of-memory");
    assert_eq!(classify(""), "unknown");
}

#[test]
fn player_reports_every_dead_rule_and_raw_merged_hits() {
    let result = player_bytes(
        b"prefix--debugsuffix",
        b"--debug\0--console",
        &["--debug".into(), "--console".into(), "--renamed".into()],
    )
    .expect("check");
    assert_eq!(result["forbidden_hits"], json!([0]));
    assert_eq!(result["dead_rules"], json!([2]));
    assert_eq!(result["ok"], false);
    assert_eq!(
        player_bytes(b"player", b"dev", &[]).expect_err("empty"),
        "player_rules_invalid"
    );
}

#[test]
fn all_panic_kinds_have_deterministic_precedence() {
    for (message, kind) in [
        ("assertion failed: divide by zero", "divide-by-zero"),
        ("called Result::unwrap() on Err", "unwrap-err"),
        ("expect(foo)", "expect-failed"),
        ("assertion failed", "assert-failed"),
        ("thread overflowed its stack", "stack-overflow"),
        ("attempt to add with overflow", "overflow"),
        ("already borrowed: RefCell", "already-borrowed"),
        ("lock poisoned", "poisoned-lock"),
        ("not yet implemented", "not-implemented"),
        ("entered unreachable code", "unreachable"),
        ("aborted", "abort"),
        ("thread 'main' panicked at custom.rs", "explicit-panic"),
        ("custom failure", "other"),
    ] {
        assert_eq!(classify(message), kind, "{message}");
    }
}

#[test]
fn crash_protocol_dispatch_uses_the_same_grouping() {
    let mut app = regia_app::prelude::App::new();
    let reply = crate::dispatch::call_local(
        app.world_mut(),
        "logs.triage",
        json!({"mode":"crashes","bundles":[{"name":"a","files":{"panic.txt":"stack overflow"}}]}),
        None,
    );
    match reply {
        crate::dispatch::LocalReply::Done(Ok(value)) => {
            assert_eq!(value["reports"][0]["panic_kind"], "stack-overflow")
        }
        other => panic!("unexpected reply {other:?}"),
    }
}

#[test]
fn custom_project_marker_prefers_game_code_over_a_dependency() {
    let result = crate::log_triage::triage(&json!({"mode":"crashes", "project_markers":["my_game::"], "bundles":[{"name":"x","files":{"panic.txt":"custom failure", "backtrace.txt":"0: std::panic\n1: dependency::work\n2: my_game::render"}}]})).expect("triage");
    assert_eq!(result["reports"][0]["top_frame"], "2: my_game::render");
}

#[test]
fn native_regia_report_sections_keep_build_gpu_and_logs() {
    let report = crash_bundles(&json!([{"name":"native","files":{"crash-123.txt":"Regia Engine crash report\n\npanic: assertion failed\nlocation: src/game.rs:1\n\nbuild:\n  version: 1.2.3\n  git: abcdef\n\nsystem:\n  os: Linux\n  gpu: Test GPU\n\nruntime:\n  frame: 1\n\nbacktrace:\n0: std::panic\n1: regia_game::tick\n\nrecent logs (last 200):\nERROR asset load failed\n"}}])).expect("report");
    assert_eq!(report["reports"][0]["version"], "1.2.3");
    assert_eq!(report["reports"][0]["gpu"], "Test GPU");
    assert_eq!(report["reports"][0]["log_lines"], 1);
    assert_eq!(report["reports"][0]["panic_message"], "assertion failed");
}

#[test]
fn dedupe_normalizes_number_tokens_and_preserves_identifiers() {
    let one = json!({"name":"a", "files":{"panic.txt":"custom failure", "backtrace.txt":"1: regia_game::dispatch::<7>::unit42"}});
    let mut two = one.clone();
    two["files"]["backtrace.txt"] = json!("2: regia_game::dispatch::<99>::unit42");
    assert_eq!(
        crash_bundles(&json!([one, two])).expect("groups")["groups"][0]["count"],
        2
    );
}

#[test]
fn crash_output_scrubs_panic_frames_system_and_bundle_names() {
    let result = crash_bundles(&json!([{"name":"user@example.com","files":{"panic.txt":"custom failure for user@example.com", "backtrace.txt":"1: regia_game::tick at /home/private/game.rs:12", "system.json":"{\"gpu\":\"user@example.com\"}"}}])).expect("triage");
    let text = result.to_string();
    assert!(
        !text.contains("user@example.com"),
        "report strings must be scrubbed"
    );
}

#[test]
fn player_protocol_scans_raw_files_and_reports_dead_rule_indices() {
    let root = regia_test_utils::unique_temp_dir("player-proof-protocol");
    let player = root.join("player");
    let dev = root.join("dev");
    std::fs::write(&player, b"clean player bytes").expect("player");
    std::fs::write(&dev, b"merged--dev-consoleandmore").expect("dev");
    let result = crate::package_parity_proof(
        &json!({"mode":"player","player_bin":player,"dev_bin":dev,"rules":["--dev-console","--dead-rule"]}),
    )
    .expect("proof");
    assert_eq!(result["ok"], false);
    assert_eq!(result["dead_rules"], json!([1]));
    assert_eq!(result["forbidden_hits"], json!([]));
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn player_protocol_refuses_nonregular_files_before_reading() {
    let root = regia_test_utils::unique_temp_dir("player-proof-directory");
    let error = crate::package_parity_proof(
        &json!({"mode":"player","player_bin":root,"dev_bin":root,"rules":["--dev"]}),
    )
    .expect_err("directory");
    assert_eq!(error.data.expect("data")["code"], "parity_bad_params");
    assert!(player_bytes(b"", b"", &["same".into(), "same".into()]).is_err());
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn frame_index_prefix_does_not_strip_a_framework_identifier() {
    let result = crash_bundles(
        &json!([{"name":"x","files":{"panic.txt":"custom failure","backtrace.txt":"framework::tick"}}]),
    )
    .expect("triage");
    assert_eq!(
        result["reports"][0]["dedupe_key"],
        "other@framework::tick@unknown"
    );
}

#[test]
fn project_markers_do_not_promote_runtime_generic_frames() {
    let result = crate::log_triage::triage(&json!({
        "mode":"crashes", "project_markers":["my_game::"],
        "bundles":[{"name":"x","files":{
            "panic.txt":"custom failure",
            "backtrace.txt":"0: std::panicking::begin_panic::<my_game::Error>\n1: dependency::work\n2: my_game::tick"
        }}]
    })).expect("triage");
    assert_eq!(result["reports"][0]["top_frame"], "2: my_game::tick");
}

#[test]
fn project_markers_skip_runtime_trait_impls_on_project_generics() {
    let frames = [
        "0: std::panicking::begin_panic_handler",
        "1: <alloc::vec::Vec<my_game::Item> as core::ops::index::Index<usize>>::index",
        "2: <&mut core::slice::Iter<my_game::Item> as core::iter::Iterator>::next",
        "3: my_game::tick",
    ];
    let result = crate::log_triage::triage(&json!({
        "mode":"crashes", "project_markers":["my_game::"],
        "bundles":[{"name":"x","files":{
            "panic.txt":"index out of bounds: the len is 1 but the index is 3",
            "backtrace.txt":frames.join("\n")
        }}]
    }))
    .expect("triage");
    assert_eq!(result["reports"][0]["top_frame"], "3: my_game::tick");
    let impl_on_game_type = crate::log_triage::triage(&json!({
        "mode":"crashes", "project_markers":["my_game::"],
        "bundles":[{"name":"x","files":{
            "panic.txt":"custom failure",
            "backtrace.txt":"0: core::panicking::panic\n1: <my_game::Item as core::fmt::Debug>::fmt\n2: my_game::tick"
        }}]
    }))
    .expect("triage");
    assert_eq!(
        impl_on_game_type["reports"][0]["top_frame"],
        "1: <my_game::Item as core::fmt::Debug>::fmt"
    );
}

#[test]
fn named_panic_files_win_over_unrelated_json_messages() {
    let result = crash_bundles(&json!([{"name":"qa","files":{
        "notes.json":json!({"message":"uploaded from QA"}).to_string(),
        "panic.txt":"index out of bounds: the len is 1 but the index is 3",
        "backtrace.txt":"0: std::panicking::begin\n1: regia_game::tick"
    }}]))
    .expect("triage");
    assert_eq!(result["reports"][0]["panic_kind"], "index-out-of-bounds");
    assert_eq!(
        result["reports"][0]["panic_message"],
        "index out of bounds: the len is 1 but the index is 3"
    );
    let named_json = crash_bundles(&json!([{"name":"qa","files":{
        "a-notes.json":json!({"panic":"uploaded from QA"}).to_string(),
        "panic.json":json!({"message":"attempt to divide by zero"}).to_string(),
        "backtrace.txt":"1: regia_game::tick"
    }}]))
    .expect("triage");
    assert_eq!(named_json["reports"][0]["panic_kind"], "divide-by-zero");
    let sectioned = crash_bundles(&json!([{"name":"native","files":{
        "summary.json":json!({"message":"session summary"}).to_string(),
        "crash-1.txt":"Regia Engine crash report\n\npanic: assertion failed\n\nbacktrace:\n0: std::panic\n1: regia_game::tick\n"
    }}]))
    .expect("triage");
    assert_eq!(sectioned["reports"][0]["panic_message"], "assertion failed");
    let fallback = crash_bundles(&json!([{"name":"json-only","files":{
        "report.json":json!({"panic":"stack overflow","backtrace":["1: regia_game::tick"]}).to_string()
    }}]))
    .expect("triage");
    assert_eq!(fallback["reports"][0]["panic_kind"], "stack-overflow");
}

#[test]
fn json_crash_files_named_crash_dash_are_read_as_json_not_raw_text() {
    let result = crash_bundles(&json!([{"name":"crash-9.json","files":{
        "crash-9.json":json!({
            "panic":"attempt to divide by zero",
            "backtrace":["0: std::panicking::begin","1: regia_game::tick"],
            "build":{"version":"1.2.3"}
        }).to_string()
    }}]))
    .expect("triage");
    let report = &result["reports"][0];
    assert_eq!(report["panic_kind"], "divide-by-zero");
    assert_eq!(report["panic_message"], "attempt to divide by zero");
    assert_eq!(report["top_frame"], "1: regia_game::tick");
    assert_eq!(report["version"], "1.2.3");
}

#[test]
fn named_json_without_panic_fields_does_not_hide_the_other_named_file() {
    let panic_json = json!({
        "panic":"index out of bounds: the len is 1 but the index is 3",
        "backtrace":["0: std::panicking::begin","1: regia_game::tick"]
    })
    .to_string();
    let result = crash_bundles(&json!([{"name":"bundle-1","files":{
        "crash.json":json!({"id":"bundle-1"}).to_string(),
        "panic.json":panic_json
    }}]))
    .expect("triage");
    let report = &result["reports"][0];
    assert_eq!(report["panic_kind"], "index-out-of-bounds");
    assert_eq!(
        report["panic_message"],
        "index out of bounds: the len is 1 but the index is 3"
    );
    assert_eq!(report["top_frame"], "1: regia_game::tick");

    // Field-less panic.json: crash.json carries the panic.
    let swapped = crash_bundles(&json!([{"name":"bundle-2","files":{
        "crash.json":json!({"message":"attempt to divide by zero","stack":["1: regia_game::tick"]}).to_string(),
        "panic.json":json!({"id":"bundle-2"}).to_string()
    }}]))
    .expect("triage");
    assert_eq!(swapped["reports"][0]["panic_kind"], "divide-by-zero");
    assert_eq!(swapped["reports"][0]["top_frame"], "1: regia_game::tick");

    // Both carry a panic field: panic.json wins over crash.json regardless of path order.
    let both = crash_bundles(&json!([{"name":"bundle-3","files":{
        "a/crash.json":json!({"error":"stack overflow","backtrace":["1: regia_game::draw"]}).to_string(),
        "b/panic.json":json!({"msg":"attempt to divide by zero","backtrace":["1: regia_game::tick"]}).to_string()
    }}]))
    .expect("triage");
    assert_eq!(both["reports"][0]["panic_kind"], "divide-by-zero");
    assert_eq!(both["reports"][0]["top_frame"], "1: regia_game::tick");

    // A null or empty panic field is not a panic: the next named file is read.
    let null_field = crash_bundles(&json!([{"name":"bundle-4","files":{
        "crash.json":json!({"panic":"stack overflow","backtrace":["1: regia_game::draw"]}).to_string(),
        "panic.json":json!({"panic":null,"message":""}).to_string()
    }}]))
    .expect("triage");
    assert_eq!(null_field["reports"][0]["panic_kind"], "stack-overflow");
    assert_eq!(null_field["reports"][0]["top_frame"], "1: regia_game::draw");
}
