// SPDX-License-Identifier: MPL-2.0
//! Physics v2 ragdoll authoring: parse, instantiate against a fixed skeleton, and re-encode.

use regia_animation::Skeleton;
use regia_animation::skeleton::LocalBind;
use regia_core::math::{Mat4, Vec3};
use regia_physics::ragdoll_v2::{
    RAGDOLL_V2_FORMAT, RAGDOLL_V2_FORMAT_VERSION, RagdollV2Asset, RagdollV2LimitsAsset, RagdollV2PartAsset,
    RagdollV2ShapeAsset, RagdollV2World,
};

use super::{FuzzInput, FuzzTarget};

fn fixture() -> String {
    RagdollV2Asset {
        parts: vec![
            RagdollV2PartAsset {
                bone: "root".into(),
                shape: RagdollV2ShapeAsset::Sphere { radius: 0.1 },
                mass: 1.0,
                limits: None,
            },
            RagdollV2PartAsset {
                bone: "tip".into(),
                shape: RagdollV2ShapeAsset::Capsule {
                    half_length: 0.1,
                    radius: 0.05,
                    axis: [0.0, 1.0, 0.0],
                },
                mass: 1.0,
                limits: Some(RagdollV2LimitsAsset::default()),
            },
        ],
        ..RagdollV2Asset::default()
    }
    .to_ron_string()
    .unwrap_or_default()
}

fn load(text: &str) -> Result<String, String> {
    let asset = RagdollV2Asset::from_ron_str(text).map_err(|e| e.to_string())?;
    let skeleton = Skeleton {
        joint_names: vec!["root".into(), "tip".into()],
        parents: vec![None, Some(0)],
        bind_pose: vec![
            LocalBind::default(),
            LocalBind {
                translation: Vec3::new(0.0, 0.3, 0.0),
                ..LocalBind::default()
            },
        ],
        inverse_bind_matrices: vec![Mat4::IDENTITY; 2],
        sockets: Vec::new(),
    };
    RagdollV2World::default()
        .spawn_from_skeleton(&skeleton, &asset, Vec3::ZERO)
        .map_err(|e| e.to_string())?;
    asset.to_ron_string().map_err(|e| e.to_string())
}

pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "ragdoll-v2",
        format: Some(RAGDOLL_V2_FORMAT),
        format_version: RAGDOLL_V2_FORMAT_VERSION,
        round_trip: true,
        input: FuzzInput::Text { fixture, load },
    }]
}
