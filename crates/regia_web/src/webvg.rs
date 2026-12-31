// SPDX-License-Identifier: MPL-2.0
//! The switch of the opt-in WebGPU visibility path in the player (spec 147 § 5, ADR-16978).
//!
//! Off is the default: the player asks for the viewer's device (`regia_viewer::gpu::request_viewer_device`,
//! WebGL2's limits) and draws with `ViewerRenderer`, as it does without this module. On, a player built with
//! the `webvg` feature runs the limits gate on the WebGPU adapter. Only an adapter that passes is asked for a
//! device at WebGPU core limits; a browser adapter serves one device request and a canvas holds one device's
//! context, so that device is the player's device and `ViewerRenderer` draws on it too. In every other case
//! (the gate fails, the core request is refused, the canvas is on WebGL2, the feature is not built) the
//! player asks for the viewer's device and the status carries the code that says why.
//!
//! This module is the decision and the status, with no browser type in it, so it is tested natively. The
//! browser half (`browser/gpu.rs`) makes the requests.

use serde_json::{Value, json};

/// Whether this player was built with the visibility path (`webvg` feature).
pub const WEBVG_BUILT: bool = cfg!(feature = "webvg");

/// Status code: the device is below the path's limits, or is not a WebGPU device.
pub const WEBVG_CODE_LIMITS: &str = "webvg_limits";
/// Status code: this player was built without the path.
pub const WEBVG_CODE_UNAVAILABLE: &str = "webvg_unavailable";

/// Which device the player asks an adapter for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceRequest {
    /// `regia_viewer::gpu::request_viewer_device`: WebGL2's limits, no storage buffer, no compute.
    Viewer,
    /// WebGPU core limits, for the visibility path. `ViewerRenderer` draws on this device too.
    CoreLimits,
}

/// What the limits gate found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WebvgGate {
    /// The gate did not run: the switch is off, the path is not built, or no adapter was reached.
    #[default]
    NotRun,
    /// The adapter has compute and every limit the path needs.
    Passed,
    /// The adapter is short of a limit, has no compute, or refused the core-limits device.
    Failed,
}

/// The API the player's device runs on, as the status names it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WebvgCanvas {
    /// No device yet.
    #[default]
    None,
    /// A WebGPU device.
    Webgpu,
    /// A WebGL2 device: never runs the gate and never builds a visibility pipeline.
    Webgl2,
}

/// The switch and what the device set-up found. `Default` is off with no device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WebvgSwitch {
    requested: bool,
    canvas: WebvgCanvas,
    isolated: bool,
    gate: WebvgGate,
}

impl WebvgSwitch {
    /// A switch in the state the page asked for (`PlayerOptions::webvg`), before any device exists.
    #[must_use]
    pub const fn new(requested: bool) -> Self {
        WebvgSwitch {
            requested,
            canvas: WebvgCanvas::None,
            isolated: false,
            gate: WebvgGate::NotRun,
        }
    }

    /// Whether the page asked for the path.
    #[must_use]
    pub const fn requested(self) -> bool {
        self.requested
    }

    /// Whether a WebGPU attempt runs the limits gate: the page asked and the path is built. False leaves the
    /// attempt exactly as it is without this module.
    #[must_use]
    pub const fn runs_gate(self) -> bool {
        self.requested && WEBVG_BUILT
    }

    /// The device to ask a WebGPU adapter for, given what the gate found on it.
    #[must_use]
    pub fn device_request(self, gate: WebvgGate) -> DeviceRequest {
        if self.runs_gate() && gate == WebvgGate::Passed {
            DeviceRequest::CoreLimits
        } else {
            DeviceRequest::Viewer
        }
    }

    /// The switch after a WebGPU device was made, with the gate's result for the device in use: `Passed`
    /// only when that device is the core-limits one.
    #[must_use]
    pub const fn on_webgpu(mut self, gate: WebvgGate) -> Self {
        self.canvas = WebvgCanvas::Webgpu;
        self.gate = gate;
        self
    }

    /// The switch after a WebGL2 device was made. The gate does not run there.
    #[must_use]
    pub const fn on_webgl2(mut self) -> Self {
        self.canvas = WebvgCanvas::Webgl2;
        self.gate = WebvgGate::NotRun;
        self
    }

    /// Records whether the page is cross-origin isolated.
    #[must_use]
    pub const fn with_isolated(mut self, isolated: bool) -> Self {
        self.isolated = isolated;
        self
    }

    /// Whether the device in use passed the gate: a WebGPU device at core limits in a player built with the
    /// path.
    #[must_use]
    pub fn limits_ok(self) -> bool {
        WEBVG_BUILT && self.canvas == WebvgCanvas::Webgpu && self.gate == WebvgGate::Passed
    }

    /// Whether the visibility path may run: the page asked and the device passed the gate.
    #[must_use]
    pub fn active(self) -> bool {
        self.requested && self.limits_ok()
    }

    /// The status codes, sorted. A player built without the path always reports `webvg_unavailable`; a built
    /// one reports `webvg_limits` while the switch is on and the device has not passed the gate.
    #[must_use]
    pub fn codes(self) -> Vec<&'static str> {
        if !WEBVG_BUILT {
            vec![WEBVG_CODE_UNAVAILABLE]
        } else if self.requested && !self.limits_ok() {
            vec![WEBVG_CODE_LIMITS]
        } else {
            Vec::new()
        }
    }

    /// The backend name of the status: `absent` in a player built without the path or before a device
    /// exists.
    #[must_use]
    pub fn backend(self) -> &'static str {
        if !WEBVG_BUILT {
            return "absent";
        }
        match self.canvas {
            WebvgCanvas::None => "absent",
            WebvgCanvas::Webgpu => "webgpu",
            WebvgCanvas::Webgl2 => "webgl2",
        }
    }

    /// The status, with the keys of `render.get_webvg` (spec 147 § 5.3). The player opens no pack, so the
    /// arena is empty.
    #[must_use]
    pub fn status(self) -> Value {
        json!({
            "enabled": self.requested,
            "backend": self.backend(),
            "isolated": self.isolated,
            "arena_bytes": 0,
            "resident_pages": 0,
            "limits_ok": self.limits_ok(),
            "codes": self.codes(),
        })
    }
}

/// The gate over a set of limits: `Passed` when they hold everything the path needs. `compute` is whether
/// the device has compute shaders with indirect dispatch.
#[cfg(feature = "webvg")]
#[must_use]
pub fn limits_gate(limits: &wgpu::Limits, compute: bool) -> WebvgGate {
    gate_of(&regia_render::visbuffer::webvg_web::check_webvg_limits(
        limits, compute,
    ))
}

/// The gate over an adapter, before a device is requested from it.
#[cfg(feature = "webvg")]
#[must_use]
pub fn adapter_gate(adapter: &wgpu::Adapter) -> WebvgGate {
    gate_of(&regia_render::visbuffer::webvg_web::check_webvg_adapter(adapter))
}

/// The gate over a device that exists: the limits it was created with.
#[cfg(feature = "webvg")]
#[must_use]
pub fn device_gate(device: &wgpu::Device) -> WebvgGate {
    gate_of(&regia_render::visbuffer::webvg_web::check_webvg_device(device))
}

#[cfg(feature = "webvg")]
fn gate_of(report: &regia_render::visbuffer::webvg_web::WebvgLimitsReport) -> WebvgGate {
    if report.limits_ok() {
        WebvgGate::Passed
    } else {
        tracing::warn!(code = WEBVG_CODE_LIMITS, "{}", report.describe());
        WebvgGate::Failed
    }
}

/// Requests the device at WebGPU core limits. Call it only on an adapter [`adapter_gate`] passed.
///
/// # Errors
///
/// The adapter's refusal, as text.
#[cfg(feature = "webvg")]
pub async fn request_core_device(adapter: &wgpu::Adapter) -> Result<(wgpu::Device, wgpu::Queue), String> {
    regia_render::visbuffer::webvg_web::request_webvg_device(adapter)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every state a device set-up can leave the switch in, for the checks that must hold in all of them.
    fn every_outcome(requested: bool) -> Vec<WebvgSwitch> {
        let s = WebvgSwitch::new(requested);
        vec![
            s,
            s.on_webgl2(),
            s.on_webgpu(WebvgGate::NotRun),
            s.on_webgpu(WebvgGate::Failed),
            s.on_webgpu(WebvgGate::Passed),
        ]
    }

    /// V7: off, the WebGPU attempt runs no gate and asks for the viewer's device whatever a gate would say.
    #[test]
    fn off_asks_for_the_viewer_device() {
        let off = WebvgSwitch::default();
        assert_eq!(off, WebvgSwitch::new(false));
        assert!(!off.requested());
        assert!(!off.runs_gate());
        for gate in [WebvgGate::NotRun, WebvgGate::Passed, WebvgGate::Failed] {
            assert_eq!(off.device_request(gate), DeviceRequest::Viewer);
        }
        for s in every_outcome(false) {
            assert!(!s.active());
            assert_eq!(s.status()["enabled"], false);
            assert_eq!(s.status()["resident_pages"], 0);
            assert_eq!(s.status()["arena_bytes"], 0);
        }
    }

    /// The core-limits device is requested only when the gate passed.
    #[test]
    fn on_asks_for_core_limits_only_after_the_gate_passed() {
        let on = WebvgSwitch::new(true);
        assert_eq!(on.device_request(WebvgGate::NotRun), DeviceRequest::Viewer);
        assert_eq!(on.device_request(WebvgGate::Failed), DeviceRequest::Viewer);
        let passed = on.device_request(WebvgGate::Passed);
        if WEBVG_BUILT {
            assert!(on.runs_gate());
            assert_eq!(passed, DeviceRequest::CoreLimits);
        } else {
            assert!(!on.runs_gate());
            assert_eq!(passed, DeviceRequest::Viewer);
        }
    }

    /// WebGL2 never passes: the path is not active there in any build.
    #[test]
    fn webgl2_is_never_active() {
        let s = WebvgSwitch::new(true).on_webgl2();
        assert!(!s.limits_ok());
        assert!(!s.active());
        let status = s.status();
        assert_eq!(status["enabled"], true);
        assert_eq!(status["limits_ok"], false);
        if WEBVG_BUILT {
            assert_eq!(status["backend"], "webgl2");
            assert_eq!(status["codes"], json!([WEBVG_CODE_LIMITS]));
        } else {
            assert_eq!(status["backend"], "absent");
            assert_eq!(status["codes"], json!([WEBVG_CODE_UNAVAILABLE]));
        }
    }

    /// A failed gate, or a refused core request recorded as one, reports `webvg_limits` and stays inactive.
    #[test]
    fn a_failed_gate_reports_webvg_limits() {
        let s = WebvgSwitch::new(true).on_webgpu(WebvgGate::Failed);
        assert!(!s.limits_ok());
        assert!(!s.active());
        let expected = if WEBVG_BUILT {
            WEBVG_CODE_LIMITS
        } else {
            WEBVG_CODE_UNAVAILABLE
        };
        assert_eq!(s.codes(), vec![expected]);
    }

    /// A passed gate on WebGPU is active in a built player and has no code.
    #[test]
    fn a_passed_gate_is_active_only_in_a_built_player() {
        let s = WebvgSwitch::new(true)
            .on_webgpu(WebvgGate::Passed)
            .with_isolated(true);
        assert_eq!(s.active(), WEBVG_BUILT);
        let status = s.status();
        assert_eq!(status["isolated"], true);
        assert_eq!(status["limits_ok"], WEBVG_BUILT);
        if WEBVG_BUILT {
            assert_eq!(status["backend"], "webgpu");
            assert_eq!(status["codes"], json!([]));
        } else {
            assert_eq!(status["codes"], json!([WEBVG_CODE_UNAVAILABLE]));
        }
    }

    /// The status has exactly the keys of `render.get_webvg`.
    #[test]
    fn the_status_has_the_method_keys() {
        for requested in [false, true] {
            for s in every_outcome(requested) {
                let status = s.status();
                let mut keys: Vec<&str> = status
                    .as_object()
                    .expect("an object")
                    .keys()
                    .map(String::as_str)
                    .collect();
                keys.sort_unstable();
                assert_eq!(
                    keys,
                    [
                        "arena_bytes",
                        "backend",
                        "codes",
                        "enabled",
                        "isolated",
                        "limits_ok",
                        "resident_pages"
                    ]
                );
            }
        }
    }

    /// V1: WebGL2's limits fail the gate, so the request stays the viewer's and the status says why.
    #[cfg(feature = "webvg")]
    #[test]
    fn webgl2_limits_fail_the_gate_and_keep_the_viewer_device() {
        let on = WebvgSwitch::new(true);
        let gate = limits_gate(&wgpu::Limits::downlevel_webgl2_defaults(), false);
        assert_eq!(gate, WebvgGate::Failed);
        assert_eq!(on.device_request(gate), DeviceRequest::Viewer);
        let status = on.on_webgpu(gate).status();
        assert_eq!(status["limits_ok"], false);
        assert_eq!(status["codes"], json!([WEBVG_CODE_LIMITS]));
        // Compute alone is not enough: the storage-buffer count still fails.
        assert_eq!(
            limits_gate(&wgpu::Limits::downlevel_webgl2_defaults(), true),
            WebvgGate::Failed
        );
    }

    /// WebGPU core limits with compute pass the gate.
    #[cfg(feature = "webvg")]
    #[test]
    fn core_limits_with_compute_pass_the_gate() {
        let on = WebvgSwitch::new(true);
        let gate = limits_gate(&wgpu::Limits::defaults(), true);
        assert_eq!(gate, WebvgGate::Passed);
        assert_eq!(on.device_request(gate), DeviceRequest::CoreLimits);
        assert_eq!(limits_gate(&wgpu::Limits::defaults(), false), WebvgGate::Failed);
    }
}
