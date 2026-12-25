// SPDX-License-Identifier: MPL-2.0
//! Each effect that runs on the CPU probe and the GPU pool (ADR-16460). The same seed, the same
//! steps, particle state within the bounds in `regia_vfx::parity`. A miss is a bug: the bounds
//! do not move to hide it.

use std::sync::OnceLock;

use regia_render::RenderDevice;
use regia_vfx::parity::{self, PARITY_STEPS};

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    })
}

fn assert_effect(name: &str) {
    let report = parity::check_named(device(), name, PARITY_STEPS).expect("parity run");
    assert!(
        report.pass,
        "{name}: gpu {} cpu {} max {:.6} m height {:.6} m (bounds {:.3} / {:.3})",
        report.gpu_live,
        report.cpu_live,
        report.max_error_m,
        report.max_height_error_m,
        report.tolerance_m,
        report.ground_height_tolerance_m,
    );
}

#[test]
fn blast_matches_on_cpu_and_gpu() {
    assert_effect("blast");
}

#[test]
fn ground_ring_matches_on_cpu_and_gpu() {
    assert_effect("ground_ring");
}

#[test]
fn a_textured_billboard_matches_on_cpu_and_gpu() {
    assert_effect("textured_billboard");
}

#[test]
fn a_flipbook_matches_on_cpu_and_gpu() {
    assert_effect("flipbook");
}

#[test]
fn a_frame_blended_flipbook_matches_on_cpu_and_gpu() {
    assert_effect("flipbook_frame_blend");
}

#[test]
fn a_material_graph_emitter_matches_on_cpu_and_gpu() {
    assert_effect("material_graph");
}
