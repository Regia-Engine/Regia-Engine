// SPDX-License-Identifier: MPL-2.0
//! Minimum-spacing rule scatter, existing class transforms and external exclusions.
use regia_terrain::rules::{InputRange, RuleInput, RuleInputs, ScatterRule, TerrainRuleSet, bake_layers};
use regia_terrain::scatter::placement::PlacementInputs;
use regia_terrain::scatter::rules::{ExclusionPoint, RuleScatterInputs, place_rules};
use regia_terrain::{ScatterClass, ScatterExclusion, ScatterMeshRef, ScatterSet, TerrainMap};
fn terrain() -> TerrainMap {
    TerrainMap::from_heights(
        33,
        33,
        (0..1089).map(|i| (i % 33) as f32 * 0.1).collect(),
        32.0,
        4.0,
        0.0,
    )
    .expect("map")
}
fn set() -> ScatterSet {
    ScatterSet {
        version: regia_terrain::scatter::SCATTER_SET_VERSION,
        seed: 20,
        placement_origin: Default::default(),
        classes: vec![ScatterClass {
            name: "stones".into(),
            align_to_normal: 1.0,
            tilt_max: 1.0,
            tilt_jitter: 0.0,
            height_min: 0.1,
            height_max: 3.1,
            yaw_jitter: 1.5,
            meshes: vec![ScatterMeshRef {
                mesh: "stone.glb".into(),
                weight: 1.0,
                min_scale: 0.5,
                max_scale: 1.5,
                scale_bias: 2.0,
            }],
            ..Default::default()
        }],
    }
}
fn recipe() -> TerrainRuleSet {
    TerrainRuleSet {
        seed: 1234,
        scatter: vec![ScatterRule {
            name: "stones".into(),
            class: "stones".into(),
            min_spacing: 2.0,
            exclusion_radius: 1.0,
            ..Default::default()
        }],
        ..Default::default()
    }
}
fn inputs(map: &TerrainMap) -> RuleScatterInputs<'_> {
    RuleScatterInputs {
        placement: PlacementInputs {
            map,
            holes: None,
            layers: None,
            density_maps: None,
        },
        masks: RuleInputs::default(),
        external: &[],
        corridors: &[],
    }
}
#[test]
fn poisson_respects_spacing_external_sets_and_capsule_corridors() {
    let map = terrain();
    let recipe = recipe();
    let zones = [ScatterExclusion {
        points: vec![[-16.0, 0.0], [16.0, 0.0]],
        radius: 2.0,
    }];
    let external = [ExclusionPoint {
        position: [4.0, 5.0],
        radius: 3.0,
    }];
    let result = place_rules(
        &recipe,
        &set(),
        RuleScatterInputs {
            external: &external,
            corridors: &zones,
            ..inputs(&map)
        },
    )
    .expect("scatter");
    assert!(result.instances.len() > 40);
    for (i, a) in result.instances.iter().enumerate() {
        assert!(!zones[0].contains(a.position[0], a.position[2]));
        assert!((a.position[0] - 4.0).powi(2) + (a.position[2] - 5.0).powi(2) >= 16.0);
        assert!((0.5..=1.5).contains(&a.scale));
        assert!((0.0..1.5).contains(&a.yaw));
        assert!(a.up[0] < -0.05 && a.up[1] > 0.99);
        for b in &result.instances[..i] {
            let d2 = (a.position[0] - b.position[0]).powi(2) + (a.position[2] - b.position[2]).powi(2);
            assert!(d2 >= 4.0, "{d2} violates spacing");
        }
    }
    assert_eq!(
        result,
        place_rules(
            &recipe,
            &set(),
            RuleScatterInputs {
                external: &external,
                corridors: &zones,
                ..inputs(&map)
            }
        )
        .expect("repeat")
    );
}
#[test]
fn density_reads_baked_weights_and_does_not_bridge_zero_regions() {
    let map = terrain();
    let weights = bake_layers(&map, &TerrainRuleSet::default(), 2, RuleInputs::default())
        .expect("weights")
        .weights;
    let mut recipe = recipe();
    recipe.scatter[0].ranges = vec![InputRange {
        input: RuleInput::LayerWeight(1),
        min: 0.1,
        max: 1.0,
        falloff: 0.0,
    }];
    let missing = place_rules(&recipe, &set(), inputs(&map)).expect("missing");
    assert!(missing.instances.is_empty());
    assert_eq!(missing.missing[0].inputs, vec![RuleInput::LayerWeight(1)]);
    let no = place_rules(
        &recipe,
        &set(),
        RuleScatterInputs {
            masks: RuleInputs {
                layer_weights: Some(&weights),
                ..Default::default()
            },
            ..inputs(&map)
        },
    )
    .expect("zero weights");
    assert!(no.instances.is_empty() && no.missing.is_empty());
    recipe.scatter[0].ranges = vec![InputRange {
        input: RuleInput::Wetness,
        min: 0.5,
        max: 1.0,
        falloff: 0.0,
    }];
    let wet: Vec<_> = (0..1089)
        .map(|i| if i % 33 < 7 || i % 33 > 25 { 1.0 } else { 0.0 })
        .collect();
    let result = place_rules(
        &recipe,
        &set(),
        RuleScatterInputs {
            masks: RuleInputs {
                wetness: Some(&wet),
                ..Default::default()
            },
            ..inputs(&map)
        },
    )
    .expect("islands");
    assert!(result.instances.iter().any(|i| i.position[0] < -10.0));
    assert!(result.instances.iter().any(|i| i.position[0] > 10.0));
    assert!(result.instances.iter().all(|i| i.position[0].abs() > 8.5));
}
#[test]
fn scatter_hash_is_platform_pinned_and_tiny_spacing_is_bounded() {
    let map = terrain();
    let result = place_rules(&recipe(), &set(), inputs(&map)).expect("scatter");
    eprintln!("scatter hash {} count {}", result.hash(), result.instances.len());
    assert_eq!(
        result.hash(),
        "12cc406ca1f36df4c992c04e14607624c797d3fe66fadde21a2ea08a4b7ca11e"
    );
    let mut invalid = recipe();
    invalid.scatter[0].min_spacing = 0.00001;
    assert!(place_rules(&invalid, &set(), inputs(&map)).is_err());
}

#[test]
fn ordered_rules_exclude_other_sets_and_persist_exact_existing_jitter() {
    let map = terrain();
    let mut set = set();
    let mut second = set.classes[0].clone();
    second.name = "trees".into();
    set.classes.push(second);
    let mut recipe = recipe();
    recipe.scatter[0].exclusion_radius = 1.5;
    recipe.scatter[0].density = 0.35;
    recipe.scatter.push(ScatterRule {
        name: "trees".into(),
        class: "trees".into(),
        min_spacing: 2.0,
        exclusion_radius: 1.5,
        order: 1,
        ..Default::default()
    });
    let result = place_rules(&recipe, &set, inputs(&map)).expect("sets");
    assert!(result.instances.iter().any(|p| p.class == 0));
    assert!(result.instances.iter().any(|p| p.class == 1));
    for a in result.instances.iter().filter(|p| p.class == 0) {
        for b in result.instances.iter().filter(|p| p.class == 1) {
            let x = f64::from(a.position[0]) - f64::from(b.position[0]);
            let z = f64::from(a.position[2]) - f64::from(b.position[2]);
            assert!(x * x + z * z >= 9.0);
        }
    }
    let stroke = result.painted_stroke(&map, &set).expect("existing journal");
    let mut store = regia_terrain::PaintedScatter::new();
    stroke.restore(&mut store, false);
    assert_eq!(store.len(), result.instances.len());
    let back = regia_terrain::PaintedScatter::from_bytes(&store.to_bytes().expect("bytes"))
        .expect("existing persisted data");
    assert_eq!(back, store);
    stroke.restore(&mut store, true);
    assert!(store.is_empty());
}

#[test]
fn multiple_rules_for_one_class_share_the_larger_minimum_spacing() {
    let map = terrain();
    let set = set();
    let mut recipe = recipe();
    recipe.scatter[0].exclusion_radius = 0.0;
    let first_count = place_rules(&recipe, &set, inputs(&map))
        .expect("first rule")
        .instances
        .len();
    recipe.scatter.push(ScatterRule {
        min_spacing: 3.0,
        order: 1,
        ..recipe.scatter[0].clone()
    });
    let result = place_rules(&recipe, &set, inputs(&map)).expect("same class rules");
    for (i, a) in result.instances.iter().enumerate() {
        for b in &result.instances[..i] {
            let x = f64::from(a.position[0]) - f64::from(b.position[0]);
            let z = f64::from(a.position[2]) - f64::from(b.position[2]);
            assert!(x * x + z * z >= if i >= first_count { 9.0 } else { 4.0 });
        }
    }
}

#[test]
fn tilt_jitter_changes_only_orientation_and_preserves_persisted_draws() {
    let map = terrain();
    let mut set = set();
    let recipe = recipe();
    let aligned = place_rules(&recipe, &set, inputs(&map)).expect("aligned");
    set.classes[0].tilt_jitter = 0.15;
    let jittered = place_rules(&recipe, &set, inputs(&map)).expect("jittered");
    assert_eq!(aligned.instances.len(), jittered.instances.len());
    assert!(
        aligned
            .instances
            .iter()
            .zip(&jittered.instances)
            .any(|(a, b)| a.up != b.up)
    );
    for (a, b) in aligned.instances.iter().zip(&jittered.instances) {
        assert_eq!(
            (a.position, a.normal, a.yaw, a.scale, a.shade),
            (b.position, b.normal, b.yaw, b.scale, b.shade)
        );
        let norm = b.up.iter().map(|v| v * v).sum::<f32>();
        assert!((norm - 1.0).abs() < 1e-5);
    }
    assert_eq!(
        aligned.painted, jittered.painted,
        "original random draws remain available to the existing renderer"
    );
}
