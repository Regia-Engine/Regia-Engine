// SPDX-License-Identifier: MPL-2.0
//! The golden of the radiance cache's ON variant (ADR-2085): the color room with the probes settled and
//! the cache at rest. Off in every preset, so this is the only golden the cache has.
//!
//! Runs in the gate's suite on every adapter (ADR-10316): the 80-frame render, the cache-status
//! check, the guard band and the color-room look checks all execute before any golden step, so a
//! black, blown-out or washed-out frame fails the gate even before the golden exists. The lavapipe
//! reference compares at `DEFAULT_SSIM_THRESHOLD`; a hardware GPU at the SSIM sanity floor
//! (`compare_rgba8_to_png_on`); the real-GPU non-golden pass (`REGIA_SKIP_GOLDENS=1`) skips the
//! compare by design and still runs every check above.
//!
//! `goldens/radiance_cache_on.png` has never been blessed (ledger A02), so the compare step is
//! transitional: while the file is missing the test passes with one printed line. The commit that
//! blesses it on the lavapipe reference removes the transitional block; from then on a missing
//! golden fails here like every blessed one:
//! `VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json REGIA_BLESS=1 cargo test -p
//! regia_test_utils --test radiance_cache_golden -- --nocapture`.

use regia_render::{FrameQuality, FrameRenderer, GiMode, RenderDevice, RenderProfile, RenderProfilePreset};
use regia_test_utils::gi_scenes::{GI_HEIGHT, GI_WIDTH, color_room};
use regia_test_utils::golden::{
    DEFAULT_SSIM_THRESHOLD, GoldenGuard, compare_rgba8_to_png_on, golden_path, guard_golden,
};

/// Row stride of a golden frame: four bytes per pixel, `GI_WIDTH` pixels per row.
const ROW_BYTES: usize = (GI_WIDTH * 4) as usize;

/// Mean of `channel` (0 = R, 1 = G) over the columns `[x0, x1)` of a golden frame.
fn column_band_mean(pixels: &[u8], x0: u32, x1: u32, channel: usize) -> f32 {
    let mut sum = 0.0f32;
    let mut n = 0.0f32;
    for row in pixels.as_chunks::<ROW_BYTES>().0 {
        for x in x0..x1 {
            sum += f32::from(row[(x * 4) as usize + channel]);
            n += 1.0;
        }
    }
    sum / n.max(1.0)
}

#[test]
fn radiance_cache_on_golden() {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skip radiance_cache_on_golden: {err}");
            return;
        }
    };
    let scene = color_room();
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.taau = false;
    quality.msaa_samples = 1;
    quality.render_scale_permille = 1000;
    quality.horizontal_plus = false;
    quality.volumetric_fog = false;
    quality.volumetric_clouds = false;
    quality.ssr = false;
    quality.reflection_probes = false;
    quality.gi = GiMode::Probes;
    quality.gi_probes = true;
    quality.screen_space_gi = true;
    quality.baked_gi = false;
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_settings(scene.ddgi.clone());
    renderer.set_ddgi_enabled(Some(true));
    renderer.set_radiance_cache(true);
    let frame = scene.lab.as_frame_scene_with_quality(quality);
    let mut pixels = Vec::new();
    for _ in 0..80 {
        pixels = renderer
            .render_offscreen(&device, &frame)
            .unwrap_or_else(|err| panic!("frame: {err}"))
            .pixels;
    }
    let status = renderer.radiance_cache_status();
    assert!(status.active && status.idle, "{status:?}");
    // A sunlit room: the opening and the lit floor read bright, the ceiling and the back corners
    // get indirect light only, and no band of it is black. Bands measured on lavapipe and the
    // RTX 5080 (mean lum 170.2 on both; 0.00% near-white, 0.00% near-black, 100.0% object) with
    // room for small look changes but none for a black, blown-out or empty frame.
    guard_golden(
        &pixels,
        GI_WIDTH,
        GI_HEIGHT,
        "radiance_cache_on",
        GoldenGuard {
            min_lum: 130.0,
            max_lum: 200.0,
            max_white_pct: 5.0,
            max_black_pct: 5.0,
            min_object_pct: 95.0,
        },
    );
    // The color room's identity: the red wall fills the left third of the frame and the green
    // wall the right one, and the cache's gather must keep that bounce, not wash it out or swap
    // it. Margins sit about half the measured separation under it (left R-G +80.1, margin 40;
    // right G-R +55.0, margin 30; both adapters).
    let left_red_minus_green =
        column_band_mean(&pixels, 0, GI_WIDTH / 3, 0) - column_band_mean(&pixels, 0, GI_WIDTH / 3, 1);
    let right_green_minus_red = column_band_mean(&pixels, 2 * GI_WIDTH / 3, GI_WIDTH, 1)
        - column_band_mean(&pixels, 2 * GI_WIDTH / 3, GI_WIDTH, 0);
    assert!(
        left_red_minus_green >= 40.0,
        "radiance_cache_on: the red wall does not read red (R-G {left_red_minus_green:.1} over the left third)"
    );
    assert!(
        right_green_minus_red >= 30.0,
        "radiance_cache_on: the green wall does not read green (G-R {right_green_minus_red:.1} over the right third)"
    );
    // Transitional (ADR-10316): the golden has never been blessed (ledger A02), so until it is
    // blessed the compare below could only fail on the missing file. Everything above — the
    // cache settling, the guard band, the color-room look — already runs and gates every adapter
    // in the gate's suite; the moment the PNG is committed, the compare runs everywhere without
    // further changes. The bless commit removes this block, restoring
    // fail-on-missing like every blessed golden (see the module docs for the command).
    let golden = golden_path("radiance_cache_on");
    let blessing = regia_core::brand::env_var("REGIA_BLESS").as_deref() == Ok("1");
    if !golden.is_file() && !blessing {
        eprintln!(
            "radiance_cache_on: golden {} missing — compare deferred (ADR-10316); \
             the lead blesses it on the buildhost lavapipe reference",
            golden.display()
        );
        return;
    }
    compare_rgba8_to_png_on(
        &device.adapter.get_info(),
        &pixels,
        GI_WIDTH,
        GI_HEIGHT,
        &golden,
        DEFAULT_SSIM_THRESHOLD,
    )
    .unwrap_or_else(|err| panic!("radiance_cache_on: {err}"));
}

#[cfg(test)]
mod look_checks {
    use super::*;

    /// A frame with a red left third, a neutral middle and a green right third (the color room's
    /// layout, flat colors): exercises the row-stride chunking and the channel offsets without
    /// a GPU.
    fn frame() -> Vec<u8> {
        let mut pixels = vec![0u8; (GI_WIDTH * GI_HEIGHT * 4) as usize];
        for row in pixels.as_chunks_mut::<ROW_BYTES>().0 {
            for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let x = x as u32;
                if x < GI_WIDTH / 3 {
                    px[0] = 200; // the red wall's columns
                } else if x >= 2 * GI_WIDTH / 3 {
                    px[1] = 180; // the green wall's columns
                } else {
                    px[0] = 90; // a neutral middle
                    px[1] = 90;
                    px[2] = 90;
                }
            }
        }
        pixels
    }

    #[test]
    fn column_band_mean_reads_rows_and_channels() {
        let pixels = frame();
        // Left third: pure red columns, so R means 200 and G means 0.
        assert!((column_band_mean(&pixels, 0, GI_WIDTH / 3, 0) - 200.0).abs() < 0.01);
        assert!(column_band_mean(&pixels, 0, GI_WIDTH / 3, 1) < 0.01);
        // Right third: pure green columns.
        assert!((column_band_mean(&pixels, 2 * GI_WIDTH / 3, GI_WIDTH, 1) - 180.0).abs() < 0.01);
        assert!(column_band_mean(&pixels, 2 * GI_WIDTH / 3, GI_WIDTH, 0) < 0.01);
        // The middle band is neutral: neither look predicate could hold there.
        let mid = column_band_mean(&pixels, GI_WIDTH / 3, 2 * GI_WIDTH / 3, 0)
            - column_band_mean(&pixels, GI_WIDTH / 3, 2 * GI_WIDTH / 3, 1);
        assert!(mid.abs() < 0.01);
        // An empty column range guards its own division.
        assert_eq!(column_band_mean(&pixels, 5, 5, 0), 0.0);
    }

    #[test]
    fn the_look_predicates_reject_a_washed_out_or_swapped_frame() {
        let pixels = frame();
        let left =
            column_band_mean(&pixels, 0, GI_WIDTH / 3, 0) - column_band_mean(&pixels, 0, GI_WIDTH / 3, 1);
        let right = column_band_mean(&pixels, 2 * GI_WIDTH / 3, GI_WIDTH, 1)
            - column_band_mean(&pixels, 2 * GI_WIDTH / 3, GI_WIDTH, 0);
        assert!(left >= 40.0 && right >= 30.0);
        // Grey walls everywhere: both separations collapse to zero, under the margins.
        let washed = vec![90u8; (GI_WIDTH * GI_HEIGHT * 4) as usize];
        let left =
            column_band_mean(&washed, 0, GI_WIDTH / 3, 0) - column_band_mean(&washed, 0, GI_WIDTH / 3, 1);
        let right = column_band_mean(&washed, 2 * GI_WIDTH / 3, GI_WIDTH, 1)
            - column_band_mean(&washed, 2 * GI_WIDTH / 3, GI_WIDTH, 0);
        assert!(left < 40.0 && right < 30.0);
        // Walls swapped (R and G channels exchanged): both predicates flip sign.
        let swapped: Vec<u8> = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|px| [px[1], px[0], px[2], px[3]])
            .collect();
        let left =
            column_band_mean(&swapped, 0, GI_WIDTH / 3, 0) - column_band_mean(&swapped, 0, GI_WIDTH / 3, 1);
        let right = column_band_mean(&swapped, 2 * GI_WIDTH / 3, GI_WIDTH, 1)
            - column_band_mean(&swapped, 2 * GI_WIDTH / 3, GI_WIDTH, 0);
        assert!(left < 40.0 && right < 30.0);
    }
}
