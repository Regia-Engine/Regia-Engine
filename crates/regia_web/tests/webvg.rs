// SPDX-License-Identifier: MPL-2.0
//! The visibility path's switch against a real device: with the switch off the player's device is the
//! viewer's, at WebGL2's limits, and that device never passes the path's limits gate.

use regia_web::webvg::{DeviceRequest, WebvgGate, WebvgSwitch};

fn viewer_device() -> Option<(wgpu::Adapter, wgpu::Device, wgpu::Queue)> {
    match regia_viewer::gpu::headless_device() {
        Ok(d) => Some(d),
        Err(regia_viewer::ViewerError::NoAdapter(e)) => {
            assert!(
                std::env::var_os("REGIA_VIEWER_REQUIRE_ADAPTER").is_none(),
                "REGIA_VIEWER_REQUIRE_ADAPTER is set and there is no adapter: {e}"
            );
            println!("skipped: no adapter: {e}");
            None
        }
        Err(e) => panic!("the adapter refused a device: {e}"),
    }
}

/// V7: the request helper is unchanged. It asks for WebGL2's limits (no storage buffer, no compute), and a
/// switch that is off picks that request.
#[test]
fn the_viewer_request_still_asks_for_webgl2_limits() {
    assert_eq!(
        WebvgSwitch::new(false).device_request(WebvgGate::Passed),
        DeviceRequest::Viewer
    );
    let Some((adapter, device, _queue)) = viewer_device() else {
        return;
    };
    let asked = regia_viewer::gpu::viewer_limits(&adapter);
    let webgl2 = wgpu::Limits::downlevel_webgl2_defaults();
    assert_eq!(asked.max_storage_buffers_per_shader_stage, 0);
    assert_eq!(asked.max_compute_workgroups_per_dimension, 0);
    assert_eq!(
        asked.max_uniform_buffers_per_shader_stage,
        webgl2.max_uniform_buffers_per_shader_stage
    );
    assert_eq!(asked.max_bind_groups, webgl2.max_bind_groups);
    let got = device.limits();
    assert_eq!(got.max_storage_buffers_per_shader_stage, 0);
    assert_eq!(got.max_compute_workgroups_per_dimension, 0);
}

/// V1: the viewer's device fails the gate, so a switch that is on keeps the viewer's request, reports
/// `webvg_limits` and is not active.
#[cfg(feature = "webvg")]
#[test]
fn the_viewer_device_fails_the_gate() {
    let Some((_adapter, device, _queue)) = viewer_device() else {
        return;
    };
    let on = WebvgSwitch::new(true);
    let gate = regia_web::webvg::device_gate(&device);
    assert_eq!(gate, WebvgGate::Failed);
    assert_eq!(on.device_request(gate), DeviceRequest::Viewer);
    let found = on.on_webgpu(gate);
    assert!(!found.active());
    let status = found.status();
    assert_eq!(status["limits_ok"], false);
    assert_eq!(status["codes"], serde_json::json!(["webvg_limits"]));
}
