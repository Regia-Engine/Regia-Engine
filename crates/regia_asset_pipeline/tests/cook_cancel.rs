// SPDX-License-Identifier: MPL-2.0
//! A cook stopped by its caller (KI-ED-009): the editor's Stop during a launch's cook sets a flag
//! the cook reads between sources. The cook saves what it has, skips the long passes after the
//! sources and says so in its report; the next cook completes the cache.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use image::ImageEncoder;
use regia_asset_pipeline::cook_cache::SharedCacheChoice;
use regia_asset_pipeline::{CookOptions, cook_project, cook_project_cancellable};

/// A 16×16 RGBA PNG whose pixels depend on `seed`.
fn png(seed: u8) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(16 * 16 * 4);
    for y in 0..16u32 {
        for x in 0..16u32 {
            pixels.extend_from_slice(&[(x * 8) as u8 ^ seed, (y * 8) as u8, seed, 255]);
        }
    }
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(&pixels, 16, 16, image::ExtendedColorType::Rgba8)
        .expect("png encode");
    out
}

fn write_project(root: &Path, count: u8) {
    let assets = root.join("assets");
    std::fs::create_dir_all(&assets).expect("assets dir");
    for seed in 0..count {
        std::fs::write(assets.join(format!("tex{seed}.png")), png(seed + 1)).expect("png");
    }
}

#[test]
fn a_cancelled_cook_cooks_nothing_and_the_next_cook_completes_the_cache() {
    let root = regia_test_utils::unique_temp_dir("cook-cancel");
    write_project(&root, 3);

    let cancel = AtomicBool::new(true);
    let report = cook_project_cancellable(
        CookOptions::for_host(root.clone()),
        &SharedCacheChoice::Project,
        &cancel,
    )
    .expect("a cancelled cook is not an error");
    assert!(report.cancelled, "the report says the cook was stopped");
    assert_eq!(report.cooked, 0, "nothing started after the flag was set");
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(
        report.permutations.is_empty() && report.shader_cost.is_none(),
        "the derived-data passes did not run"
    );

    // The cache a cancelled cook leaves is a valid partial one: a full cook completes it.
    let full = cook_project(CookOptions::for_host(root.clone())).expect("full cook");
    assert!(!full.cancelled);
    assert!(full.errors.is_empty(), "{:?}", full.errors);
    assert_eq!(full.cooked, 3, "every source cooked by the next cook");

    // A flag that is never set changes nothing.
    let idle = AtomicBool::new(false);
    let again = cook_project_cancellable(
        CookOptions::for_host(root.clone()),
        &SharedCacheChoice::Project,
        &idle,
    )
    .expect("cook");
    assert!(
        !again.cancelled && again.cooked == 0 && again.skipped == 3,
        "{again:?}"
    );
    assert!(!idle.load(Ordering::Relaxed));
    std::fs::remove_dir_all(&root).ok();
}
