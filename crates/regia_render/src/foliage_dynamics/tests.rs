// SPDX-License-Identifier: MPL-2.0
//! Format tests of `.plantdyn.ron` and `.plantdyn.bin` (spec 141 § 11.2). The cook's numerical
//! tests are in `regia_asset_pipeline/tests/plant_dynamics.rs`.

use super::*;

/// A two-bone plant (a stem and its continuation), two modes, one sample point, one cluster group.
fn tiny_model() -> PlantDynamics {
    let bone = |parent: u16, y0: f32, y1: f32, depth: u8| PlantBone {
        parent,
        pivot: [0.0, y0, 0.0],
        tip: [0.0, y1, 0.0],
        axis0: [0.0, 0.0, -1.0],
        radius_m: 0.02,
        capsule_radius_m: 0.05,
        mass_kg: 0.5,
        stiffness: 40.0,
        drag_area_m2: 0.02,
        center_of_pressure: [0.0, 0.5 * (y0 + y1), 0.0],
        section_modulus_m3: 6.3e-6,
        sample: 0,
        depth,
    };
    PlantDynamics {
        preset: "shrub".into(),
        params: PlantRuntimeParams {
            drag_coefficient: 0.8,
            reconfiguration_exponent: -0.6,
            leaf_width_m: 0.04,
            alpha_max_rad: 1.2,
            modulus_of_rupture_pa: 4.0e7,
            breakable: false,
        },
        bones: vec![bone(NO_PARENT, 0.0, 0.5, 0), bone(0, 0.5, 1.0, 1)],
        total_mass_kg: 1.0,
        cylinder: PlantCylinder {
            base: [0.0; 3],
            radius: 0.1,
            height: 1.05,
        },
        sample_points: vec![[0.0, 0.5, 0.0]],
        modes: vec![
            PlantMode {
                omega: 6.0,
                zeta: 0.1,
                participation: [0.3, 0.0, 0.1],
            },
            PlantMode {
                omega: 30.0,
                zeta: 0.2,
                participation: [0.0, 0.0, 0.05],
            },
        ],
        angle_shapes: vec![[0.5, 0.0], [0.7, 0.0], [-0.4, 0.1], [0.9, 0.0]],
        displacement_shapes: vec![[0.25, 0.0, 0.0]; 4],
        wind_projections: vec![[0.1, 0.0, 0.0], [0.05, 0.0, 0.0]],
        residual: vec![[[0.001, 0.0, 0.0], [0.0, 0.0, 0.001]]; 2],
        cluster_groups: ClusterGroupBounds {
            cluster_group: vec![0, 0, 0],
            group_count: 1,
            mode_bounds: vec![0.9, 0.6],
        },
        binding: vec![
            VertexBinding {
                bone: 0,
                parent_weight: 0,
            },
            VertexBinding {
                bone: 1,
                parent_weight: 128,
            },
        ],
    }
}

fn tiny_source() -> PlantDynSource {
    let mut s = PlantDynSource::new("plants/shrub.glb", PlantBindingSource::PlantExport, "shrub");
    s.skeleton = vec![
        PlantSourceBone {
            parent: None,
            branch: 0,
            pivot: [0.0, 0.0, 0.0],
            tip: [0.0, 0.5, 0.0],
            radius_m: 0.02,
        },
        PlantSourceBone {
            parent: Some(0),
            branch: 0,
            pivot: [0.0, 0.5, 0.0],
            tip: [0.0, 1.0, 0.0],
            radius_m: 0.015,
        },
    ];
    s.overrides = vec![PlantBoneOverride {
        bones: vec![1],
        stiffness_scale: 0.5,
        mass_scale: 1.0,
        damping_scale: 2.0,
        drag_scale: 1.0,
    }];
    s
}

#[test]
fn plantdyn_ron_round_trip() {
    let doc = tiny_source();
    let text = doc.to_ron_string().expect("writes");
    let back = PlantDynSource::from_ron_str(&text).expect("reads");
    assert_eq!(back, doc);
    assert_eq!(back.to_ron_string().expect("writes again"), text, "a fixed point");
    // The defaults fill in; the binding variants with data parse.
    let minimal = "(format_version: 1, mesh: \"a.glb\", binding: Skin(skin: 2), preset: \"reed\")";
    let m = PlantDynSource::from_ron_str(minimal).expect("minimal");
    assert_eq!(m.bone_budget, DEFAULT_BONE_BUDGET);
    assert_eq!(m.modes, MAX_PLANT_MODES as u32);
    assert_eq!(m.binding, PlantBindingSource::Skin { skin: 2 });
    let auto = "(format_version: 1, mesh: \"a.glb\", binding: AutoRig(root: Some((0.0, 0.0, 0.0))), preset: \"conifer\")";
    assert!(PlantDynSource::from_ron_str(auto).is_ok());
}

#[test]
fn plantdyn_ron_refuses_bad_documents() {
    let text = tiny_source().to_ron_string().expect("writes");
    let newer = text.replacen("format_version: 1", "format_version: 2", 1);
    assert_eq!(
        PlantDynSource::from_ron_str(&newer).expect_err("newer").code(),
        "plantdyn_version"
    );
    let unknown = text.replacen("bone_budget:", "bone_budgett:", 1);
    assert_eq!(
        PlantDynSource::from_ron_str(&unknown)
            .expect_err("unknown field")
            .code(),
        "plantdyn_parse"
    );
    let preset = text.replacen("\"shrub\"", "\"cactus\"", 1);
    assert_eq!(
        PlantDynSource::from_ron_str(&preset).expect_err("preset").code(),
        "foliage_unknown_preset"
    );
    let mut big = tiny_source();
    big.skeleton = (0..=MAX_PLANT_BONES)
        .map(|i| PlantSourceBone {
            parent: i.checked_sub(1).map(|p| p as u16),
            branch: 0,
            pivot: [0.0, i as f32 * 0.01, 0.0],
            tip: [0.0, (i + 1) as f32 * 0.01, 0.0],
            radius_m: 0.01,
        })
        .collect();
    big.overrides.clear();
    let text = big.to_ron_string().expect("writes");
    assert_eq!(
        PlantDynSource::from_ron_str(&text).expect_err("too large").code(),
        "foliage_rig_too_large"
    );
    assert_eq!(
        PlantDynSource::from_ron_str("[1, 2]")
            .expect_err("not a map")
            .code(),
        "foliage_not_a_plant"
    );
    assert!(check_plantdyn_ron(&tiny_source().to_ron_string().expect("writes"), 1).is_ok());
    assert!(
        check_plantdyn_ron("", 0)
            .expect_err("v0")
            .contains("no migrator from plantdyn.ron v0")
    );
}

#[test]
fn plantdyn_bin_round_trips() {
    let model = tiny_model();
    let bytes = model.to_bytes();
    assert_eq!(&bytes[..4], &PLANTDYN_MAGIC);
    assert_eq!(
        plantdyn_bin_file_version(&bytes),
        Ok(Some(PLANTDYN_BIN_FORMAT_VERSION))
    );
    assert_eq!(plantdyn_bin_file_version(b"glTF...."), Ok(None));
    let back = PlantDynamics::from_bytes(&bytes).expect("reads");
    assert_eq!(back, model);
    assert_eq!(back.to_bytes(), bytes, "write, read, write: the same bytes");
}

#[test]
fn plantdyn_bin_rejects_bad_version() {
    let mut bytes = tiny_model().to_bytes();
    bytes[4..8].copy_from_slice(&2u32.to_le_bytes());
    let err = PlantDynamics::from_bytes(&bytes).expect_err("v2");
    assert_eq!(err.code(), "plantdyn_version");
    bytes[4..8].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        PlantDynamics::from_bytes(&bytes).expect_err("v0").code(),
        "plantdyn_version"
    );
    assert_eq!(
        PlantDynamics::from_bytes(b"RPD").expect_err("short").code(),
        "foliage_not_a_plant"
    );
    assert_eq!(
        PlantDynamics::from_bytes(b"FVOX\x01\0\0\0")
            .expect_err("magic")
            .code(),
        "foliage_not_a_plant"
    );
}

#[test]
fn plantdyn_bin_rejects_damage() {
    let bytes = tiny_model().to_bytes();
    // Every truncation is refused, never a panic.
    for cut in 0..bytes.len() {
        assert!(PlantDynamics::from_bytes(&bytes[..cut]).is_err(), "cut at {cut}");
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert_eq!(
        PlantDynamics::from_bytes(&trailing).expect_err("trailing").code(),
        "plantdyn_invalid"
    );
    // A vertex bound to a bone past the table.
    let mut model = tiny_model();
    model.binding[1].bone = 9;
    assert!(PlantDynamics::from_bytes(&model.to_bytes()).is_err());
    // A parent that is not an earlier bone.
    let mut model = tiny_model();
    model.bones[0].parent = 1;
    assert!(PlantDynamics::from_bytes(&model.to_bytes()).is_err());
    // A non-finite value.
    let mut model = tiny_model();
    model.angle_shapes[0][0] = f32::NAN;
    assert!(PlantDynamics::from_bytes(&model.to_bytes()).is_err());
}

#[test]
fn fingerprints_name_the_shapes() {
    let ron = plantdyn_ron_schema_fingerprint();
    for field in [
        "format_version",
        "bone_budget",
        "skeleton",
        "radius_m",
        "stiffness_scale",
        "AutoRig",
    ] {
        assert!(ron.contains(field), "{field} in {ron}");
    }
    let bin = plantdyn_bin_schema_fingerprint();
    assert!(bin.starts_with("RPDY;v1;"), "{bin}");
    // The `format-hashes.ron` rows (`cargo xtask check-formats` hashes the same strings).
    println!("plantdyn-ron BLAKE3 {}", blake3::hash(ron.as_bytes()).to_hex());
    println!("plantdyn-bin BLAKE3 {}", blake3::hash(bin.as_bytes()).to_hex());
    assert!(plantdyn_ron_migration_sources().is_empty());
    assert!(plantdyn_bin_migration_sources().is_empty());
}

#[test]
fn pose_keeps_bone_lengths_and_matches_small_angles() {
    let model = tiny_model();
    // A large bend: bones keep their length (the reconstruction arcs, never stretches).
    let poses = model.pose(&[[0.6, 0.2], [0.8, -0.1]], false);
    for (b, bone) in model.bones.iter().enumerate() {
        let p = poses[b].transform(bone.pivot.map(f64::from));
        let t = poses[b].transform(bone.tip.map(f64::from));
        let len = ((t[0] - p[0]).powi(2) + (t[1] - p[1]).powi(2) + (t[2] - p[2]).powi(2)).sqrt();
        assert!((len - bone.length()).abs() < 1e-9, "bone {b}: {len}");
    }
    // The child's pivot rides on the parent's tip.
    let tip0 = poses[0].transform(model.bones[0].tip.map(f64::from));
    let piv1 = poses[1].pivot;
    assert!((0..3).all(|k| (tip0[k] - piv1[k]).abs() < 1e-12));
    // The soft clamp keeps |α| under α_max.
    let clamped = model.pose(&[[50.0, 0.0], [0.0, 0.0]], true);
    let r = clamped[0].rotation;
    let angle = ((r[0][0] + r[1][1] + r[2][2] - 1.0) / 2.0)
        .clamp(-1.0, 1.0)
        .acos();
    assert!(angle <= f64::from(model.params.alpha_max_rad) + 1e-9, "{angle}");
    // A vertex with parent weight blends its bone and the parent.
    let blended = model.deform_vertex(&poses, 1, [0.0, 0.75, 0.0]);
    let own = poses[1].transform([0.0, 0.75, 0.0]);
    let par = poses[0].transform([0.0, 0.75, 0.0]);
    let w = 128.0 / 255.0;
    for ((x, o), p) in blended.iter().zip(own).zip(par) {
        assert!((x - ((1.0 - w) * o + w * p)).abs() < 1e-12);
    }
    // bone_angles: Σ φ q + R F.
    let a = model.bone_angles(&[1.0, 0.5], &[[10.0, 0.0, 0.0]]);
    assert!((a[0][0] - (0.5 - 0.2 + 0.01)).abs() < 1e-6, "{a:?}");
    assert!((model.group_radius(0, &[1.0, -2.0]) - (0.9 + 1.2)).abs() < 1e-6);
    assert!((model.frequency_hz(0) - 6.0 / std::f64::consts::TAU).abs() < 1e-9);
}
