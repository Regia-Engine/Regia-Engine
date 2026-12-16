// SPDX-License-Identifier: MPL-2.0
//! The default-off cloud light switches (ADR-3252) on the GPU: the delta-scaled sun shadow moves
//! only the pixels and texels a cloud shadows, and off draws what the passes always drew. Needs a
//! GPU adapter (lavapipe is enough).

use regia_render::{CloudSettings, RenderDevice, render_cloud_ground_shadow, render_cloud_sun_map};

fn device() -> RenderDevice {
    RenderDevice::shared_headless().expect("headless device")
}

fn delta(settings: CloudSettings) -> CloudSettings {
    CloudSettings {
        delta_scaled_shadow: true,
        ..settings
    }
}

/// The screen-space shadow pass (`fs_cloud_ground`, the same column shadow `fs_cloud_shadow`
/// multiplies a frame by) over the split layer: every pixel the switch changes was in cloud
/// shadow and gets lighter; every unshadowed pixel is byte-identical; the sky-light switch does
/// not touch the pass at all.
#[test]
fn delta_scaled_shadow_changes_only_shadowed_ground_pixels() {
    let device = device();
    let split = CloudSettings::split_shadow();
    let off = render_cloud_ground_shadow(&device, &split).expect("off");
    let again = render_cloud_ground_shadow(&device, &split).expect("off again");
    assert!(off.pixels == again.pixels, "the pass repeats");
    let sky_switch = CloudSettings {
        two_stream_sky: true,
        ..split
    };
    let sky = render_cloud_ground_shadow(&device, &sky_switch).expect("sky switch");
    assert!(
        sky.pixels == off.pixels,
        "the sky switch moved the ground shadow pass"
    );
    let on = render_cloud_ground_shadow(&device, &delta(split)).expect("on");
    let luma = |p: &[u8]| 0.2126 * f32::from(p[0]) + 0.7152 * f32::from(p[1]) + 0.0722 * f32::from(p[2]);
    let (offs, ons) = (off.pixels.as_chunks::<4>().0, on.pixels.as_chunks::<4>().0);
    // The unshadowed ground is the brightest value the pass writes.
    let clear = offs.iter().map(|p| luma(p)).fold(0.0_f32, f32::max);
    let (mut changed, mut clear_pixels) = (0usize, 0usize);
    for (a, b) in offs.iter().zip(ons) {
        if luma(a) >= clear {
            clear_pixels += 1;
            assert_eq!(a, b, "an unshadowed pixel moved");
        } else if a != b {
            changed += 1;
            assert!(luma(b) > luma(a), "a shadowed pixel got darker: {a:?} -> {b:?}");
        }
    }
    let n = offs.len();
    assert!(clear_pixels > n / 4, "{clear_pixels} of {n} pixels unshadowed");
    assert!(changed > n / 4, "{changed} of {n} pixels lighter");
}

/// The cloud transmittance map (`fs_cloud_shadow_map`, which the sun term and the fog read):
/// a texel with no cloud above it stays exactly 1, every other texel gets lighter, and off is
/// the map it always was.
#[test]
fn delta_scaled_shadow_changes_only_cloudy_map_texels() {
    let device = device();
    let layer = CloudSettings {
        shadow_map: true,
        ..CloudSettings::coverage_layer(0.5)
    };
    let to_sun = [0.4, 0.8, 0.2];
    let len = to_sun.iter().map(|v: &f32| v * v).sum::<f32>().sqrt();
    let to_sun = to_sun.map(|v| v / len);
    let map =
        |s: &CloudSettings| render_cloud_sun_map(&device, s, to_sun, 6.36e6, true, 96, 120.0).expect("map");
    let off = map(&layer);
    assert!(off == map(&layer), "the map repeats");
    let on = map(&delta(layer));
    let (mut clear, mut lighter) = (0usize, 0usize);
    for (a, b) in off.iter().zip(&on) {
        if *a >= 1.0 {
            clear += 1;
            assert_eq!(a.to_bits(), b.to_bits(), "a clear texel moved");
        } else if *a < 0.999 {
            assert!(b > a, "a cloudy texel got darker: {a} -> {b}");
            lighter += 1;
        }
    }
    assert!(clear > 100 && lighter > 100, "clear {clear}, lighter {lighter}");
}
