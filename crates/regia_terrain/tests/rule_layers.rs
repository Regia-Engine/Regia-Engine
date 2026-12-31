// SPDX-License-Identifier: MPL-2.0
//! Rule-layer acceptance: integer normalization, hard supports and optional-map reporting.
use regia_terrain::{TerrainMap, cover, rules::*};

fn terrain() -> TerrainMap {
    TerrainMap::from_heights(
        9,
        9,
        (0..81)
            .map(|i| {
                let x = (i % 9) as f32;
                if x < 4.0 { 0.0 } else { (x - 4.0) * 2.0 }
            })
            .collect(),
        8.0,
        20.0,
        0.0,
    )
    .expect("terrain")
}
#[test]
fn edit_layer_material_vectors_reject_overflow_without_capturing_a_sample() {
    let map = terrain();
    let terrain = regia_terrain::Terrain::new(
        &map.to_heightfield(),
        8.0,
        20.0,
        0.0,
        Default::default(),
        1,
        Default::default(),
    )
    .expect("terrain");
    let mut stack = regia_terrain::TerrainEditLayers::new(&terrain.map);
    let before = stack.to_bytes().expect("snapshot");
    assert!(
        stack
            .set_weight_sample(&terrain, None, 0, &[f32::MAX; regia_terrain::MAX_LAYERS])
            .is_err(),
        "finite channels with an overflowing sum are not a material mixture"
    );
    assert_eq!(stack.to_bytes().expect("unchanged stack"), before);
}
#[test]
fn aspect_curvature_sand_and_wetness_use_the_documented_signal_units() {
    let plane = TerrainMap::from_heights(
        9,
        9,
        (0..81)
            .map(|i| (i % 9) as f32 * 2.0 + (i / 9) as f32 * 3.0)
            .collect(),
        8.0,
        64.0,
        0.0,
    )
    .expect("plane");
    let shape = mask(
        &plane,
        &[
            range(RuleInput::Aspect, 5.6, 5.8, 0.0),
            range(RuleInput::Curvature, -0.001, 0.001, 0.0),
        ],
        0,
        RuleInputs::default(),
    )
    .expect("plane shape");
    assert_eq!(shape.values[40], 1.0);
    for (sign, expected) in [(1.0, 1.0), (-1.0, 0.0)] {
        let bowl = TerrainMap::from_heights(
            9,
            9,
            (0..81)
                .map(|i| {
                    let x = (i % 9) as f32 - 4.0;
                    let z = (i / 9) as f32 - 4.0;
                    sign * (x * x + z * z)
                })
                .collect(),
            8.0,
            64.0,
            0.0,
        )
        .expect("quadratic");
        assert_eq!(
            mask(
                &bowl,
                &[range(RuleInput::Curvature, 3.9, 4.1, 0.0)],
                0,
                RuleInputs::default()
            )
            .expect("curvature")
            .values[40],
            expected
        );
    }
    let sand = vec![0.75; 81];
    for (wetness, expected) in [(0.2, 1.0), (0.9, 0.0)] {
        let wetness = vec![wetness; 81];
        let mask = mask(
            &plane,
            &[
                range(RuleInput::SandCoverage, 0.5, 1.0, 0.0),
                range(RuleInput::Wetness, 0.1, 0.3, 0.0),
            ],
            0,
            RuleInputs {
                sand_coverage: Some(&sand),
                wetness: Some(&wetness),
                ..Default::default()
            },
        )
        .expect("cover signals");
        assert_eq!(mask.values[40], expected);
        assert!(mask.missing.is_empty());
    }
}
fn range(input: RuleInput, min: f32, max: f32, falloff: f32) -> InputRange {
    InputRange {
        input,
        min,
        max,
        falloff,
    }
}
fn rule(target_layer: u8, ranges: Vec<InputRange>) -> LayerRule {
    LayerRule {
        name: format!("layer {target_layer}"),
        target_layer,
        ranges,
        ..Default::default()
    }
}
#[test]
fn slope_has_a_hard_lower_support_and_all_texels_sum_to_255() {
    let map = terrain();
    let rules = TerrainRuleSet {
        layers: vec![
            rule(0, vec![]),
            rule(1, vec![range(RuleInput::Slope, 0.8, 1.6, 0.1)]),
        ],
        ..Default::default()
    };
    let baked = bake_layers(&map, &rules, 2, RuleInputs::default()).expect("bake");
    for z in 0..9 {
        for x in 0..9 {
            assert_eq!(
                (0..2).map(|l| u32::from(baked.weights.get(l, x, z))).sum::<u32>(),
                255
            );
            if x < 4 {
                assert_eq!(baked.weights.get(1, x, z), 0);
            }
        }
    }
    assert!(baked.weights.get(1, 7, 4) > 100);
    let round =
        regia_terrain::LayerWeightMap::from_bytes(&baked.weights.to_bytes().expect("bytes")).expect("load");
    assert_eq!(round, baked.weights);
}
#[test]
fn snow_rule_reads_the_actual_r6_coverage() {
    let map = terrain();
    let snow = cover::snow(
        &map,
        &cover::SnowSettings {
            altitude_min_m: -20.0,
            altitude_fade_m: 1.0,
            wind_strength: 0.0,
            ..Default::default()
        },
        cover::CoverInputs::default(),
    )
    .expect("snow");
    let rules = TerrainRuleSet {
        layers: vec![rule(1, vec![range(RuleInput::SnowCoverage, 0.1, 1.0, 0.0)])],
        ..Default::default()
    };
    let baked = bake_layers(
        &map,
        &rules,
        2,
        RuleInputs {
            snow_coverage: Some(&snow.coverage.values),
            ..Default::default()
        },
    )
    .expect("bake");
    for (i, v) in snow.coverage.values.iter().enumerate() {
        assert_eq!(
            baked.weights.get(1, i as u32 % 9, i as u32 / 9),
            if *v >= 0.1 { 255 } else { 0 }
        );
    }
    assert!(baked.weights.plane(1).expect("plane").contains(&255));
    assert!(baked.weights.plane(1).expect("plane").contains(&0));
}
#[test]
fn missing_inputs_skip_whole_rules_and_name_every_missing_input() {
    let map = terrain();
    let rules = TerrainRuleSet {
        layers: vec![rule(
            1,
            vec![
                range(RuleInput::Flow, 0.0, 1.0, 0.0),
                range(RuleInput::Wetness, 0.0, 1.0, 0.0),
            ],
        )],
        ..Default::default()
    };
    let baked = bake_layers(&map, &rules, 2, RuleInputs::default()).expect("skip");
    assert_eq!(baked.missing.len(), 1);
    assert_eq!(baked.missing[0].inputs, vec![RuleInput::Flow, RuleInput::Wetness]);
    assert!(
        baked
            .weights
            .plane(0)
            .expect("fallback")
            .iter()
            .all(|v| *v == 255)
    );
    let zeros = vec![0.0; 81];
    let present = bake_layers(
        &map,
        &rules,
        2,
        RuleInputs {
            flow: Some(&zeros),
            wetness: Some(&zeros),
            ..Default::default()
        },
    )
    .expect("present zero-valued rasters are distinct from absent");
    assert!(present.missing.is_empty());
    assert!(present.weights.plane(1).expect("layer").iter().all(|v| *v == 255));
}
#[test]
fn malformed_inputs_and_bad_rules_are_refused_without_panicking() {
    let map = terrain();
    let rules = TerrainRuleSet::default();
    assert!(
        bake_layers(
            &map,
            &rules,
            2,
            RuleInputs {
                flow: Some(&[0.0]),
                ..Default::default()
            }
        )
        .is_err()
    );
    let mut bad = rules.clone();
    bad.layers.push(rule(2, vec![]));
    assert!(bake_layers(&map, &bad, 2, RuleInputs::default()).is_err());
    bad.layers[0] = rule(1, vec![range(RuleInput::LayerWeight(0), 0.0, 1.0, 0.0)]);
    assert!(bad.validate().is_err(), "no cyclic layer inputs");
    bad.layers[0] = rule(1, vec![range(RuleInput::Height, f32::NAN, 1.0, 0.0)]);
    assert!(bad.validate().is_err());
    assert!(TerrainRuleSet::from_ron("(version:2,seed:0,fallback_layer:0,layers:[],scatter:[])").is_err());
}
#[test]
fn masks_have_smooth_inside_falloffs_and_reproducible_noise() {
    let band = range(RuleInput::Height, 0.0, 10.0, 2.0);
    assert_eq!(band.coverage(-0.1), 0.0);
    assert_eq!(band.coverage(0.0), 0.0);
    assert_eq!(band.coverage(1.0), 0.5);
    assert_eq!(band.coverage(5.0), 1.0);
    assert_eq!(band.coverage(9.0), 0.5);
    let map = terrain();
    let ranges = vec![range(RuleInput::Noise, 0.1, 0.9, 0.3)];
    let a = mask(&map, &ranges, 123, RuleInputs::default()).expect("mask");
    assert_eq!(
        a,
        mask(&map, &ranges, 123, RuleInputs::default()).expect("same mask")
    );
    assert_ne!(
        a.values,
        mask(&map, &ranges, 124, RuleInputs::default())
            .expect("changed seed")
            .values
    );
}
#[test]
fn largest_remainders_have_stable_lower_index_ties_and_order() {
    let map = terrain();
    let rules = TerrainRuleSet {
        layers: (0..6).map(|i| rule(i, vec![])).collect(),
        ..Default::default()
    };
    let baked = bake_layers(&map, &rules, 6, RuleInputs::default()).expect("bake");
    assert_eq!(
        (0..6).map(|l| baked.weights.get(l, 0, 0)).collect::<Vec<_>>(),
        vec![43, 43, 43, 42, 42, 42]
    );
    let ron = rules.to_ron().expect("serialize");
    assert_eq!(TerrainRuleSet::from_ron(&ron).expect("parse"), rules);
}
#[test]
fn layer_hash_is_platform_pinned() {
    let rules = TerrainRuleSet {
        seed: 9123,
        layers: vec![
            rule(0, vec![]),
            rule(1, vec![range(RuleInput::Noise, 0.15, 0.9, 0.2)]),
            rule(2, vec![range(RuleInput::Height, 0.0, 8.0, 2.0)]),
        ],
        ..Default::default()
    };
    let baked = bake_layers(&terrain(), &rules, 3, RuleInputs::default()).expect("bake");
    eprintln!("layer hash {}", baked.hash());
    assert_eq!(
        baked.hash(),
        "8cb5656c30ec6540e553b912fef25744bda2b9d62a4e26bae534d7d897f235dc"
    );
}

#[test]
fn r1_map_values_connect_without_resampling_and_cancellation_is_atomic() {
    let map = terrain();
    let erosion = regia_terrain::ErosionMapSet::zeros([9, 9]);
    let flow = erosion.values(regia_terrain::TerrainErosionMap::Flow);
    let deposit = erosion.values(regia_terrain::TerrainErosionMap::Deposit);
    let loose = erosion.values(regia_terrain::TerrainErosionMap::Loose);
    let rules = TerrainRuleSet {
        layers: vec![rule(
            1,
            vec![
                range(RuleInput::Flow, 0.0, 1.0, 0.0),
                range(RuleInput::Deposition, 0.0, 1.0, 0.0),
                range(RuleInput::LooseMaterial, 0.0, 1.0, 0.0),
            ],
        )],
        ..Default::default()
    };
    let inputs = RuleInputs {
        flow: Some(&flow),
        deposition: Some(&deposit),
        loose_material: Some(&loose),
        ..Default::default()
    };
    let baked = bake_layers(&map, &rules, 2, inputs).expect("R1 map hookup");
    assert!(baked.missing.is_empty());
    assert_eq!(baked.weights.get(1, 4, 4), 255);
    assert!(bake_layers_cancellable(&map, &rules, 2, inputs, &|| true).is_err());
}

#[test]
fn recipe_loader_mutations_never_panic_and_accepted_text_round_trips() {
    let text =
        include_str!("../../regia_agent/tests/fixtures/format-corpus/terrain-layer-rules/v1.layerrules.ron");
    let fixture = TerrainRuleSet::from_ron(text).expect("fixture");
    assert_eq!(
        TerrainRuleSet::from_ron(&fixture.to_ron().expect("canonical")).expect("reload"),
        fixture
    );
    let mut rng = regia_core::math::Rng::new(0x16093);
    for _ in 0..1024 {
        let mut bytes = text.as_bytes().to_vec();
        let index = rng.next_u32() as usize % bytes.len();
        bytes[index] ^= (rng.next_u32() as u8) | 1;
        if let Ok(text) = std::str::from_utf8(&bytes)
            && let Ok(value) = TerrainRuleSet::from_ron(text)
        {
            let canonical = value.to_ron().expect("accepted recipe serializes");
            assert_eq!(
                TerrainRuleSet::from_ron(&canonical).expect("canonical reload"),
                value
            );
        }
    }
}

#[test]
fn saturated_cover_stays_covered_and_full_domain_ranges_keep_endpoints() {
    for input in [
        RuleInput::SnowCoverage,
        RuleInput::SandCoverage,
        RuleInput::Wetness,
        RuleInput::Noise,
        RuleInput::LayerWeight(0),
    ] {
        let all = range(input, 0.0, 1.0, 0.2);
        assert_eq!(all.coverage(0.0), 1.0);
        assert_eq!(all.coverage(1.0), 1.0);
        let high = range(input, 0.2, 1.0, 0.1);
        assert_eq!(high.coverage(0.2), 0.0);
        assert_eq!(high.coverage(1.0), 1.0);
        assert!(high.coverage(0.25) > 0.49 && high.coverage(0.25) < 0.51);
    }
}
