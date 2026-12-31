// SPDX-License-Identifier: MPL-2.0
//! The `.garment.ron` format (`docs/formats/garment.md`, ADR-16642): the frozen version 1 file loads and
//! writes back unchanged, unknown fields are refused at every depth, and each rule answers its own code.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_physics::cloth::asset::{ClothParams, MapData, SelfCollisionSetting};
use regia_physics::cloth::garment::{
    GARMENT_FORMAT_VERSION, GARMENT_MAP_NAMES, GarmentError, GarmentSolverChoice, GarmentSource, JointPinDef,
    LearnedClothParams, StitchDef, default_xpbd_fallback,
};

/// Every optional block filled in.
const FULL: &str = include_str!("../../regia_agent/tests/fixtures/format-corpus/garment/v1.garment.ron");

/// The least a garment needs.
const MINIMAL: &str = r#"(
    format_version: 1,
    name: "cape",
    solver: Xpbd,
    layers: [(
        name: "cape",
        layer_index: 0,
        sim_mesh: (source: "cape.glb", node: "Cape"),
        pattern_rest: RestMesh3d,
        rest_dihedrals: Flat,
    )],
)"#;

fn full() -> GarmentSource {
    GarmentSource::from_ron_str(FULL).expect("the frozen fixture loads")
}

fn minimal() -> GarmentSource {
    GarmentSource::from_ron_str(MINIMAL).expect("the minimal garment loads")
}

/// `FULL` with the first `from` replaced, which must be there.
fn edited(from: &str, to: &str) -> String {
    assert!(FULL.contains(from), "the fixture has no {from:?}");
    FULL.replacen(from, to, 1)
}

fn refusal(text: &str) -> GarmentError {
    GarmentSource::from_ron_str(text).expect_err(text)
}

/// Applies `change` to the full garment and expects both the check and the writer to answer `code`.
fn expect_code(what: &str, code: &str, change: impl FnOnce(&mut GarmentSource)) {
    let mut garment = full();
    change(&mut garment);
    let error = garment.validate().expect_err(what);
    assert_eq!(error.code(), code, "{what}: {error}");
    assert_eq!(garment.to_ron_string().expect_err(what), error, "{what}");
}

fn expect_ok(what: &str, change: impl FnOnce(&mut GarmentSource)) {
    let mut garment = full();
    change(&mut garment);
    garment.validate().unwrap_or_else(|e| panic!("{what}: {e}"));
}

#[test]
fn canonical_text_reads_back_equal_and_writes_the_same_bytes() {
    for source in [full(), minimal()] {
        let text = source.to_ron_string().expect("writes");
        let again = GarmentSource::from_ron_str(&text).expect("reads its own text");
        assert_eq!(again, source);
        assert_eq!(again.to_ron_string().expect("writes again"), text);
        assert!(!text.contains('\r'));
    }
}

#[test]
fn the_documented_example_loads() {
    let page = include_str!("../../../docs/formats/garment.md");
    let example = page
        .split("```ron\n")
        .nth(1)
        .and_then(|rest| rest.split("```").next())
        .expect("the page has a ron example");
    let garment = GarmentSource::from_ron_str(example).expect("the example is a valid garment");
    assert_eq!(garment.layers.len(), 2);
}

#[test]
fn an_omitted_field_takes_its_default() {
    let garment = minimal();
    assert_eq!(garment.skeleton, None);
    assert_eq!(garment.model, None);
    assert!(garment.stitches.is_empty() && garment.tets.is_none() && garment.lods.is_empty());
    assert_eq!(garment.collision, Default::default());
    assert_eq!(garment.learned_params, LearnedClothParams::default());
    assert_eq!(garment.xpbd_fallback, default_xpbd_fallback());
    let layer = &garment.layers[0];
    assert_eq!((layer.attach_slack, layer.attach_damping), (0.0, 0.0));
    assert!(layer.joint_pins.is_empty());
    assert_eq!(garment.layers[0].layer_gap, 0.004);
    assert_eq!(garment.layers[0].render_mesh, None);
    assert_eq!(GarmentSolverChoice::default(), GarmentSolverChoice::Auto);

    let text = MINIMAL.replace(
        "solver: Xpbd,",
        r#"solver: Xpbd, tets: Some((source: (source: "p.glb", node: "P"), tets: [(0, 1, 2, 3)], density: 90.0)),"#,
    );
    let part = GarmentSource::from_ron_str(&text)
        .expect("loads")
        .tets
        .expect("a tet part");
    assert_eq!((part.youngs_modulus, part.poissons_ratio), (100_000.0, 0.45));
}

#[test]
fn shared_cloth_values_are_read_through_the_strict_readers() {
    let garment = full();
    let params = garment.xpbd_fallback;
    assert_eq!(params.gravity_override, Some([0.0, -9.0, 0.0]));
    assert_eq!(params.strain_cap.map(|c| (c.max, c.min)), Some((1.1, 0.9)));
    assert_eq!(params.tear.map(|t| (t.strain, t.max_per_step)), Some((2.0, 4)));
    assert_eq!(
        params.self_collision,
        SelfCollisionSetting::Spheres { radius: 0.004 }
    );
    assert_eq!((params.substeps, params.wind_scale), (4, 0.5));
    // Not in the file: multipliers of 1, and the `.cloth.ron` default for the rest.
    assert_eq!(
        (
            params.stretch_compliance,
            params.shear_compliance,
            params.bend_compliance
        ),
        (1.0, 1.0, 1.0)
    );
    assert_eq!(params.friction, ClothParams::default().friction);
    assert_eq!(
        garment.lods[0].xpbd_overrides.self_collision,
        Some(SelfCollisionSetting::Off)
    );
    assert_eq!(garment.layers[0].render_mesh.as_ref().map(|m| m.section), Some(1));
    assert_eq!(
        garment.layers[0].maps["standoff"],
        MapData::Dense(vec![-0.01, 0.0, 0.01])
    );
}

#[test]
fn a_stitch_without_a_stiffness_uses_the_garment_default() {
    let garment = full();
    let stiffness = |i: usize| garment.stitches[i].stiffness_or_default(&garment.learned_params);
    assert_eq!(garment.stitches[0].stiffness, Some(1200.0));
    assert_eq!(garment.stitches[1].stiffness, None);
    assert_eq!((stiffness(0), stiffness(1)), (1200.0, 1100.0));
    let text = garment.to_ron_string().expect("writes");
    assert!(text.contains("stiffness: 1200.0"), "{text}");
    assert!(
        !text.contains("stiffness: None") && !text.contains("stiffness: Some"),
        "{text}"
    );
}

#[test]
fn a_newer_version_is_named_before_the_body_is_parsed() {
    let newer = GARMENT_FORMAT_VERSION + 1;
    for text in [
        format!("(format_version: {newer}, fabric: \"wool\")"),
        edited("format_version: 1", &format!("format_version: {newer}")),
    ] {
        let error = refusal(&text);
        assert_eq!(error.code(), "garment_unsupported_version");
        assert!(error.to_string().contains(&newer.to_string()), "{error}");
    }
    assert_eq!(
        refusal(&edited("format_version: 1", "format_version: 0")).code(),
        "garment_asset_invalid"
    );
    assert_eq!(refusal("(name: \"cape\")").code(), "garment_asset_invalid");
    assert_eq!(refusal("").code(), "garment_asset_invalid");
    expect_code("a newer version in memory", "garment_unsupported_version", |g| {
        g.format_version = newer;
    });
}

/// One unknown field per struct and struct variant of the format, the shared `.cloth.ron` types
/// included.
#[test]
fn unknown_fields_are_refused_at_every_depth() {
    let places = [
        ("garment", "name: \"field_coat\","),
        ("model", "path: \"models/cloth_v1.clothnet.bin\","),
        ("layer", "layer_index: 0,"),
        ("sim_mesh", "(source: \"tunic_sim.glb\","),
        ("render_mesh", "(source: \"tunic.glb\","),
        ("UvPattern", "UvPattern(uv_set: 1,"),
        ("Authored", "Authored(default_rad: 0.1,"),
        ("hinge override", "(edge: (18, 19),"),
        ("sparse map", "Sparse(default: 10.0,"),
        ("stitch", "(a_layer: 0,"),
        ("tets", "youngs_modulus: 80000.0,"),
        ("tets source", "(source: \"pad.glb\","),
        ("collision", "proxies: [\"pelvis_cap\", \"spine_cap\"],"),
        ("stand-in", "(joint: \"head\","),
        ("Sphere", "Sphere("),
        ("Capsule", "Capsule(half_height: 0.14,"),
        ("body_mesh", "contact_radius: 0.002,"),
        ("body_mesh mesh", "(source: \"body_col.glb\","),
        ("learned_params", "dt: 0.004,"),
        ("xpbd_fallback", "tether: Some(1.05),"),
        ("strain_cap", "(max: 1.1,"),
        ("self_collision", "Spheres("),
        ("Push", "Push("),
        ("tear", "(strain: 2.0,"),
        ("lod", "distance_m: 12.0,"),
        ("lod layer", "(name: \"tunic\","),
        ("lod sim_mesh", "(source: \"tunic_lod1.glb\","),
        ("lod render_mesh", "node: \"Coat_LOD1_Render\","),
        ("xpbd_overrides", "substeps: Some(3),"),
        ("Aerodynamic", "Aerodynamic(drag: 0.8,"),
        ("learned_overrides", "dt: Some(0.005),"),
    ];
    for (what, place) in places {
        let text = edited(place, &format!("{place} thread_count: 3,"));
        let error = refusal(&text);
        assert_eq!(error.code(), "garment_asset_invalid", "{what}");
        assert!(error.to_string().contains("thread_count"), "{what}: {error}");
    }
}

#[test]
fn a_map_listed_twice_is_refused() {
    let line = "\"tri_ka\": Sparse(default: 20.0, entries: []),";
    let error = refusal(&edited(line, &format!("{line} {line}")));
    assert_eq!(error.code(), "garment_asset_invalid");
    assert!(error.to_string().contains("tri_ka"), "{error}");
}

#[test]
fn numbers_that_overflow_or_are_not_numbers_are_refused() {
    for value in ["NaN", "inf", "-inf", "1e39"] {
        for (field, old) in [
            ("layer_gap", "0.004"),
            ("dt", "0.004"),
            ("youngs_modulus", "80000.0"),
            ("collision_thickness", "0.008"),
            ("distance_m", "12.0"),
            ("angle_rad", "0.65"),
            ("contact_radius", "0.002"),
        ] {
            let text = edited(&format!("{field}: {old}"), &format!("{field}: {value}"));
            assert_eq!(refusal(&text).code(), "garment_asset_invalid", "{field}: {value}");
        }
    }
}

#[test]
fn top_level_rules() {
    let code = "garment_asset_invalid";
    expect_code("empty name", code, |g| g.name = " ".into());
    expect_ok("longest name", |g| g.name = "n".repeat(128));
    expect_code("name too long", code, |g| g.name = "n".repeat(129));
    expect_code("empty skeleton", code, |g| g.skeleton = Some(String::new()));
    expect_code("empty model path", code, |g| {
        g.model.as_mut().unwrap().path.clear();
    });
    for hash in ["", "AB", &"A".repeat(64), &"g".repeat(64), &"0".repeat(65)] {
        expect_code("bad model hash", code, |g| {
            g.model.as_mut().unwrap().blake3 = hash.to_owned();
        });
    }
}

#[test]
fn a_solver_that_can_run_the_learned_model_needs_one() {
    for (solver, needs) in [
        (GarmentSolverChoice::Auto, true),
        (GarmentSolverChoice::LearnedGpu, true),
        (GarmentSolverChoice::Xpbd, false),
        (GarmentSolverChoice::Skinned, false),
    ] {
        let mut garment = minimal();
        garment.solver = solver;
        assert_eq!(garment.validate().is_err(), needs, "{solver:?}");

        let mut garment = full();
        garment.model = None;
        garment.solver = GarmentSolverChoice::Xpbd;
        garment.lods[0].preferred_solver = solver;
        garment.lods[0].layers.clear();
        assert_eq!(garment.validate().is_err(), needs, "LOD {solver:?}");
    }
}

#[test]
fn layer_rules() {
    let code = "garment_bad_layer";
    expect_code("no layers", code, |g| g.layers.clear());
    expect_code("repeated name", code, |g| g.layers[1].name = "tunic".into());
    expect_code("empty name", code, |g| g.layers[1].name.clear());
    expect_code("name too long", code, |g| g.layers[2].name = "n".repeat(65));
    let layers = |count: usize| {
        let mut garment = minimal();
        let layer = garment.layers[0].clone();
        garment.layers = (0..count)
            .map(|i| {
                let mut layer = layer.clone();
                layer.name = format!("layer{i}");
                layer
            })
            .collect();
        garment.validate().map_err(|e| e.code())
    };
    assert_eq!(layers(16), Ok(()));
    assert_eq!(layers(17), Err(code));

    let code = "garment_asset_invalid";
    expect_code("empty mesh source", code, |g| {
        g.layers[0].sim_mesh.source.clear();
    });
    expect_code("empty mesh node", code, |g| g.layers[0].sim_mesh.node.clear());
    expect_code("empty render node", code, |g| {
        g.layers[0].render_mesh.as_mut().unwrap().node.clear();
    });
    expect_code("negative gap", code, |g| g.layers[0].layer_gap = -0.001);
}

#[test]
fn attachment_rules() {
    let code = "garment_asset_invalid";
    for value in [-0.001, f32::NAN, f32::INFINITY] {
        expect_code("slack", code, |g| g.layers[0].attach_slack = value);
        expect_code("damping", code, |g| g.layers[0].attach_damping = value);
    }
    expect_ok("slack and damping", |g| {
        g.layers[0].attach_slack = 0.02;
        g.layers[0].attach_damping = 0.5;
    });

    let pin = |vertex, joint: &str| JointPinDef {
        vertex,
        joint: joint.to_owned(),
    };
    let sparse = |entries: Vec<(u32, f32)>| MapData::Sparse {
        default: 0.0,
        entries,
    };
    let pinned = |g: &mut GarmentSource, map: Option<MapData>, pins: Vec<JointPinDef>| {
        g.layers[0].maps.remove("pin");
        if let Some(map) = map {
            g.layers[0].maps.insert("pin".into(), map);
        }
        g.layers[0].joint_pins = pins;
    };
    expect_ok("pinned vertices", |g| {
        pinned(
            g,
            Some(sparse(vec![(3, 1.0), (7, 1.0)])),
            vec![pin(3, "spine_02"), pin(7, "head")],
        );
    });
    expect_ok("a dense map", |g| {
        pinned(g, Some(MapData::Dense(vec![0.0, 1.0])), vec![pin(1, "head")]);
    });
    expect_code("pin 0", code, |g| {
        pinned(g, Some(sparse(vec![(3, 1.0)])), vec![pin(4, "head")]);
    });
    expect_code("pin 0 in a dense map", code, |g| {
        pinned(g, Some(MapData::Dense(vec![0.0, 1.0])), vec![pin(0, "head")]);
    });
    expect_code("no pin map", code, |g| pinned(g, None, vec![pin(4, "head")]));
    expect_code("listed twice", code, |g| {
        pinned(
            g,
            Some(sparse(vec![(3, 1.0)])),
            vec![pin(3, "head"), pin(3, "spine_02")],
        );
    });
    expect_code("no joint name", code, |g| {
        pinned(g, Some(sparse(vec![(3, 1.0)])), vec![pin(3, "")]);
    });
}

#[test]
fn the_attachment_fields_follow_the_maps_and_read_back() {
    let mut garment = minimal();
    let layer = &mut garment.layers[0];
    layer.maps.insert(
        "pin".into(),
        MapData::Sparse {
            default: 0.0,
            entries: vec![(12, 1.0)],
        },
    );
    layer.attach_slack = 0.01;
    layer.attach_damping = 0.25;
    layer.joint_pins = vec![JointPinDef {
        vertex: 12,
        joint: "spine_02".into(),
    }];
    let text = garment.to_ron_string().expect("writes");
    let at = |field: &str| text.find(field).unwrap_or_else(|| panic!("no {field} in {text}"));
    let order = ["maps:", "attach_slack:", "attach_damping:", "joint_pins:"].map(at);
    assert!(order.is_sorted(), "{text}");
    assert_eq!(GarmentSource::from_ron_str(&text).expect("reads"), garment);

    let unknown = text.replace("vertex: 12", "vertex: 12, weight: 1.0");
    assert_ne!(unknown, text);
    let error = refusal(&unknown);
    assert_eq!(error.code(), "garment_asset_invalid");
    assert!(error.to_string().contains("weight"), "{error}");
}

#[test]
fn a_bind_without_a_skeleton_has_its_own_code() {
    let error = GarmentError::BindNoSkeleton {
        reason: "joint_pins".into(),
    };
    assert_eq!(error.code(), "garment_bind_no_skeleton");
}

#[test]
fn pattern_and_dihedral_rules() {
    for (from, to) in [
        ("uv_set: 1", "uv_set: 2"),
        ("meters_per_uv: 1.5", "meters_per_uv: 0.0"),
        ("meters_per_uv: 1.5", "meters_per_uv: -1.0"),
        ("meters_per_uv: 1.5", "meters_per_uv: NaN"),
    ] {
        assert_eq!(refusal(&edited(from, to)).code(), "garment_bad_pattern", "{to}");
    }
    let angle = |value: f32| {
        GarmentSource::from_ron_str(&edited("angle_rad: 0.65", &format!("angle_rad: {value:?}")))
            .map(|_| ())
            .map_err(|e| e.code())
    };
    // The range is half open: a fold by pi has one spelling.
    assert_eq!(angle(std::f32::consts::PI), Ok(()));
    assert_eq!(angle(-std::f32::consts::PI), Err("garment_asset_invalid"));
    assert_eq!(angle(3.2), Err("garment_asset_invalid"));
    let hinge = "(edge: (18, 19), angle_rad: 0.65)";
    for (from, to) in [
        ("default_rad: 0.1", "default_rad: -4.0"),
        ("edge: (18, 19)", "edge: (18, 18)"),
        (
            hinge,
            "(edge: (18, 19), angle_rad: 0.1), (edge: (19, 18), angle_rad: 0.2)",
        ),
    ] {
        assert_eq!(refusal(&edited(from, to)).code(), "garment_asset_invalid", "{to}");
    }
}

#[test]
fn vertex_map_rules() {
    let set = |map: &str, data: MapData| {
        let mut garment = minimal();
        garment.layers[0].maps.insert(map.to_owned(), data);
        garment.validate().map_err(|e| e.code())
    };
    let uniform = |map: &str, value: f32| {
        let sparse = set(
            map,
            MapData::Sparse {
                default: value,
                entries: Vec::new(),
            },
        );
        assert_eq!(set(map, MapData::Dense(vec![value])), sparse, "{map} {value}");
        sparse
    };
    let bad = Err("garment_asset_invalid");
    // Name, accepted values, refused values.
    let table: [(&str, &[f32], &[f32]); 10] = [
        ("tri_ke", &[0.0, 1e4], &[-1.0]),
        ("tri_ka", &[0.0, 1e4], &[-1.0]),
        ("edge_ke", &[0.0, 1.0], &[-1.0]),
        ("density", &[0.01, 5.0], &[0.0, -1.0]),
        ("friction", &[0.0, 2.0], &[-0.1, 2.1]),
        ("pin", &[0.0, 1.0], &[0.5, -1.0, 2.0]),
        ("attach", &[0.0, 0.5, 1.0], &[-0.1, 1.1]),
        ("reach", &[0.0, 10.0], &[-0.1]),
        ("standoff", &[-1.0, 0.0, 1.0], &[]),
        ("sim_mix", &[0.0, 0.5, 1.0], &[-0.1, 1.1]),
    ];
    assert_eq!(table.map(|(name, ..)| name), GARMENT_MAP_NAMES);
    for (map, good, refused) in table {
        for value in good {
            assert_eq!(uniform(map, *value), Ok(()), "{map} {value}");
        }
        for value in refused.iter().chain(&[f32::NAN, f32::INFINITY]) {
            assert_eq!(uniform(map, *value), bad, "{map} {value}");
        }
    }
    assert_eq!(uniform("pose_pull", 0.5), bad, "a `.cloth.ron` map name");
    let entries = |entries: Vec<(u32, f32)>| {
        set(
            "attach",
            MapData::Sparse {
                default: 0.0,
                entries,
            },
        )
    };
    assert_eq!(entries(vec![(1, 0.5), (0, 0.5)]), Ok(()));
    assert_eq!(entries(vec![(1, 0.5), (1, 0.6)]), bad);
    assert_eq!(entries(vec![(1, 1.5)]), bad);
}

#[test]
fn stitch_rules() {
    let code = "garment_bad_stitch";
    expect_code("missing layer a", code, |g| g.stitches[0].a_layer = 3);
    expect_code("missing layer b", code, |g| g.stitches[0].b_layer = 3);
    expect_code("vertex to itself", code, |g| {
        g.stitches[0].b_layer = 0;
        g.stitches[0].b_vertex = 14;
    });
    expect_code("negative rest length", code, |g| g.stitches[0].rest_length = -1.0);
    expect_code("negative stiffness", code, |g| {
        g.stitches[0].stiffness = Some(-1.0)
    });
    expect_code("infinite stiffness", code, |g| {
        g.stitches[0].stiffness = Some(f32::INFINITY);
    });
    expect_code("weld across layers", code, |g| g.stitches[2].b_layer = 2);
    expect_code("weld with a length", code, |g| g.stitches[2].rest_length = 0.01);
    let many = |count: usize| vec![full().stitches[0]; count];
    expect_ok("most stitches", |g| g.stitches = many(65_535));
    expect_code("too many stitches", code, |g| g.stitches = many(65_536));
}

#[test]
fn tet_part_rules() {
    let code = "garment_asset_invalid";
    let part = |change: fn(&mut regia_physics::cloth::garment::GarmentTetPart)| {
        move |g: &mut GarmentSource| change(g.tets.as_mut().unwrap())
    };
    expect_code("empty source", code, part(|p| p.source.source.clear()));
    expect_code("no tets", code, part(|p| p.tets.clear()));
    expect_ok("most tets", part(|p| p.tets = vec![[0, 1, 2, 3]; 32_768]));
    expect_code(
        "too many tets",
        code,
        part(|p| p.tets = vec![[0, 1, 2, 3]; 32_769]),
    );
    expect_code("repeated vertex", code, part(|p| p.tets[1] = [4, 1, 2, 4]));
    expect_code("no stiffness", code, part(|p| p.youngs_modulus = 0.0));
    expect_ok("poisson 0", part(|p| p.poissons_ratio = 0.0));
    expect_code("negative poisson", code, part(|p| p.poissons_ratio = -0.1));
    expect_code("incompressible", code, part(|p| p.poissons_ratio = 0.499));
    expect_code("no density", code, part(|p| p.density = 0.0));

    let code = "garment_bad_stitch";
    expect_code("missing layer", code, part(|p| p.attach_stitches[0].a_layer = 3));
    expect_code(
        "not the tet part",
        code,
        part(|p| p.attach_stitches[0].b_layer = 1),
    );
    expect_code("weld", code, part(|p| p.attach_stitches[0].weld = true));
    expect_code(
        "length",
        code,
        part(|p| p.attach_stitches[0].rest_length = f32::NAN),
    );
    // Adding a layer moves the tet part's number, so an old attachment is refused, not re-aimed.
    expect_code("a layer added", code, |g| {
        let mut layer = g.layers[0].clone();
        layer.name = "scarf".into();
        g.layers.push(layer);
    });
}

#[test]
fn collision_rules() {
    let code = "garment_asset_invalid";
    expect_code("empty proxy", code, |g| g.collision.proxies[0].clear());
    expect_code("repeated proxy", code, |g| {
        g.collision.proxies[1] = "pelvis_cap".into();
    });
    let proxies = |count: usize| (0..count).map(|i| format!("p{i}")).collect::<Vec<_>>();
    expect_ok("64 colliders", |g| g.collision.proxies = proxies(62));
    expect_code("65 colliders", code, |g| g.collision.proxies = proxies(63));
    expect_code("empty joint", code, |g| g.collision.stand_ins[0].joint.clear());
    expect_code("stand-in friction", code, |g| {
        g.collision.stand_ins[0].friction = 2.5;
    });
    expect_code("stand-in offset", code, |g| {
        g.collision.stand_ins[0].offset.1 = f32::NAN;
    });
    expect_code("body mesh friction", code, |g| {
        g.collision.body_mesh.as_mut().unwrap().friction = -0.5;
    });
    expect_code("body mesh radius", code, |g| {
        g.collision.body_mesh.as_mut().unwrap().contact_radius = -0.5;
    });
    for (from, to) in [
        ("Sphere(radius: 0.11", "Sphere(radius: 0.0"),
        ("half_height: 0.14", "half_height: -0.1"),
        ("radius: 0.13", "radius: 0.0"),
    ] {
        assert_eq!(refusal(&edited(from, to)).code(), code, "{to}");
    }
    assert_eq!(
        GarmentSource::from_ron_str(&edited("half_height: 0.14", "half_height: 0.0")).map(|_| ()),
        Ok(())
    );
}

#[test]
fn learned_parameter_ranges() {
    type Set = fn(&mut LearnedClothParams, f32);
    // Field, setter, both ends of the range, a value under it, a value over it.
    let table: [(&str, Set, f32, f32, f32, f32); 14] = [
        ("dt", |p, v| p.dt = v, 1e-4, 1.0 / 30.0, 9e-5, 0.034),
        ("query_radius", |p, v| p.query_radius = v, 1e-3, 0.2, 9e-4, 0.21),
        ("gamma", |p, v| p.gamma = v, 0.1, 0.99, 0.09, 1.0),
        (
            "contact_radius",
            |p, v| p.contact_radius = v,
            1e-4,
            0.05,
            9e-5,
            0.06,
        ),
        (
            "contact_stiffness",
            |p, v| p.contact_stiffness = v,
            1e-6,
            1e9,
            0.0,
            f32::NAN,
        ),
        ("friction_eps", |p, v| p.friction_eps = v, 1e-5, 1.0, 9e-6, 1.1),
        (
            "attach_stiffness",
            |p, v| p.attach_stiffness = v,
            0.0,
            1e9,
            -1.0,
            f32::NAN,
        ),
        (
            "stitch_stiffness",
            |p, v| p.stitch_stiffness = v,
            0.0,
            1e9,
            -1.0,
            f32::NAN,
        ),
        ("damping", |p, v| p.damping = v, 0.0, 20.0, -0.1, 20.1),
        ("gravity_scale", |p, v| p.gravity_scale = v, -4.0, 4.0, -4.1, 4.1),
        ("wind_scale", |p, v| p.wind_scale = v, 0.0, 10.0, -0.1, 10.1),
        ("inertia_scale", |p, v| p.inertia_scale = v, 0.0, 1.0, -0.1, 1.1),
        (
            "teleport_distance",
            |p, v| p.teleport_distance = v,
            1e-3,
            1e6,
            0.0,
            f32::INFINITY,
        ),
        (
            "learned_max_distance",
            |p, v| p.learned_max_distance = v,
            1e-3,
            1e6,
            0.0,
            f32::INFINITY,
        ),
    ];
    for (field, set, low, high, under, over) in table {
        for value in [low, high] {
            let mut garment = minimal();
            set(&mut garment.learned_params, value);
            assert_eq!(garment.validate(), Ok(()), "{field} {value}");
        }
        for value in [under, over] {
            let mut garment = minimal();
            set(&mut garment.learned_params, value);
            let error = garment.validate().expect_err(field);
            assert_eq!(error.code(), "garment_asset_invalid");
            assert!(error.to_string().contains(field), "{error}");
        }
    }

    type SetCount = fn(&mut LearnedClothParams, u32);
    // Field, setter, largest value (`min_iterations` stops at the default 10 iterations).
    let counts: [(&str, SetCount, u32); 4] = [
        ("substeps", |p, v| p.substeps = v, 16),
        ("iterations", |p, v| (p.iterations, p.min_iterations) = (v, 1), 30),
        ("min_iterations", |p, v| p.min_iterations = v, 10),
        ("max_substeps_per_frame", |p, v| p.max_substeps_per_frame = v, 32),
    ];
    for (field, set, high) in counts {
        for (value, ok) in [(0, false), (1, true), (high, true), (high + 1, false)] {
            let mut garment = minimal();
            set(&mut garment.learned_params, value);
            assert_eq!(garment.validate().is_ok(), ok, "{field} {value}");
        }
    }
}

#[test]
fn fallback_parameters_follow_the_cloth_rules() {
    let code = "garment_asset_invalid";
    expect_code("substeps", code, |g| g.xpbd_fallback.substeps = 0);
    expect_code("damping", code, |g| g.xpbd_fallback.damping = 21.0);
    expect_code("gravity", code, |g| {
        g.xpbd_fallback.gravity_override = Some([0.0, f32::NAN, 0.0]);
    });
}

#[test]
fn lod_rules() {
    let code = "garment_asset_invalid";
    expect_code("distance 0", code, |g| g.lods[0].distance_m = 0.0);
    expect_code("equal distances", code, |g| g.lods[1].distance_m = 12.0);
    expect_code("falling distances", code, |g| g.lods[1].distance_m = 5.0);
    let lods = |g: &mut GarmentSource, count: u8| {
        let last = g.lods[1].clone();
        g.lods = (1..=count)
            .map(|i| {
                let mut lod = last.clone();
                lod.distance_m = f32::from(i);
                lod
            })
            .collect();
    };
    expect_ok("four lods", |g| lods(g, 4));
    expect_code("five lods", code, |g| lods(g, 5));

    let layer = "garment_bad_layer";
    expect_code("skinned with layers", layer, |g| {
        g.lods[0].preferred_solver = GarmentSolverChoice::Skinned;
    });
    expect_code("unknown layer", layer, |g| {
        g.lods[0].layers[0].name = "scarf".into();
    });
    expect_code("repeated layer", layer, |g| {
        g.lods[0].layers[1].name = "tunic".into();
    });
    expect_code("empty lod mesh", code, |g| {
        g.lods[0].layers[0].sim_mesh.node.clear();
    });
    expect_code("bad xpbd override", code, |g| {
        g.lods[0].xpbd_overrides.substeps = Some(0);
    });
    expect_code("bad learned override", code, |g| {
        g.lods[0].learned_overrides.dt = Some(1.0);
    });
    // The ranges hold for the merged parameters: 3 iterations with the garment's floor of 4.
    expect_code("floor above the iterations", code, |g| {
        g.lods[0].learned_overrides.iterations = Some(3);
        g.lods[0].learned_overrides.min_iterations = None;
    });
}

#[test]
fn stitch_is_plain_data() {
    let stitch = StitchDef {
        a_layer: 0,
        a_vertex: 1,
        b_layer: 0,
        b_vertex: 2,
        rest_length: 0.0,
        stiffness: None,
        weld: true,
    };
    let mut garment = minimal();
    garment.stitches.push(stitch);
    let text = garment.to_ron_string().expect("writes");
    assert_eq!(
        GarmentSource::from_ron_str(&text).expect("reads").stitches,
        [stitch]
    );
}
