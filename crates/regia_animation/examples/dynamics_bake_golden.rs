// SPDX-License-Identifier: MPL-2.0
//! Standalone cross-architecture determinism verifier for the animation dynamics layer (ADR-14316).
//!
//! Bakes the combined reference scene in `Mode::Strict` at 60 Hz / 4 substeps, asserts the pinned
//! canonical key-byte length and FNV-1a hash, and optionally writes the raw canonical key bytes
//! to the path given in `argv[1]` for direct `cmp` against another target architecture. An optional
//! `argv[2]` writes separate unpinned affine/mixed-rate probe bytes for differential comparison.

use regia_animation::clip::{AnimationClip, JointTrack, TrackCurve};
use regia_animation::dynamics_layer::{
    AnimLayer, AnimLayerStack, AxisMotion, BakeOptions, DynamicsBodyRef, DynamicsBodySpec, DynamicsJointSpec,
    DynamicsLayerSettings, DynamicsLayerSpec, DynamicsShape, DynamicsWindSpec, FlattenMode, JointDriveConfig,
    LocalFrame, build_articulation_from_chain, clip_canonical_key_bytes,
};
use regia_animation::pose::translated;
use regia_animation::skeleton::Skeleton;
use regia_core::math::{Quat, Vec3};

const EXPECTED_CANONICAL_BYTES: usize = 17_543;
const EXPECTED_CANONICAL_HASH: u64 = 0x3e29_ce10_22c7_ba47;

fn build_scene() -> (Skeleton, AnimLayerStack) {
    let mut names = vec![
        "root".to_string(),
        "hand".to_string(),
        "prop".to_string(),
        "flap".to_string(),
        "attractor_prop".to_string(),
    ];
    let mut parents: Vec<Option<u32>> = vec![None, Some(0), Some(0), Some(0), Some(0)];
    let mut binds = vec![
        translated(Vec3::new(0.0, 1.5, 0.0)),
        translated(Vec3::new(-0.8, 0.0, 0.0)),
        translated(Vec3::new(0.0, 0.0, 0.0)),
        translated(Vec3::new(0.6, 0.0, 0.0)),
        translated(Vec3::new(0.0, 0.5, 0.6)),
    ];
    for i in 0..8 {
        names.push(format!("tail_{i}"));
        if i == 0 {
            parents.push(Some(0));
            binds.push(translated(Vec3::new(0.0, 0.0, -0.25)));
        } else {
            parents.push(Some((5 + i - 1) as u32));
            binds.push(translated(Vec3::new(0.0, 0.0, -0.25)));
        }
    }
    let sk = Skeleton::from_local_bind(names, parents, binds).expect("valid scene skeleton");

    let mut base = AnimationClip::empty("base", 1.0);
    base.sample_rate = 60.0;
    let root = sk.joint_index("root").expect("root");
    let hand = sk.joint_index("hand").expect("hand");
    base.tracks.push(JointTrack {
        joint: root,
        translations: TrackCurve::Animated {
            times: vec![0.0, 0.5, 1.0],
            values: vec![
                Vec3::new(0.0, 1.5, 0.0),
                Vec3::new(0.4, 1.5, 0.0),
                Vec3::new(0.0, 1.5, 0.0),
            ],
            exact_rotation: false,
        },
        rotations: TrackCurve::Static(Quat::IDENTITY),
        scales: TrackCurve::Static(Vec3::ONE),
    });
    base.tracks.push(JointTrack {
        joint: hand,
        translations: TrackCurve::Animated {
            times: vec![0.0, 0.4, 1.0],
            values: vec![
                Vec3::new(-0.6, 0.0, 0.0),
                Vec3::new(0.3, 0.0, 0.0),
                Vec3::new(0.3, 0.0, 0.0),
            ],
            exact_rotation: false,
        },
        rotations: TrackCurve::Static(Quat::IDENTITY),
        scales: TrackCurve::Static(Vec3::ONE),
    });

    let mut spec = DynamicsLayerSpec {
        settings: DynamicsLayerSettings {
            gravity_enabled: true,
            gravity: [0.0, -9.81, 0.0],
            substeps: 4,
            scale: 1.0,
            step_hz: 60.0,
            show_gizmos: true,
            seed: 42,
        },
        ..DynamicsLayerSpec::default()
    };

    spec.bodies.push(DynamicsBodySpec::kinematic(
        "hand",
        "hand",
        DynamicsShape::Sphere { radius: 0.14 },
    ));
    let mut prop = DynamicsBodySpec::dynamic(
        "prop",
        "prop",
        DynamicsShape::Box {
            half_width: 0.12,
            half_height: 0.12,
            half_depth: 0.12,
        },
    );
    prop.props.restitution = 0.35;
    spec.bodies.push(prop);

    let mut flap = DynamicsBodySpec::anchored(
        "flap",
        "flap",
        DynamicsShape::Box {
            half_width: 0.25,
            half_height: 0.04,
            half_depth: 0.12,
        },
    );
    flap.shape_offset = LocalFrame::from_position([0.25, 0.0, 0.0]);
    flap.anchor_joint.swing2 = AxisMotion::Limited { low: -1.1, high: 1.1 };
    flap.anchor_joint.angular_drive = JointDriveConfig::new(12.0, 1.5, 150.0);
    spec.bodies.push(flap);

    let mut orb = DynamicsBodySpec::dynamic(
        "attractor_prop",
        "attractor_prop",
        DynamicsShape::Sphere { radius: 0.1 },
    );
    orb.props.disable_gravity = true;
    spec.bodies.push(orb);
    spec.joints.push(DynamicsJointSpec::world_attractor(
        "orb_attractor",
        DynamicsBodyRef::Body("attractor_prop".into()),
        LocalFrame::from_position([0.6, 1.8, 0.6]),
        JointDriveConfig::new(18.0, 4.0, 100.0),
        JointDriveConfig::default(),
    ));

    let tail_names: Vec<String> = (0..8).map(|i| format!("tail_{i}")).collect();
    let tail = build_articulation_from_chain(&sk, "tail", &tail_names, JointDriveConfig::new(3.0, 0.6, 80.0))
        .expect("tail articulation");
    spec.articulations.push(tail);

    spec.winds.push(DynamicsWindSpec {
        name: "breeze".into(),
        enabled: true,
        frame: LocalFrame {
            position: [0.0, 1.5, 0.0],
            rotation: [0.0, 0.382_683_43, 0.0, 0.923_879_5],
        },
        strength: 2.5,
        turbulence_strength: 1.2,
        turbulence_frequency: 0.8,
        turbulence_speed: 1.5,
        seed: 1337,
    });

    let mut polish = AnimationClip::empty("polish", 1.0);
    polish.sample_rate = 60.0;
    let tip = sk.joint_index("tail_7").expect("tail_7");
    polish.tracks.push(JointTrack {
        joint: tip,
        translations: TrackCurve::Static(Vec3::new(0.0, 0.0, -0.25)),
        rotations: TrackCurve::Static(Quat::from_rotation_x(0.15)),
        scales: TrackCurve::Static(Vec3::ONE),
    });

    let mut stack = AnimLayerStack::new();
    stack.push(AnimLayer::keyframe("base", base));
    stack.push(AnimLayer::dynamics("secondary", spec));
    stack.push(AnimLayer::additive_keyframe("tip_polish", polish));
    (sk, stack)
}

fn affine_probe_bytes() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut stream = Vec::new();
    for scale in [
        Vec3::new(2.0, 4.0, 1.0),
        Vec3::new(-2.0, 3.0, 4.0),
        Vec3::new(0.0, 3.0, 4.0),
        Vec3::ONE,
    ] {
        let mut root = translated(Vec3::new(0.25, 1.5, -0.5));
        root.scale = scale;
        root.rotation = Quat::from_xyzw(0.0, 0.0, 0.6, 0.8);
        let mut middle = translated(Vec3::new(0.5, 0.25, 0.0));
        middle.scale = Vec3::new(3.0, 1.0, 0.5);
        middle.rotation = Quat::from_xyzw(0.6, 0.0, 0.0, 0.8);
        let skeleton = Skeleton::from_local_bind(
            vec!["root".into(), "middle".into(), "tip".into()],
            vec![None, Some(0), Some(1)],
            vec![root, middle, translated(Vec3::new(0.5, -0.25, 0.125))],
        )?;
        let mut lower = DynamicsLayerSpec {
            settings: DynamicsLayerSettings {
                step_hz: 9.9999,
                ..DynamicsLayerSettings::default()
            },
            ..DynamicsLayerSpec::default()
        };
        let mut body = DynamicsBodySpec::dynamic("middle", "middle", DynamicsShape::Sphere { radius: 0.1 });
        body.props.enable_collisions = false;
        lower.bodies.push(body);
        lower.winds.push(DynamicsWindSpec::default());
        let mut upper = DynamicsLayerSpec {
            settings: DynamicsLayerSettings {
                step_hz: 20.0,
                ..DynamicsLayerSettings::default()
            },
            ..DynamicsLayerSpec::default()
        };
        let mut body = DynamicsBodySpec::anchored("tip", "tip", DynamicsShape::Sphere { radius: 0.1 });
        body.props.enable_collisions = false;
        upper.bodies.push(body);
        let mut stack = AnimLayerStack::new();
        stack.push(AnimLayer::keyframe("base", AnimationClip::empty("base", 0.2)));
        stack.push(AnimLayer::dynamics("lower", lower));
        stack.push(AnimLayer::dynamics("upper", upper));
        let result = stack.bake_stack(
            &skeleton,
            &BakeOptions {
                end_frame: 12,
                clip_fps: 60.0,
                clip_name: "affine_probe".into(),
                ..BakeOptions::default()
            },
        )?;
        let bytes = clip_canonical_key_bytes(&result.clip);
        stream.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        stream.extend_from_slice(&bytes);
    }
    Ok(stream)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (sk, stack) = build_scene();
    let opts = BakeOptions {
        start_frame: 0,
        end_frame: 60,
        clip_fps: 60.0,
        mode: FlattenMode::every_frame(),
        clip_name: "det_scene".into(),
    };
    let baked = stack.bake_stack(&sk, &opts).expect("Strict bake");
    let bytes = clip_canonical_key_bytes(&baked.clip);
    assert_eq!(
        bytes.len(),
        EXPECTED_CANONICAL_BYTES,
        "byte length mismatch on {}",
        std::env::consts::ARCH
    );
    assert_eq!(
        baked.canonical_key_hash,
        EXPECTED_CANONICAL_HASH,
        "hash mismatch on {}: got 0x{:016x}",
        std::env::consts::ARCH,
        baked.canonical_key_hash
    );
    if let Some(path) = std::env::args().nth(1) {
        std::fs::write(&path, &bytes)?;
    }
    if let Some(path) = std::env::args().nth(2) {
        let probes = affine_probe_bytes()?;
        std::fs::write(path, &probes)?;
        println!(
            "arch={} affine_probe_bytes={}",
            std::env::consts::ARCH,
            probes.len()
        );
    }
    println!(
        "arch={} bytes={} hash=0x{:016x} steps={}",
        std::env::consts::ARCH,
        bytes.len(),
        baked.canonical_key_hash,
        baked.simulated_steps
    );
    Ok(())
}
