// SPDX-License-Identifier: MPL-2.0
//! Run-time gate for the hardware ray-query tests (book/agents/hwrt.md, "Testing ray queries
//! without a card").
//!
//! A ray-query test asks for [`ray_query_device`]: it gets a headless device whose own features
//! include `EXPERIMENTAL_RAY_QUERY` (lavapipe on Mesa 24.1 and later, an RTX card, an RX 7900),
//! and otherwise the helper prints `skipped: no ray queries on <adapter>` and returns `None`, so
//! the test returns early. The decision reads the returned device's own features, never
//! [`regia_render::hwrt::last_device_report`]: that global names whichever device was created most recently, and a
//! parallel sibling test's plain device can overwrite the report between this helper's device
//! creation and its read. `REGIA_REQUIRE_RAY_QUERIES=1`
//! (the `REGIA_REQUIRE_ASSETS` precedent) turns the skip into a panic so a regressed host cannot
//! let these tests pass without covering ray queries. A missing adapter is still a failure: that
//! is not a ray-query question.

use std::ffi::OsStr;

use regia_render::RenderDevice;
use regia_render::hwrt::{HwrtReason, HwrtRequest, RayTracingProbe};

/// A headless device that has hardware ray queries, or `None` after printing
/// `skipped: no ray queries on <adapter>` (with the probed reason).
///
/// # Panics
///
/// When no headless adapter exists at all: the plain lavapipe tests fail the same way. With
/// `REGIA_REQUIRE_RAY_QUERIES=1`, also when the adapter has no ray queries: a job that must
/// cover ray queries fails loudly instead of skipping.
pub fn ray_query_device() -> Option<RenderDevice> {
    let device = match RenderDevice::headless_with_ray_queries() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let name = device.adapter.get_info().name;
    if device
        .device
        .features()
        .contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY)
    {
        println!("adapter: {name}");
        return Some(device);
    }
    let required = requires(std::env::var_os("REGIA_REQUIRE_RAY_QUERIES").as_deref());
    skip(&name, probe_reason(&device), required)
}

/// Why `device` ended up without ray queries, for the skip line.
fn probe_reason(device: &RenderDevice) -> HwrtReason {
    RayTracingProbe::from_adapter(&device.adapter)
        .decide(HwrtRequest::On, false)
        .reason
}

/// Prints the skip line and returns `None`, or panics when a skip is a failure (`required`).
fn skip(name: &str, reason: HwrtReason, required: bool) -> Option<RenderDevice> {
    println!("skipped: no ray queries on {name} ({})", reason.message());
    if required {
        panic!(
            "REGIA_REQUIRE_RAY_QUERIES=1 but no ray queries on {name}: {}",
            reason.message()
        );
    }
    None
}

/// Whether `REGIA_REQUIRE_RAY_QUERIES` is `1` (set by a job that must cover the ray-query tests): a missing
/// ray-query adapter is a failure, not a skip, so a regressed host cannot turn these tests
/// vacuous (the `REGIA_REQUIRE_ASSETS` precedent, audit-v035-flaky M1).
fn requires(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

#[cfg(test)]
mod tests {
    use super::*;

    const REASON: HwrtReason = HwrtReason::NoAdapterRayQuery;

    #[test]
    fn a_skip_returns_none_when_not_required() {
        assert!(skip("some adapter", REASON, false).is_none());
    }

    #[test]
    #[should_panic(expected = "REGIA_REQUIRE_RAY_QUERIES=1 but no ray queries on some adapter")]
    fn a_skip_panics_when_required() {
        let _ = skip("some adapter", REASON, true);
    }

    #[test]
    fn only_the_value_1_requires_ray_queries() {
        for (value, wanted) in [
            (None, false),
            (Some("0"), false),
            (Some(""), false),
            (Some("1"), true),
        ] {
            assert_eq!(requires(value.map(OsStr::new)), wanted, "{value:?}");
        }
    }
}
