// SPDX-License-Identifier: MPL-2.0
//! Platform robustness (ADR-11031): `diagnostics.alloc_failures` (the allocation-failure hook and
//! its counters), `platform.inheritable_handles` (descriptors without close-on-exec) and
//! `render.device_recovery` / `render.set_device_recovery` (recreating a lost device).
//! Agent guides: `book/agents/alloc-failures.md`, `book/agents/inheritable-handles.md`,
//! `book/agents/device-recovery.md`.

use regia_app::prelude::*;
use regia_render::{DeviceRecovery, DeviceRecoveryHooks, DeviceRecoveryStatus};
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// `diagnostics.alloc_failures`: `{ hook_set, tracking_allocator, failures, handled, hook_calls,
/// last_size, last_align, largest_size, report }`.
#[doc(hidden)]
pub fn alloc_failures(_params: &Value) -> Result<Value, RpcError> {
    let stats = regia_core::memory::alloc_failures();
    Ok(json!({
        "hook_set": regia_core::memory::alloc_failure_hook_set(),
        "tracking_allocator": regia_core::memory::tracking_installed(),
        "failures": stats.failures,
        "handled": stats.handled,
        "hook_calls": stats.hook_calls,
        "last_size": stats.last_size,
        "last_align": stats.last_align,
        "largest_size": stats.largest_size,
        "report": regia_platform::crash::alloc_failure_report_path()
            .map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
    }))
}

/// `platform.inheritable_handles`: `{ supported, count, new_count, handles: [{ fd, target,
/// at_startup, kept }], sealed_total }`.
#[doc(hidden)]
pub fn inheritable_handles(_params: &Value) -> Result<Value, RpcError> {
    let handles = regia_platform::process::inheritable_handles().map_err(|error| {
        RpcError::new(
            crate::protocol::INTERNAL_ERROR,
            "inheritable_handles_unavailable",
            format!("the descriptor list could not be read: {error}"),
            "the process cannot read /proc/self/fd or /dev/fd (a sandbox); nothing was changed",
        )
    })?;
    let new_count = handles.iter().filter(|h| !h.at_startup && !h.kept).count();
    Ok(json!({
        "supported": regia_platform::process::supported(),
        "count": handles.len(),
        "new_count": new_count,
        "handles": handles,
        "sealed_total": regia_platform::process::sealed_total(),
    }))
}

fn status_json(world: &World) -> Value {
    let max = world
        .get_resource::<DeviceRecovery>()
        .map_or(0, |r| r.max_attempts);
    let status = world
        .get_resource::<DeviceRecoveryStatus>()
        .cloned()
        .unwrap_or_default();
    let (hooks, blockers, blocking) = world
        .get_resource::<DeviceRecoveryHooks>()
        .map(|h| (h.names(), h.blockers(), h.blocking(world)))
        .unwrap_or_default();
    // The runtime UI overlay's side (ADR-11054); null without `regia_ui`.
    let ui_overlay = world.get_resource::<regia_ui::SharedUiRenderer>().map(|shared| {
        let ui = shared.lock();
        json!({
            "keeps_images": ui.keeps_images_for_recovery(),
            "unrestorable_images": ui.unrestorable_images(),
            "device_resets": ui.device_resets(),
        })
    });
    json!({
        "max_attempts": max,
        "attempts": status.attempts,
        "recovered": status.recovered,
        "failed": status.failed,
        "device_lost": regia_render::device_lost(),
        "device_id": world.get_resource::<regia_render::RenderDevice>().map(regia_render::RenderDevice::device_id),
        "last_reason": status.last_reason,
        "last_failure": status.last_failure,
        "last_device_ids": status.last_device_ids.map(|(a, b)| json!([a, b])),
        "last_reset": status.last_reset,
        "last_needs_reload": status.last_needs_reload,
        "hooks": hooks,
        "blockers": blockers,
        "blocking": blocking,
        "ui_overlay": ui_overlay,
    })
}

/// `render.device_recovery`: the opt-in recovery's setting and record.
#[doc(hidden)]
pub fn device_recovery(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    Ok(status_json(world))
}

/// `render.set_device_recovery { max_attempts }`: how many losses are recovered (0 restores the
/// exit on the first loss). Answers like `render.device_recovery`.
#[doc(hidden)]
pub fn set_device_recovery(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    // Absent, wrong-typed and out-of-range values all refuse with the same error.
    let bad = || {
        RpcError::new(
            crate::protocol::INVALID_PARAMS,
            "device_recovery_bad_param",
            "max_attempts must be an integer from 0 to 16",
            "pass { \"max_attempts\": 1 } to recover one loss, 0 to exit on the first loss",
        )
    };
    let max = params
        .get("max_attempts")
        .and_then(Value::as_u64)
        .ok_or_else(bad)?;
    let max = u32::try_from(max).ok().filter(|n| *n <= 16).ok_or_else(bad)?;
    world.insert_resource(DeviceRecovery { max_attempts: max });
    Ok(status_json(world))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_recovery_round_trips_and_refuses_bad_values() {
        let mut app = App::new();
        let got = device_recovery(app.world_mut(), &json!({})).expect("status");
        assert_eq!(got["max_attempts"], 0);
        assert_eq!(got["attempts"], 0);
        assert!(got["ui_overlay"].is_null(), "no regia_ui in this app");
        app.insert_resource(regia_ui::SharedUiRenderer(regia_ui::UiRenderer::new_handle()));
        let got = device_recovery(app.world_mut(), &json!({})).expect("status");
        assert_eq!(
            got["ui_overlay"],
            json!({ "keeps_images": false, "unrestorable_images": 0, "device_resets": 0 })
        );
        let set = set_device_recovery(app.world_mut(), &json!({ "max_attempts": 1 })).expect("set");
        assert_eq!(set["max_attempts"], 1);
        assert_eq!(app.world().resource::<DeviceRecovery>().max_attempts, 1);
        for bad in [
            json!({}),
            json!({ "max_attempts": -1 }),
            json!({ "max_attempts": 17 }),
            json!({ "max_attempts": "1" }),
        ] {
            let err = set_device_recovery(app.world_mut(), &bad).expect_err("refused");
            assert_eq!(
                err.data.as_ref().and_then(|d| d["code"].as_str()),
                Some("device_recovery_bad_param"),
                "{bad}"
            );
        }
        assert_eq!(
            app.world().resource::<DeviceRecovery>().max_attempts,
            1,
            "unchanged"
        );
    }

    #[test]
    fn alloc_failures_reports_the_counters() {
        let got = alloc_failures(&json!({})).expect("counters");
        for key in [
            "hook_set",
            "failures",
            "handled",
            "hook_calls",
            "last_size",
            "largest_size",
        ] {
            assert!(got.get(key).is_some(), "{key}: {got}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn inheritable_handles_lists_the_descriptors() {
        let got = inheritable_handles(&json!({})).expect("listing");
        assert_eq!(got["supported"], true);
        assert!(got["handles"].is_array(), "{got}");
    }
}
