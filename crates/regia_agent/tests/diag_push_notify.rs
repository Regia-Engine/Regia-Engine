// SPDX-License-Identifier: MPL-2.0
//! Integration coverage for diagnostics push (spec 146 § 10, ADR-16399).
//!
//! The clock is the `now_ms` argument. A new Lua error notifies once after the quiet
//! window, and an unchanged body never notifies.

use regia_agent::diag_push::{DIAGNOSTICS_LATEST_URI, PushWatch};
use serde_json::json;

fn empty_diag() -> serde_json::Value {
    json!({
        "editor": null,
        "lua": {"errors": []},
        "build": {"diagnostics": []}
    })
}

fn lua_error() -> serde_json::Value {
    json!({
        "editor": null,
        "lua": {"errors": [{
            "mod": "game",
            "call": "update",
            "code": "lua_runtime",
            "message": "nil index"
        }]},
        "build": {"diagnostics": []}
    })
}

#[test]
fn a_new_lua_error_produces_exactly_one_notification() {
    let mut watch = PushWatch::new();
    watch
        .subscribe(DIAGNOSTICS_LATEST_URI)
        .expect("diagnostics resource subscribes");
    let samples = [
        (empty_diag(), 0),
        (lua_error(), 0),
        (lua_error(), 999),
        (lua_error(), 1000),
        (lua_error(), 5000),
    ];
    let mut notifications = 0;
    for (body, now_ms) in samples {
        if watch.observe(DIAGNOSTICS_LATEST_URI, &body, now_ms) {
            notifications += 1;
        }
    }
    assert_eq!(notifications, 1);
}

#[test]
fn nothing_changed_produces_no_notification() {
    let mut watch = PushWatch::new();
    watch
        .subscribe(DIAGNOSTICS_LATEST_URI)
        .expect("diagnostics resource subscribes");
    let body = empty_diag();
    for now_ms in [0_u64, 1000, 2000, 10_000] {
        assert!(
            !watch.observe(DIAGNOSTICS_LATEST_URI, &body, now_ms),
            "unchanged body notified at {now_ms}"
        );
    }
}
