// SPDX-License-Identifier: MPL-2.0
//! The overview's slope layer and passability hatch (ADR-14179): each pixel's ramp color follows
//! the ground's slope, the hatch marks only ground steeper than the walker's maximum, and a shaded
//! bake without a hatch records the settings of earlier releases. Generated fixtures, no goldens.

use regia_terrain::overview::{
    IMPASSABLE_HATCH_PIXELS, IMPASSABLE_RGB, OverviewFit, OverviewLayer, OverviewSettings,
    SLOPE_RAMP_MAX_DEG, SLOPE_RAMP_RGB, bake_overview, bake_overview_registered, slope_rgb,
};
use regia_terrain::overview_artifact::{
    OverviewJob, descriptor_digest, publish_overview, read_overview_descriptor, settings_json,
};
use regia_terrain::source::{CountMapping, ImportLimits, TerrainSource};

const MPC: f32 = 0.01;
const ZERO: u16 = 1000;
const COLS: u32 = 24;
const ROWS: u32 = 6;
/// Rise per 1 m column, in counts, of the three 8-column zones west to east.
const RISE: [u16; 3] = [0, 36, 200];

/// Ground rising only eastward: flat, then 0.36 m per meter, then 2 m per meter.
fn zones() -> TerrainSource {
    let mut row = Vec::with_capacity(COLS as usize);
    let mut h = ZERO;
    for x in 0..COLS {
        if x > 0 {
            h += RISE[(x / 8) as usize];
        }
        row.push(h);
    }
    let counts = (0..ROWS).flat_map(|_| row.iter().copied()).collect();
    let mapping = CountMapping {
        cols: COLS,
        rows: ROWS,
        meters_per_count: MPC,
        zero_counts: ZERO,
        cell_m: 1.0,
        sample0_m: [0.0, 0.0],
    };
    TerrainSource::from_counts(counts, mapping, ImportLimits::default()).expect("source")
}

/// One pixel per sample and no blur, so an interior pixel's central difference is its zone's rise.
fn settings(layer: OverviewLayer, passable: Option<f32>) -> OverviewSettings {
    OverviewSettings {
        size: [COLS, ROWS],
        blur_passes: 0,
        layer,
        passable_max_slope_deg: passable,
        ..Default::default()
    }
}

fn pixel(rgb: &[u8], x: u32, y: u32) -> [u8; 3] {
    let i = ((y * COLS + x) * 3) as usize;
    [rgb[i], rgb[i + 1], rgb[i + 2]]
}

fn near(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(&p, q)| p.abs_diff(q) <= 1)
}

/// The zone's slope in degrees, and its interior columns (their neighbors are in the same zone).
fn zone(z: usize) -> (f32, std::ops::Range<u32>) {
    let deg = (f64::from(RISE[z]) * f64::from(MPC)).atan().to_degrees() as f32;
    let start = z as u32 * 8 + 1;
    (deg, start..start + 6)
}

#[test]
fn the_slope_ramp_runs_from_green_through_yellow_to_brown() {
    assert_eq!(slope_rgb(0.0), SLOPE_RAMP_RGB[0]);
    assert_eq!(slope_rgb(SLOPE_RAMP_MAX_DEG / 2.0), SLOPE_RAMP_RGB[1]);
    assert_eq!(slope_rgb(SLOPE_RAMP_MAX_DEG), SLOPE_RAMP_RGB[2]);
    assert_eq!(slope_rgb(80.0), SLOPE_RAMP_RGB[2]);
    assert_eq!(slope_rgb(f32::NAN), SLOPE_RAMP_RGB[0]);
    // A quarter of the way blends the first two stops halfway.
    let quarter = slope_rgb(SLOPE_RAMP_MAX_DEG / 4.0);
    for i in 0..3 {
        let mid = (f32::from(SLOPE_RAMP_RGB[0][i]) + f32::from(SLOPE_RAMP_RGB[1][i])) / 2.0;
        assert!((f32::from(quarter[i]) - mid).abs() <= 0.5, "{quarter:?}");
    }
    for stop in SLOPE_RAMP_RGB {
        assert_ne!(stop, IMPASSABLE_RGB);
    }
}

#[test]
fn the_slope_layer_colors_each_pixel_by_its_ground_slope() {
    let source = zones();
    let image = bake_overview(&source, &settings(OverviewLayer::Slope, None)).expect("bake");
    for z in 0..3 {
        let (deg, xs) = zone(z);
        for x in xs {
            for y in 0..ROWS {
                let got = pixel(image.rgb(), x, y);
                assert!(
                    near(got, slope_rgb(deg)),
                    "zone {z} ({x}, {y}): {got:?} for {deg} deg"
                );
            }
        }
    }
    assert!(near(pixel(image.rgb(), 4, 2), SLOPE_RAMP_RGB[0]));
    assert!(near(pixel(image.rgb(), 20, 2), SLOPE_RAMP_RGB[2]));
    // Relief exaggerates shading only: the slope colors are the ground's.
    let steep = OverviewSettings {
        relief: 3.0,
        ..settings(OverviewLayer::Slope, None)
    };
    assert_eq!(bake_overview(&source, &steep).expect("bake"), image);
    // The shaded layer stays gray.
    let shaded = bake_overview(&source, &settings(OverviewLayer::Shaded, None)).expect("bake");
    assert!(shaded.rgb().chunks(3).all(|p| p[0] == p[1] && p[1] == p[2]));
}

#[test]
fn the_passability_hatch_marks_only_ground_steeper_than_the_max() {
    let source = zones();
    let max = 30.0;
    assert!(zone(1).0 < max && zone(2).0 > max);
    for layer in [OverviewLayer::Shaded, OverviewLayer::Slope] {
        let plain = bake_overview(&source, &settings(layer, None)).expect("bake");
        let hatched = bake_overview(&source, &settings(layer, Some(max))).expect("bake");
        let mut marked = 0;
        for z in 0..3 {
            for x in zone(z).1 {
                for y in 0..ROWS {
                    let (got, under) = (pixel(hatched.rgb(), x, y), pixel(plain.rgb(), x, y));
                    if z == 2 && (x + y).is_multiple_of(IMPASSABLE_HATCH_PIXELS) {
                        assert_eq!(got, IMPASSABLE_RGB, "{layer:?} ({x}, {y})");
                        marked += 1;
                    } else {
                        assert_eq!(got, under, "{layer:?} ({x}, {y}) keeps the layer");
                    }
                }
            }
        }
        assert!(marked >= 6, "{layer:?}: {marked}");
        // A maximum above every slope of the fixture hatches nothing.
        let lenient = bake_overview(&source, &settings(layer, Some(89.0))).expect("bake");
        assert_eq!(lenient, plain);
    }
}

#[test]
fn a_passable_slope_outside_zero_to_ninety_is_refused() {
    let source = zones();
    for bad in [0.0, -1.0, 90.0, 120.0, f32::NAN, f32::INFINITY] {
        let err = bake_overview(&source, &settings(OverviewLayer::Slope, Some(bad))).expect_err("refused");
        assert!(err.to_string().contains("passable slope"), "{bad}: {err}");
    }
}

#[test]
fn a_shaded_bake_without_a_hatch_records_the_legacy_settings() {
    let legacy = [
        "ambient",
        "blur_passes",
        "contour_step_m",
        "contrast",
        "fit",
        "frame_pixels",
        "light",
        "relief",
        "size",
    ];
    let keys = |s: &OverviewSettings| {
        let mut k: Vec<String> = settings_json(s)
            .as_object()
            .expect("object")
            .keys()
            .cloned()
            .collect();
        k.sort();
        k
    };
    assert_eq!(keys(&OverviewSettings::default()), legacy);
    let slope = settings(OverviewLayer::Slope, Some(35.0));
    let json = settings_json(&slope);
    assert_eq!(json["layer"], "slope");
    assert_eq!(json["passable_max_slope_deg"], 35.0);
    assert_eq!(keys(&slope).len(), legacy.len() + 2);
    assert_eq!(OverviewLayer::parse("slope"), Some(OverviewLayer::Slope));
    assert_eq!(
        OverviewLayer::parse(OverviewLayer::Shaded.as_str()),
        Some(OverviewLayer::Shaded)
    );
    assert_eq!(OverviewLayer::parse("steep"), None);
}

#[test]
fn preserve_aspect_passability_hatch_aligns_with_image_pixels() {
    let source = zones();
    // 24x6 source inside a 24x24 preserve-aspect output centers at content_px = [0, 9, 24, 6]:
    // row offset 9 is not a multiple of 4, so image-space (px + py) % 4 differs from content-local.
    let s = OverviewSettings {
        size: [24, 24],
        fit: OverviewFit::PreserveAspect,
        blur_passes: 0,
        layer: OverviewLayer::Slope,
        passable_max_slope_deg: Some(30.0),
        ..Default::default()
    };
    let baked = bake_overview_registered(&source, &s, |_| std::ops::ControlFlow::Continue(())).expect("bake");
    let [cx, cy, cw, ch] = baked.mapping.content_px;
    assert_eq!([cx, cy, cw, ch], [0, 9, 24, 6]);
    let [w, _] = baked.image.dimensions();
    let rgb = baked.image.rgb();
    let at = |px: u32, py: u32| -> [u8; 3] {
        let i = ((py * w + px) * 3) as usize;
        [rgb[i], rgb[i + 1], rgb[i + 2]]
    };
    let mut hatched = 0usize;
    for x in zone(2).1 {
        for y in 0..ch {
            let (px, py) = (cx + x, cy + y);
            let got = at(px, py);
            if (px + py).is_multiple_of(IMPASSABLE_HATCH_PIXELS) {
                assert_eq!(got, IMPASSABLE_RGB, "image pixel ({px}, {py}) must be hatched");
                hatched += 1;
            } else {
                assert_ne!(
                    got, IMPASSABLE_RGB,
                    "image pixel ({px}, {py}) must keep the layer"
                );
            }
        }
    }
    assert!(hatched >= 6, "expected hatched pixels, got {hatched}");
}

#[test]
fn read_overview_descriptor_validates_layer_and_passable_slope() {
    let stamped = |settings_val: serde_json::Value| -> Vec<u8> {
        let mut doc = serde_json::json!({
            "overview_descriptor": 2,
            "algorithm": 1,
            "cache_key": "0000000000000000000000000000000000000000000000000000000000000000",
            "presentation_only": true,
            "settings": settings_val,
        });
        let digest = descriptor_digest(&doc);
        doc.as_object_mut()
            .expect("object")
            .insert("descriptor_digest".into(), serde_json::Value::String(digest));
        serde_json::to_vec(&doc).expect("json")
    };

    for ok in [
        serde_json::json!({"layer": "shaded"}),
        serde_json::json!({"layer": "slope", "passable_max_slope_deg": 35.0}),
    ] {
        read_overview_descriptor(&stamped(ok)).expect("valid settings accepted");
    }

    for bad in [
        serde_json::json!(42),
        serde_json::json!({"layer": "steep"}),
        serde_json::json!({"layer": 1}),
        serde_json::json!({"passable_max_slope_deg": 0.0}),
        serde_json::json!({"passable_max_slope_deg": -5.0}),
        serde_json::json!({"passable_max_slope_deg": 90.0}),
        serde_json::json!({"passable_max_slope_deg": 120.0}),
        serde_json::json!({"passable_max_slope_deg": "steep"}),
        serde_json::json!({"passable_max_slope_deg": null}),
    ] {
        let err = read_overview_descriptor(&stamped(bad.clone()))
            .expect_err(&format!("must refuse bad settings {bad}"));
        assert_eq!(err.code, "terrain_overview_settings", "{bad}: {err}");
    }

    // publish_overview refuses invalid settings without writing files.
    let dir = regia_test_utils::unique_temp_dir("overview_slope_publish_bad");
    std::fs::create_dir_all(&dir).expect("dir");
    let png = dir.join("bad.png");
    let source = zones();
    let job = OverviewJob {
        source: &source,
        source_path: "zones.json".into(),
        source_digest: String::new(),
        settings: settings(OverviewLayer::Slope, Some(0.0)),
        markers: Vec::new(),
    };
    let err = publish_overview(&job, &png, |_| std::ops::ControlFlow::Continue(()))
        .expect_err("invalid passable_max_slope_deg refused");
    assert!(err.to_string().contains("passable slope"), "{err}");
    assert!(!png.exists());
    let _ = std::fs::remove_dir_all(&dir);
}
