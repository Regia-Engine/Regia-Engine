// SPDX-License-Identifier: MPL-2.0
//! KI-TL-015 clause 2: automatic crash bundles include the saved `.fpc` pipeline cache named by
//! ADR-8162 when one is configured and intact on disk (reading only the saved file, never calling
//! the GPU driver). Isolated binary because the crash context is process-wide.

#![cfg(feature = "client")]

use regia_app::prelude::*;
use regia_framework::feedback::{
    CrashDetails, FeedbackConfig, FeedbackPlugin, PipelineCacheAttachment, read_bundle, write_crash_bundle,
};
use regia_render::pipeline_cache::{PipelineCacheKey, WGPU_VERSION, encode};

#[test]
fn crash_bundle_includes_saved_pipeline_cache() {
    let root = regia_test_utils::unique_temp_dir("crash-bundle-fpc");
    let reports = root.join("reports");
    let key = PipelineCacheKey {
        backend: "Vulkan".into(),
        vendor: 0x10de,
        device: 0x2b85,
        driver: "test-driver".into(),
        driver_info: "1.0".into(),
        wgpu_version: WGPU_VERSION.into(),
        shader_hash: "test-crash-cache".into(),
    };
    let cache_path = root.join("saved.fpc");
    let saved_bytes = encode(&key, &[9u8; 256]);
    regia_test_utils::write_atomic(&cache_path, &saved_bytes).expect("saved fpc");

    let mut app = App::new();
    app.add_plugins(FeedbackPlugin {
        config: FeedbackConfig {
            dir: Some(reports),
            crash_bundles: true,
            native_crashes: false,
            ..FeedbackConfig::default()
        },
    });
    app.insert_resource(PipelineCacheAttachment {
        path: cache_path,
        key: key.clone(),
    });
    app.update();

    let bundle = write_crash_bundle(CrashDetails {
        message: "synthetic crash".into(),
        location: "test:1:1".into(),
        backtrace: "bt".into(),
        thread: "main".into(),
        label: String::new(),
    })
    .expect("crash bundle written");

    let expected = format!("pipelines/{}", key.shipped_file_name());
    assert!(
        bundle.entries.contains(&expected),
        "expected {expected} in crash bundle entries {:?}",
        bundle.entries
    );
    let entries = read_bundle(&bundle.path).expect("readable crash bundle");
    let fpc = entries.iter().find(|e| e.name == expected).expect("fpc entry");
    assert_eq!(fpc.data, saved_bytes);
    let meta: serde_json::Value = serde_json::from_slice(&entries[0].data).expect("metadata");
    assert_eq!(meta["pipeline_cache"], expected, "{meta}");
    assert!(meta["pipeline_cache_missing"].is_null(), "{meta}");

    let _ = std::fs::remove_dir_all(&root);
}
