// SPDX-License-Identifier: MPL-2.0
//! Foliage dynamics files (spec 141 § 11.2, ADR-10974): the `.plantdyn.ron` source (parse, unknown
//! fields refused, validation, the canonical writer) and the cooked `.plantdyn.bin` (the reader's
//! count, index and finiteness checks, then the writer).

use regia_render::foliage_dynamics::{
    ClusterGroupBounds, NO_PARENT, PLANTDYN_BIN_FORMAT, PLANTDYN_BIN_FORMAT_VERSION, PLANTDYN_RON_FORMAT,
    PLANTDYN_RON_FORMAT_VERSION, PlantBindingSource, PlantBone, PlantBoneOverride, PlantCylinder,
    PlantDynSource, PlantDynamics, PlantMode, PlantRuntimeParams, PlantSourceBone, VertexBinding,
};

use super::{FuzzInput, FuzzTarget};

/// A two-bone source with an explicit skeleton and one override.
fn ron_fixture() -> String {
    let mut doc = PlantDynSource::new("plants/reed.glb", PlantBindingSource::Skin { skin: 0 }, "reed");
    doc.bone_budget = 32;
    doc.modes = 8;
    doc.skeleton = vec![
        PlantSourceBone {
            parent: None,
            branch: 0,
            pivot: [0.0, 0.0, 0.0],
            tip: [0.0, 0.6, 0.0],
            radius_m: 0.012,
        },
        PlantSourceBone {
            parent: Some(0),
            branch: 0,
            pivot: [0.0, 0.6, 0.0],
            tip: [0.05, 1.2, 0.0],
            radius_m: 0.008,
        },
    ];
    doc.overrides = vec![PlantBoneOverride {
        bones: vec![1],
        stiffness_scale: 0.8,
        mass_scale: 1.0,
        damping_scale: 1.5,
        drag_scale: 1.2,
    }];
    doc.to_ron_string().unwrap_or_default()
}

fn ron_load(text: &str) -> Result<String, String> {
    PlantDynSource::from_ron_str(text)
        .and_then(|d| d.to_ron_string())
        .map_err(|e| format!("{}: {e}", e.code()))
}

/// A two-bone cooked model: two modes, two sample points, three clusters in one group, four
/// vertices.
fn bin_fixture() -> Vec<u8> {
    let bone = |parent: u16, y0: f32, y1: f32, depth: u8, sample: u8| PlantBone {
        parent,
        pivot: [0.0, y0, 0.0],
        tip: [0.0, y1, 0.0],
        axis0: [0.0, 0.0, -1.0],
        radius_m: 0.01,
        capsule_radius_m: 0.03,
        mass_kg: 0.1,
        stiffness: 2.5,
        drag_area_m2: 0.012,
        center_of_pressure: [0.0, 0.5 * (y0 + y1), 0.0],
        section_modulus_m3: 7.85e-7,
        sample,
        depth,
    };
    PlantDynamics {
        preset: "reed".into(),
        params: PlantRuntimeParams {
            drag_coefficient: 0.9,
            reconfiguration_exponent: -0.6,
            leaf_width_m: 0.02,
            alpha_max_rad: 1.3,
            modulus_of_rupture_pa: 3.0e7,
            breakable: false,
        },
        bones: vec![bone(NO_PARENT, 0.0, 0.6, 0, 0), bone(0, 0.6, 1.2, 1, 1)],
        total_mass_kg: 0.2,
        cylinder: PlantCylinder {
            base: [0.0; 3],
            radius: 0.03,
            height: 1.23,
        },
        sample_points: vec![[0.0, 0.3, 0.0], [0.0, 0.9, 0.0]],
        modes: vec![
            PlantMode {
                omega: 9.5,
                zeta: 0.08,
                participation: [0.12, 0.0, 0.0],
            },
            PlantMode {
                omega: 61.0,
                zeta: 0.21,
                participation: [0.03, 0.0, 0.0],
            },
        ],
        angle_shapes: vec![[1.1, 0.0], [1.6, 0.0], [-2.0, 0.0], [3.1, 0.0]],
        displacement_shapes: vec![
            [0.66, 0.0, 0.0],
            [1.6, 0.0, 0.0],
            [-1.2, 0.0, 0.0],
            [0.7, 0.0, 0.0],
        ],
        wind_projections: vec![
            [0.3, 0.0, 0.0],
            [0.9, 0.0, 0.0],
            [-0.6, 0.0, 0.0],
            [0.5, 0.0, 0.0],
        ],
        residual: vec![[[0.0001, 0.0, 0.0], [0.0, 0.0, 0.0001]]; 4],
        cluster_groups: ClusterGroupBounds {
            cluster_group: vec![0, 0, 0],
            group_count: 1,
            mode_bounds: vec![2.4, 3.5],
        },
        binding: vec![
            VertexBinding {
                bone: 0,
                parent_weight: 0,
            },
            VertexBinding {
                bone: 0,
                parent_weight: 0,
            },
            VertexBinding {
                bone: 1,
                parent_weight: 128,
            },
            VertexBinding {
                bone: 1,
                parent_weight: 0,
            },
        ],
    }
    .to_bytes()
}

fn bin_load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    PlantDynamics::from_bytes(bytes)
        .map(|m| m.to_bytes())
        .map_err(|e| format!("{}: {e}", e.code()))
}

pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![
        FuzzTarget {
            name: "plantdyn-ron",
            format: Some(PLANTDYN_RON_FORMAT),
            format_version: PLANTDYN_RON_FORMAT_VERSION,
            round_trip: true,
            input: FuzzInput::Text {
                fixture: ron_fixture,
                load: ron_load,
            },
        },
        FuzzTarget {
            name: "plantdyn-bin",
            format: Some(PLANTDYN_BIN_FORMAT),
            format_version: PLANTDYN_BIN_FORMAT_VERSION,
            round_trip: true,
            input: FuzzInput::Bytes {
                fixture: bin_fixture,
                load: bin_load,
            },
        },
    ]
}
