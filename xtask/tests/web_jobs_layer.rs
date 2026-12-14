// SPDX-License-Identifier: MPL-2.0
//! Browser worker jobs participate in the runtime architecture table.

#[test]
fn web_worker_jobs_have_a_runtime_layer() {
    assert_eq!(
        xtask::layers::layer_of("regia_web_jobs"),
        Some(xtask::layers::Layer::Platform)
    );
}
