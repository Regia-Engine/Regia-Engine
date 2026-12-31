// SPDX-License-Identifier: MPL-2.0
//! Offline cover acceptance over synthetic heightfields.
use regia_terrain::water_body::shore::ShoreField;
use regia_terrain::{
    TerrainMap,
    cover::{self, CoverInputs, SandSettings, SnowSettings, WetBandSettings},
};

fn map(f: impl Fn(u32, u32) -> f32) -> TerrainMap {
    let heights = (0..9)
        .flat_map(|z| (0..9).map(move |x| (x, z)))
        .map(|(x, z)| f(x, z))
        .collect();
    TerrainMap::from_heights(9, 9, heights, 8.0, 20.0, -10.0).expect("fixture")
}
#[test]
fn steep_faces_hold_neither_snow_nor_sand() {
    let m = map(|x, _| 2.0 * x as f32);
    let snow = cover::snow(&m, &SnowSettings::default(), CoverInputs::default()).expect("snow");
    let sand = cover::sand(&m, &SandSettings::default(), CoverInputs::default()).expect("sand");
    assert!(
        snow.depth
            .values
            .iter()
            .chain(&snow.coverage.values)
            .all(|v| *v == 0.0)
    );
    assert!(
        sand.depth
            .values
            .iter()
            .chain(&sand.coverage.values)
            .all(|v| *v == 0.0)
    );
}
#[test]
fn wet_band_is_saturated_monotone_and_local() {
    let m = map(|x, _| (x as f32 - 2.0) * 0.25);
    let shore = ShoreField::bake_terrain(
        &m,
        0.0,
        m.world_min(),
        m.world_max(),
        regia_terrain::water_body::shore::DEFAULT_SWELL_PERIOD,
    )
    .expect("shore");
    let wet = cover::wet_band(&m, &shore, &WetBandSettings::default()).expect("wet");
    assert_eq!(wet.values[0], 1.0);
    assert!(wet.values[..9].windows(2).all(|v| v[1] <= v[0]));
    assert_eq!(wet.values[8], 0.0);
    let swash = cover::wet_band(
        &m,
        &shore,
        &WetBandSettings {
            recent_swash_m: 0.5,
            ..Default::default()
        },
    )
    .expect("swash");
    assert!(swash.values.iter().zip(&wet.values).all(|(a, b)| a >= b));
}
#[test]
fn cover_hashes_are_fixed_and_optional_maps_are_checked() {
    let m = map(|x, z| ((x as i32 - 4).pow(2) + (z as i32 - 4).pow(2)) as f32 * 0.04);
    let snow = cover::snow(&m, &SnowSettings::default(), CoverInputs::default()).expect("snow");
    let sand = cover::sand(&m, &SandSettings::default(), CoverInputs::default()).expect("sand");
    eprintln!("snow hash {} sand hash {}", snow.hash(), sand.hash());
    assert_eq!(
        snow.hash(),
        "76ea52dbec6abd4136cb48c9596014652ea7cf890d3e7fa6b21aa5d57ead7b17"
    );
    assert_eq!(
        sand.hash(),
        "b9f01f5e65cb2977b066430ffa7f35373e774888472ecfdd263a15bf68bbcf4b"
    );
    assert!(
        cover::snow(
            &m,
            &SnowSettings::default(),
            CoverInputs {
                flow: Some(&[0.0]),
                ..Default::default()
            }
        )
        .is_err()
    );
}
#[test]
fn unstable_snow_collects_at_the_foot() {
    let m = map(|x, _| if x < 4 { 0.0 } else { 0.2 + (x - 4) as f32 * 2.0 });
    let snow = cover::snow(
        &m,
        &SnowSettings {
            altitude_min_m: -10.0,
            altitude_fade_m: 1.0,
            ..Default::default()
        },
        CoverInputs::default(),
    )
    .expect("snow");
    assert!(
        snow.depth.values[3] > snow.depth.values[0],
        "foot receives slide supply"
    );
    assert!(snow.depth.values[5..9].iter().all(|v| *v == 0.0));
}

#[test]
fn sun_wind_hollows_and_erosion_inputs_change_the_expected_supply() {
    let flat = map(|_, _| 0.0);
    let slope = map(|x, _| x as f32 * 0.2);
    let snow_settings = SnowSettings {
        depth_m: 0.05,
        coverage_depth_m: 1.0,
        altitude_min_m: -10.0,
        altitude_fade_m: 1.0,
        sun_direction: [1.0, 0.3, 0.0],
        wind_strength: 0.0,
        ..Default::default()
    };
    let shade = cover::snow(&slope, &snow_settings, CoverInputs::default()).expect("shaded");
    let sunny = cover::snow(
        &slope,
        &SnowSettings {
            sun_direction: [-1.0, 0.3, 0.0],
            ..snow_settings
        },
        CoverInputs::default(),
    )
    .expect("sunny");
    assert!(shade.depth.values[40] > sunny.depth.values[40]);
    let settings = SandSettings {
        depth_m: 0.1,
        coverage_depth_m: 1.0,
        wind_direction: [1.0, 0.0],
        ..Default::default()
    };
    let windward = cover::sand(&slope, &settings, CoverInputs::default()).expect("windward");
    let lee = cover::sand(
        &slope,
        &SandSettings {
            wind_direction: [-1.0, 0.0],
            ..settings
        },
        CoverInputs::default(),
    )
    .expect("lee");
    assert!(lee.depth.values[40] > windward.depth.values[40]);
    let hollow = map(|x, z| ((x as i32 - 4).pow(2) + (z as i32 - 4).pow(2)) as f32 * 0.01);
    let bowl = cover::sand(&hollow, &settings, CoverInputs::default()).expect("hollow");
    let plain = cover::sand(&flat, &settings, CoverInputs::default()).expect("flat");
    assert!(bowl.depth.values[40] > plain.depth.values[40]);
    let deposit = vec![0.25; 81];
    let loose = vec![0.125; 81];
    let flow = vec![1.0; 81];
    let richer = cover::sand(
        &flat,
        &settings,
        CoverInputs {
            deposition: Some(&deposit),
            loose_material: Some(&loose),
            ..Default::default()
        },
    )
    .expect("supplied");
    assert!((richer.depth.values[40] - plain.depth.values[40] - 0.375).abs() < 1e-6);
    let scoured = cover::sand(
        &flat,
        &settings,
        CoverInputs {
            flow: Some(&flow),
            ..Default::default()
        },
    )
    .expect("flow");
    assert!(scoured.depth.values.iter().all(|v| *v == 0.0));
}
#[test]
fn repose_and_slide_limits_are_configurable_and_exclude_every_sample() {
    for degrees in [5.0_f32, 20.0, 33.0, 45.0, 70.0] {
        let (sin, cos) = regia_core::math::det_sin_cos(degrees * std::f32::consts::PI / 180.0);
        let m = map(|x, _| x as f32 * (sin / cos));
        let sand = cover::sand(
            &m,
            &SandSettings {
                repose_angle_deg: degrees - 1.0,
                ..Default::default()
            },
            CoverInputs::default(),
        )
        .expect("repose");
        let snow = cover::snow(
            &m,
            &SnowSettings {
                slide_limit_deg: degrees - 1.0,
                ..Default::default()
            },
            CoverInputs::default(),
        )
        .expect("slide");
        assert!(
            sand.coverage
                .values
                .iter()
                .chain(&snow.depth.values)
                .all(|v| *v == 0.0),
            "{degrees}"
        );
        let stable = cover::sand(
            &m,
            &SandSettings {
                repose_angle_deg: degrees + 1.0,
                wind_strength: 0.0,
                ..Default::default()
            },
            CoverInputs::default(),
        )
        .expect("stable");
        assert!(stable.depth.values.iter().all(|v| *v > 0.0));
    }
}
#[test]
fn wet_band_requires_local_shore_and_wider_capillaries_reach_higher() {
    let m = map(|x, _| x as f32 * 0.25 - 0.5);
    let shore = ShoreField::bake_terrain(
        &m,
        0.0,
        [-4.0, -4.0],
        [0.0, 4.0],
        regia_terrain::water_body::shore::DEFAULT_SWELL_PERIOD,
    )
    .expect("local shore");
    let narrow = cover::wet_band(
        &m,
        &shore,
        &WetBandSettings {
            capillary_rise_m: 0.5,
            ..Default::default()
        },
    )
    .expect("narrow");
    let wide = cover::wet_band(
        &m,
        &shore,
        &WetBandSettings {
            capillary_rise_m: 2.0,
            ..Default::default()
        },
    )
    .expect("wide");
    assert!(wide.values.iter().zip(&narrow.values).all(|(a, b)| a >= b));
    assert!(wide.values[3] > narrow.values[3]);
    for z in 0..9 {
        assert!(wide.values[z * 9 + 5..z * 9 + 9].iter().all(|v| *v == 0.0));
    }
    assert_eq!(
        wide,
        cover::wet_band(
            &m,
            &shore,
            &WetBandSettings {
                capillary_rise_m: 2.0,
                ..Default::default()
            }
        )
        .expect("repeat")
    );
}
#[test]
fn rasters_pack_and_export_without_inventing_a_format() {
    let m = map(|_, _| 0.0);
    let snow = cover::snow(&m, &SnowSettings::default(), CoverInputs::default()).expect("snow");
    let maps = cover::TerrainCoverMaps {
        snow: Some(snow.clone()),
        ..Default::default()
    };
    let image = maps.packed(&m).expect("pack");
    assert_eq!((image.width, image.height), (9, 9));
    for (pixel, value) in image.data.as_chunks::<4>().0.iter().zip(&snow.coverage.values) {
        assert_eq!(pixel[0], (f64::from(*value) * 255.0).round() as u8);
        assert_eq!(&pixel[1..], [0, 0, 255]);
    }
    let mask = snow.depth.mask_u16(1.0).expect("existing u16 mask");
    assert_eq!(mask.len(), 81);
    assert!(snow.depth.mask_u16(0.0).is_err());
    assert!(
        cover::snow(
            &m,
            &SnowSettings {
                sun_direction: [0.0; 3],
                ..Default::default()
            },
            CoverInputs::default()
        )
        .is_err()
    );
    assert!(
        cover::sand(
            &m,
            &SandSettings {
                repose_angle_deg: 90.0,
                ..Default::default()
            },
            CoverInputs::default()
        )
        .is_err()
    );
}

#[test]
fn strong_wind_exposes_rock_below_repose() {
    let (sin, cos) = regia_core::math::det_sin_cos(32.0 * std::f32::consts::PI / 180.0);
    let m = map(|x, _| x as f32 * (sin / cos));
    let settings = SandSettings {
        wind_strength: 1.0,
        ..Default::default()
    };
    let windward = cover::sand(&m, &settings, CoverInputs::default()).expect("windward");
    assert!(windward.coverage.values.iter().all(|v| *v == 0.0));
    let lee = cover::sand(
        &m,
        &SandSettings {
            wind_direction: [-1.0, 0.0],
            ..settings
        },
        CoverInputs::default(),
    )
    .expect("lee");
    assert!(lee.coverage.values.iter().all(|v| *v > 0.0));
}

#[test]
fn rectangular_translated_maps_keep_per_axis_metrics() {
    let heights = (0..5)
        .flat_map(|z| (0..9).map(move |x| x as f32 * 0.2 + z as f32 * 0.4))
        .collect();
    let rectangular = TerrainMap::from_heights(9, 5, heights, 8.0, 20.0, 0.0)
        .expect("map")
        .with_world_depth(8.0)
        .expect("depth");
    let shifted = rectangular
        .clone()
        .with_grid_origin([15.0, 15.0])
        .expect("origin");
    assert_eq!(rectangular.sample_spacing(), 1.0);
    assert_eq!(rectangular.sample_spacing_z(), 2.0);
    let settings = SandSettings::default();
    assert_eq!(
        cover::sand(&rectangular, &settings, CoverInputs::default()).expect("cover"),
        cover::sand(&shifted, &settings, CoverInputs::default()).expect("translated")
    );
}

#[test]
fn a_flat_toe_receives_cover_from_an_unstable_equal_height_edge() {
    let m = map(|x, _| if x < 4 { 0.0 } else { (x - 4) as f32 * 2.0 });
    let snow = cover::snow(
        &m,
        &SnowSettings {
            slide_limit_deg: 40.0,
            sun_melt: 0.0,
            wind_strength: 0.0,
            ..Default::default()
        },
        CoverInputs::default(),
    )
    .expect("snow toe");
    let sand = cover::sand(
        &m,
        &SandSettings {
            wind_strength: 0.0,
            ..Default::default()
        },
        CoverInputs::default(),
    )
    .expect("sand toe");
    assert!(snow.depth.values[3] > snow.depth.values[0]);
    assert!(sand.depth.values[3] > sand.depth.values[0]);
    assert!(
        snow.depth.values[4..9]
            .iter()
            .chain(&sand.depth.values[4..9])
            .all(|v| *v == 0.0)
    );
}

#[test]
fn signed_shore_reach_excludes_low_ground_outside_the_baked_water() {
    let m = map(|_, _| -0.5);
    let mut shore = ShoreField::bake_terrain(
        &m,
        0.0,
        m.world_min(),
        m.world_max(),
        regia_terrain::water_body::shore::DEFAULT_SWELL_PERIOD,
    )
    .expect("shore");
    // A body outline or excluded island can mark land even below the terrain's current water level.
    shore.distance.fill(-30.0);
    shore.depth.fill(-1.0);
    let dry = cover::wet_band(&m, &shore, &WetBandSettings::default()).expect("outside body");
    assert!(dry.values.iter().all(|value| *value == 0.0));
    shore.distance.fill(-10.0);
    let fringe = cover::wet_band(&m, &shore, &WetBandSettings::default()).expect("shore fringe");
    assert!(fringe.values.iter().all(|value| *value > 0.0 && *value < 1.0));
    shore.distance.fill(1.0);
    let submerged = cover::wet_band(&m, &shore, &WetBandSettings::default()).expect("inside water");
    assert!(submerged.values.iter().all(|value| *value == 1.0));
}

#[test]
fn wet_band_hash_is_fixed_and_repeatable() {
    let m = map(|x, _| (x as f32 - 2.0) * 0.25);
    let shore = ShoreField::bake_terrain(
        &m,
        0.0,
        m.world_min(),
        m.world_max(),
        regia_terrain::water_body::shore::DEFAULT_SWELL_PERIOD,
    )
    .expect("shore");
    let first = cover::wet_band(&m, &shore, &WetBandSettings::default()).expect("wet");
    let second = cover::wet_band(&m, &shore, &WetBandSettings::default()).expect("repeated wet");
    assert_eq!(first, second);
    let mut hash = blake3::Hasher::new();
    hash.update(&first.width.to_le_bytes());
    hash.update(&first.height.to_le_bytes());
    for value in &first.values {
        hash.update(&value.to_bits().to_le_bytes());
    }
    eprintln!("wetness hash {}", hash.finalize().to_hex());
    assert_eq!(
        hash.finalize().to_hex().as_str(),
        "05f489f0d70a27bcc347d8104da75b5fb5b19bc1f74dc7f8b4f1160cbe379f68"
    );
}
