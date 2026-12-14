// SPDX-License-Identifier: MPL-2.0
//! KI-TL-015 clause 1: unsaved pipelines compiled since startup attach to
//! normal feedback without waiting for a disk checkpoint; validation breadcrumb bundles stay
//! disk-only and never call `PersistentPipelineCache::snapshot`; oversized live snapshots fall
//! back to a valid saved `.fpc` that fits the budget. Single test binary sharing one warmed
//! headless device because the installed pipeline cache and crash context are process-wide.

#![cfg(feature = "client")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use regia_framework::feedback::crash::set_crash_dir;
use regia_framework::feedback::{
    BundleInput, FeedbackCategory, PipelineCacheAttachment, build_bundle, read_bundle,
    write_validation_breadcrumb_bundle, zip::read_entries,
};
use regia_render::pipeline_cache::{self, CacheLoad, PipelineCacheKey};
use regia_render::pipeline_warm::canonical_frame;
use regia_render::{FrameRenderer, RenderDevice};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

struct WarmedFixture {
    path: PathBuf,
    key: PipelineCacheKey,
}

static SERIAL_GPU: Mutex<()> = Mutex::new(());
static DEVICE: Mutex<Option<RenderDevice>> = Mutex::new(None);
static FIXTURE: OnceLock<Option<WarmedFixture>> = OnceLock::new();

fn warmed_fixture() -> Option<&'static WarmedFixture> {
    FIXTURE
        .get_or_init(|| {
            #[allow(unsafe_code)]
            // SAFETY: runs once under `OnceLock`, before any warm worker or driver exists.
            unsafe {
                std::env::remove_var("REGIA_PIPELINE_CACHE_DIR");
                std::env::remove_var("FERRITE_PIPELINE_CACHE_DIR");
                std::env::remove_var("REGIA_PIPELINE_CACHE");
                std::env::remove_var("FERRITE_PIPELINE_CACHE");
                std::env::remove_var("REGIA_SHIPPED_PIPELINE_CACHE_DIR");
                std::env::remove_var("FERRITE_SHIPPED_PIPELINE_CACHE_DIR");
            }

            let dir = regia_test_utils::unique_temp_dir("feedback-unsaved-pcache");
            pipeline_cache::set_directory(Some(dir.clone()));
            pipeline_cache::set_shipped_directory(None);

            let device = RenderDevice::headless().expect("no GPU adapter (install Mesa lavapipe)");
            if !device.device.features().contains(wgpu::Features::PIPELINE_CACHE) {
                eprintln!("adapter has no PIPELINE_CACHE; skipping");
                let _ = std::fs::remove_dir_all(&dir);
                return None;
            }

            let installed = pipeline_cache::installed().expect("installed cache");
            let path = installed.path().to_path_buf();
            let key = installed.key().clone();
            assert_eq!(pipeline_cache::status().load, Some(CacheLoad::Missing));
            assert_eq!(pipeline_cache::status().saves, 0);
            assert!(!path.exists(), "no checkpoint file exists yet");

            // Compile pipelines without running any cache checkpoint.
            let frame = canonical_frame();
            let mut renderer = FrameRenderer::new();
            renderer
                .warm_extracted(&device, &frame, wgpu::TextureFormat::Rgba8Unorm, true)
                .expect("warm");
            renderer.settle_material_graphs();
            assert!(pipeline_cache::pipelines_created() > 0, "pipelines compiled");
            assert_eq!(pipeline_cache::status().saves, 0, "still no disk checkpoint");
            assert!(!path.exists(), "still no cache file on disk");
            drop(renderer);

            *DEVICE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(device);
            Some(WarmedFixture { path, key })
        })
        .as_ref()
}

/// Counts how many times a named `tracing` span is opened on the current thread.
#[derive(Clone)]
struct SpanCounter {
    target_name: &'static str,
    count: Arc<AtomicUsize>,
    next_id: Arc<AtomicU64>,
}

impl SpanCounter {
    fn new(target_name: &'static str) -> (Self, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        (
            Self {
                target_name,
                count: Arc::clone(&count),
                next_id: Arc::new(AtomicU64::new(1)),
            },
            count,
        )
    }
}

impl Subscriber for SpanCounter {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.name() == self.target_name
    }

    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        if attrs.metadata().name() == self.target_name {
            self.count.fetch_add(1, Ordering::Relaxed);
        }
        Id::from_u64(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, _: &Event<'_>) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

#[test]
fn unsaved_pipeline_attaches_to_feedback_without_waiting_for_cache_checkpoint() {
    let _guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(fixture) = warmed_fixture() else {
        return;
    };
    let _ = std::fs::remove_file(&fixture.path);
    assert!(!fixture.path.exists(), "no cache file on disk");

    // Normal feedback captures the unsaved pipelines without blocking on a cache checkpoint.
    let mut input = BundleInput::new(FeedbackCategory::Performance, "before checkpoint");
    input.pipeline_cache = Some(PipelineCacheAttachment {
        path: fixture.path.clone(),
        key: fixture.key.clone(),
    });
    let (archive, names) = build_bundle(&input);
    let expected_entry = format!("pipelines/{}", fixture.key.shipped_file_name());
    assert!(
        names.contains(&expected_entry),
        "expected {expected_entry} in bundle before any disk checkpoint; got {names:?}"
    );
    let entries = read_entries(&archive).expect("readable bundle");
    let meta: serde_json::Value = serde_json::from_slice(&entries[0].data).expect("feedback.json");
    assert_eq!(meta["pipeline_cache"], expected_entry, "{meta}");
    assert!(meta["pipeline_cache_missing"].is_null(), "{meta}");
    let fpc = entries
        .iter()
        .find(|e| e.name == expected_entry)
        .expect("fpc entry");
    pipeline_cache::decode(&fpc.data, &fixture.key).expect("attached unsaved cache decodes cleanly");
    assert_eq!(
        pipeline_cache::status().saves,
        0,
        "capturing unsaved pipelines did not require a blocking disk checkpoint"
    );
}

#[test]
fn validation_breadcrumb_bundle_never_calls_live_snapshot() {
    let _guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(fixture) = warmed_fixture() else {
        return;
    };
    let saved = pipeline_cache::encode(&fixture.key, &[0x5A; 16]);
    regia_test_utils::write_atomic(&fixture.path, &saved).expect("saved fpc");
    let reports = regia_test_utils::unique_temp_dir("validation-breadcrumb-disk-only");
    set_crash_dir(Some(reports.clone()));

    let (subscriber, snapshot_calls) = SpanCounter::new("pipeline_cache_snapshot");
    let bundle =
        tracing::subscriber::with_default(subscriber, || write_validation_breadcrumb_bundle("validation"))
            .expect("validation breadcrumb bundle written");

    let _ = std::fs::remove_file(&fixture.path);

    assert_eq!(
        snapshot_calls.load(Ordering::Relaxed),
        0,
        "validation breadcrumb bundle must never call PersistentPipelineCache::snapshot"
    );
    assert_eq!(
        bundle.category,
        FeedbackCategory::Bug,
        "validation breadcrumb keeps the Bug category"
    );
    let expected_entry = format!("pipelines/{}", fixture.key.shipped_file_name());
    assert!(
        bundle.entries.contains(&expected_entry),
        "saved .fpc on disk should still attach to validation breadcrumb bundle; got {:?}",
        bundle.entries
    );
    let entries = read_bundle(&bundle.path).expect("readable validation bundle");
    let fpc = entries
        .iter()
        .find(|e| e.name == expected_entry)
        .expect("fpc entry");
    assert_eq!(
        fpc.data, saved,
        "validation breadcrumb must attach the saved disk .fpc, not a live driver snapshot"
    );

    let _ = std::fs::remove_dir_all(&reports);
}

#[test]
fn oversized_live_snapshot_falls_back_to_saved_pipeline_cache() {
    let _guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(fixture) = warmed_fixture() else {
        return;
    };
    let live_len = pipeline_cache::installed()
        .expect("installed cache")
        .snapshot()
        .expect("live snapshot")
        .into_bytes()
        .len();
    let saved = pipeline_cache::encode(&fixture.key, &[0x3C; 16]);
    assert!(
        live_len > saved.len(),
        "expected live driver snapshot ({live_len} bytes) to exceed small saved fixture ({} bytes)",
        saved.len()
    );
    regia_test_utils::write_atomic(&fixture.path, &saved).expect("saved fpc");

    let mut input = BundleInput::new(FeedbackCategory::Performance, "over-cap live snapshot");
    input.pipeline_cache = Some(PipelineCacheAttachment {
        path: fixture.path.clone(),
        key: fixture.key.clone(),
    });
    input.pipeline_cache_max_bytes = saved.len() as u64;
    let (archive, names) = build_bundle(&input);

    let _ = std::fs::remove_file(&fixture.path);

    let expected_entry = format!("pipelines/{}", fixture.key.shipped_file_name());
    assert!(
        names.contains(&expected_entry),
        "expected fallback to saved {expected_entry} when live snapshot ({live_len} B) exceeds cap ({} B); got {names:?}",
        saved.len()
    );
    let entries = read_entries(&archive).expect("readable bundle");
    let meta: serde_json::Value = serde_json::from_slice(&entries[0].data).expect("feedback.json");
    assert_eq!(meta["pipeline_cache"], expected_entry, "{meta}");
    assert!(meta["pipeline_cache_missing"].is_null(), "{meta}");
    let fpc = entries
        .iter()
        .find(|e| e.name == expected_entry)
        .expect("fpc entry");
    assert_eq!(fpc.data, saved);
}
