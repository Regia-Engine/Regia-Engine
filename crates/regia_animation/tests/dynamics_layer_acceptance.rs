// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests and 32-link chain benchmark for the animation dynamics layer (ADR-14316).

use std::sync::Arc;

use regia_animation::clip::{AnimationClip, JointTrack, TrackCurve};
use regia_animation::dynamics_layer::{
    AnimLayer, AnimLayerStack, AxisMotion, BakeOptions, DynamicsBodyRef, DynamicsBodySpec, DynamicsGizmo,
    DynamicsJointSpec, DynamicsLayerSettings, DynamicsLayerSpec, DynamicsLayers, DynamicsShape,
    DynamicsWindSpec, FlattenMode, JointAxisLimits, JointDriveConfig, LocalFrame,
    build_articulation_from_chain, clip_canonical_key_bytes, clip_canonical_key_hash,
    extend_articulation_chain, strict_rig_transforms,
};
use regia_animation::pose::translated;
use regia_animation::skeleton::{LocalBind, Skeleton};
use regia_animation::spring::{SpringBoneSetup, SpringBones, SpringChain};
use regia_animation::{AnimationPlugin, Animator};
use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_scene::Transform;

/// Build a linear chain skeleton of `n` joints spaced by `bone_len` along +Y.
fn chain_skeleton(prefix: &str, count: usize, bone_len: f32) -> Skeleton {
    let mut names = Vec::with_capacity(count);
    let mut parents = Vec::with_capacity(count);
    let mut binds = Vec::with_capacity(count);
    for i in 0..count {
        names.push(format!("{prefix}_{i}"));
        if i == 0 {
            parents.push(None);
            binds.push(LocalBind::default());
        } else {
            parents.push(Some((i - 1) as u32));
            binds.push(translated(Vec3::new(0.0, bone_len, 0.0)));
        }
    }
    Skeleton::from_local_bind(names, parents, binds).expect("valid chain skeleton")
}

/// Build a skeleton with a root, an animated hand, a free prop, a hinged flap, and a tail chain.
fn full_scene_skeleton(tail_links: usize) -> Skeleton {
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
    for i in 0..tail_links {
        names.push(format!("tail_{i}"));
        if i == 0 {
            parents.push(Some(0));
            binds.push(translated(Vec3::new(0.0, 0.0, -0.25)));
        } else {
            parents.push(Some((5 + i - 1) as u32));
            binds.push(translated(Vec3::new(0.0, 0.0, -0.25)));
        }
    }
    Skeleton::from_local_bind(names, parents, binds).expect("valid scene skeleton")
}

/// Base animation clip that sweeps the root sideways and pushes `hand` through `prop`.
fn full_scene_base_clip(skeleton: &Skeleton) -> AnimationClip {
    let mut clip = AnimationClip::empty("base", 1.0);
    clip.sample_rate = 60.0;
    let root = skeleton.joint_index("root").expect("root");
    let hand = skeleton.joint_index("hand").expect("hand");
    clip.tracks.push(JointTrack {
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
    clip.tracks.push(JointTrack {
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
    clip
}

#[test]
fn disabled_layer_owns_no_world_and_costs_nothing() {
    let sk = chain_skeleton("bone", 4, 0.3);
    let mut spec = DynamicsLayerSpec::default();
    spec.bodies.push(DynamicsBodySpec::dynamic(
        "free_tip",
        "bone_3",
        DynamicsShape::Sphere { radius: 0.1 },
    ));

    let mut layer = AnimLayer::dynamics("dyn", spec);
    layer.set_enabled(false);
    let mut pose = sk.bind_pose_pose();
    let before = pose.clone();

    let mode = layer.blend_mode;
    if let Some(d) = layer.as_dynamics_mut() {
        d.step_runtime(false, 1.0, mode, &sk, &mut pose, 1.0 / 60.0)
            .expect("disabled step");
        assert!(!d.has_world(), "disabled layer must own no physics world");
    }
    assert_eq!(pose, before, "disabled layer must leave pose unchanged");

    // Enabling builds a world; disabling drops it immediately.
    layer.set_enabled(true);
    if let Some(d) = layer.as_dynamics_mut() {
        d.step_runtime(true, 1.0, mode, &sk, &mut pose, 1.0 / 60.0)
            .expect("enabled step");
        assert!(d.has_world(), "enabled layer owns its world");
    }
    layer.set_enabled(false);
    assert!(
        !layer.as_dynamics().expect("dynamics").has_world(),
        "disabling must drop the world"
    );

    // Baking a stack whose only dynamics layer is disabled runs zero physics steps.
    let mut stack = AnimLayerStack::new();
    stack.push(AnimLayer::keyframe("base", AnimationClip::empty("base", 0.5)));
    stack.push(layer);
    let baked = stack
        .bake_stack(
            &sk,
            &BakeOptions {
                start_frame: 0,
                end_frame: 30,
                clip_fps: 60.0,
                mode: FlattenMode::every_frame(),
                clip_name: "disabled_bake".into(),
            },
        )
        .expect("bake disabled");
    assert_eq!(baked.simulated_steps, 0);
}

#[test]
fn dynamic_kinematic_collision_disable_and_velocity_caps() {
    let sk = Skeleton::from_local_bind(
        vec!["pusher".into(), "ball".into()],
        vec![None, None],
        vec![
            translated(Vec3::new(-0.35, 0.0, 0.0)),
            translated(Vec3::new(0.0, 0.0, 0.0)),
        ],
    )
    .expect("skeleton");

    let mut base = AnimationClip::empty("push", 0.5);
    base.sample_rate = 60.0;
    base.tracks.push(JointTrack {
        joint: 0,
        translations: TrackCurve::Animated {
            times: vec![0.0, 0.25, 0.5],
            values: vec![
                Vec3::new(-0.35, 0.0, 0.0),
                Vec3::new(0.4, 0.0, 0.0),
                Vec3::new(0.4, 0.0, 0.0),
            ],
            exact_rotation: false,
        },
        rotations: TrackCurve::Static(Quat::IDENTITY),
        scales: TrackCurve::Static(Vec3::ONE),
    });

    let make_spec = |enable_collisions: bool, max_v: f32| {
        let mut spec = DynamicsLayerSpec::default();
        spec.settings.gravity_enabled = false;
        let mut kin = DynamicsBodySpec::kinematic(
            "pusher",
            "pusher",
            DynamicsShape::Box {
                half_width: 0.1,
                half_height: 0.2,
                half_depth: 0.2,
            },
        );
        kin.props.enable_collisions = true;
        let mut dyn_b = DynamicsBodySpec::dynamic("ball", "ball", DynamicsShape::Sphere { radius: 0.12 });
        dyn_b.props.enable_collisions = enable_collisions;
        dyn_b.props.max_linear_velocity = max_v;
        dyn_b.props.restitution = 0.5;
        spec.bodies.push(kin);
        spec.bodies.push(dyn_b);
        spec
    };

    let opts = BakeOptions {
        start_frame: 0,
        end_frame: 30,
        clip_fps: 60.0,
        mode: FlattenMode::every_frame(),
        clip_name: "push_bake".into(),
    };

    // With collisions ON: pusher knocks ball in +X.
    let mut stack_on = AnimLayerStack::new();
    stack_on.push(AnimLayer::keyframe("base", base.clone()));
    stack_on.push(AnimLayer::dynamics("dyn", make_spec(true, 1.5)));
    let res_on = stack_on.bake_stack(&sk, &opts).expect("bake on");
    let mut end_on = sk.bind_pose_pose();
    res_on.clip.sample_pose(0.5, &mut end_on);
    assert!(
        end_on.translations[1].x > 0.2,
        "kinematic pusher must move dynamic ball in +X, got {}",
        end_on.translations[1].x
    );
    // Max velocity cap of 1.5 m/s over <= 0.5 s bounds total travel under ~1.0 m.
    assert!(
        end_on.translations[1].x < 1.0,
        "max_linear_velocity cap should limit ball travel, got {}",
        end_on.translations[1].x
    );

    // With collisions OFF: pusher passes right through ball (no motion).
    let mut stack_off = AnimLayerStack::new();
    stack_off.push(AnimLayer::keyframe("base", base));
    stack_off.push(AnimLayer::dynamics("dyn", make_spec(false, 50.0)));
    let res_off = stack_off.bake_stack(&sk, &opts).expect("bake off");
    let mut end_off = sk.bind_pose_pose();
    res_off.clip.sample_pose(0.5, &mut end_off);
    assert!(
        end_off.translations[1].x.abs() < 1e-4,
        "non-colliding ball must remain untouched, got {}",
        end_off.translations[1].x
    );
}

#[test]
fn anchored_body_starts_locked_and_swings_when_hinge_axis_is_freed() {
    let sk = Skeleton::from_local_bind(
        vec!["hinge".into()],
        vec![None],
        vec![translated(Vec3::new(0.0, 2.0, 0.0))],
    )
    .expect("skeleton");

    let make_flap = |free_swing: bool| {
        let mut spec = DynamicsLayerSpec::default();
        let mut flap = DynamicsBodySpec::anchored(
            "door",
            "hinge",
            DynamicsShape::Box {
                half_width: 0.4,
                half_height: 0.05,
                half_depth: 0.2,
            },
        );
        // Offset shape and CoM away from the hinge pivot so gravity applies a torque.
        flap.shape_offset = LocalFrame::from_position([0.4, 0.0, 0.0]);
        flap.center_of_mass_offset = Some([0.1, 0.0, 0.0]);
        if free_swing {
            flap.anchor_joint.swing2 = AxisMotion::Limited { low: -1.2, high: 1.2 };
            flap.anchor_joint.angular_drive = JointDriveConfig::new(15.0, 2.0, 200.0);
        }
        spec.bodies.push(flap);
        spec
    };

    let opts = BakeOptions {
        start_frame: 0,
        end_frame: 40,
        clip_fps: 60.0,
        mode: FlattenMode::every_frame(),
        clip_name: "flap".into(),
    };

    // Default anchored body: all axes locked -> stays horizontal.
    let mut locked_stack = AnimLayerStack::new();
    locked_stack.push(AnimLayer::dynamics("locked", make_flap(false)));
    let locked = locked_stack.bake_stack(&sk, &opts).expect("locked bake");
    let mut p_locked = sk.bind_pose_pose();
    locked.clip.sample_pose(0.5, &mut p_locked);
    let locked_angle = p_locked.rotations[0].angle_between(Quat::IDENTITY);
    assert!(
        locked_angle < 0.05,
        "all-locked anchored body must stay near rest, angle={locked_angle}"
    );

    // Freed swing2 with angular drive: swings under gravity and stays within the 1.2 rad limit.
    let mut hinged_stack = AnimLayerStack::new();
    hinged_stack.push(AnimLayer::dynamics("hinged", make_flap(true)));
    let hinged = hinged_stack.bake_stack(&sk, &opts).expect("hinged bake");
    let mut p_hinged = sk.bind_pose_pose();
    hinged.clip.sample_pose(0.4, &mut p_hinged);
    let hinged_angle = p_hinged.rotations[0].angle_between(Quat::IDENTITY);
    assert!(
        hinged_angle > 0.1 && hinged_angle < 1.35,
        "hinged flap should swing under gravity within limit, angle={hinged_angle}"
    );
}

#[test]
fn articulation_guesses_shapes_extends_chain_and_honors_first_joint_limits() {
    let sk = chain_skeleton("tail", 6, 0.25);
    let initial_chain: Vec<String> = (1..=3).map(|i| format!("tail_{i}")).collect();
    let mut art = build_articulation_from_chain(
        &sk,
        "tail_chain",
        &initial_chain,
        JointDriveConfig::new(4.0, 0.8, 100.0),
    )
    .expect("build articulation");
    assert_eq!(art.links.len(), 3);
    // Every link has an auto-guessed capsule shape.
    for link in &art.links {
        assert!(matches!(link.shape, DynamicsShape::Capsule { .. }));
    }

    // Customize link 1's shape, then extend starting from the last link (`tail_3`).
    art.links[1].shape = DynamicsShape::Sphere { radius: 0.09 };
    let ext = vec!["tail_3".into(), "tail_4".into(), "tail_5".into()];
    let added = extend_articulation_chain(&sk, &mut art, &ext).expect("extend");
    assert_eq!(added, 2);
    assert_eq!(art.links.len(), 5);
    assert_eq!(
        art.links[1].shape,
        DynamicsShape::Sphere { radius: 0.09 },
        "extending must preserve authored link shapes"
    );

    // Limit the first joint tightly (0.2 rad) and apply sideways gravity.
    art.links[0].swing1 = AxisMotion::Limited { low: -0.2, high: 0.2 };
    art.links[0].swing2 = AxisMotion::Limited { low: -0.2, high: 0.2 };
    art.links[0].twist = AxisMotion::Locked;
    art.angular_drive = JointDriveConfig::new(0.0, 0.0, 0.0);

    let mut spec = DynamicsLayerSpec::default();
    spec.settings.gravity = [9.81, 0.0, 0.0];
    spec.articulations.push(art);

    let mut stack = AnimLayerStack::new();
    stack.push(AnimLayer::dynamics("tail_dyn", spec));
    let baked = stack
        .bake_stack(
            &sk,
            &BakeOptions {
                start_frame: 0,
                end_frame: 45,
                clip_fps: 60.0,
                mode: FlattenMode::every_frame(),
                clip_name: "tail_bake".into(),
            },
        )
        .expect("bake tail");

    let mut sample_pose = sk.bind_pose_pose();
    let mut max_first_angle = 0.0_f32;
    let mut max_tip_x = 0.0_f32;
    for frame in 1..=45 {
        let t = (frame as f32) / 60.0;
        baked.clip.sample_pose(t, &mut sample_pose);
        let a = sample_pose.rotations[1].angle_between(Quat::IDENTITY);
        max_first_angle = max_first_angle.max(a);
        let globals = strict_rig_transforms(&sk, &sample_pose);
        max_tip_x = max_tip_x.max(globals[5].p.x);
    }
    // Link 0 (`tail_1`) must bend under gravity but stay bounded by its 0.2 rad first-joint limit.
    assert!(
        max_first_angle > 0.05 && max_first_angle < 0.35,
        "first joint limit must clamp link 0 deflection, max_first_angle={max_first_angle}"
    );
    // Tip (`tail_5`) deflects further in +X during the swing under sideways gravity.
    assert!(
        max_tip_x > 0.35,
        "tail tip should deflect in +X under gravity, max_tip_x={max_tip_x}"
    );
}

#[test]
fn wind_field_aims_along_local_z_with_deterministic_turbulence() {
    let sk = Skeleton::from_local_bind(
        vec!["leaf".into()],
        vec![None],
        vec![translated(Vec3::new(0.0, 1.0, 0.0))],
    )
    .expect("skeleton");

    let make_wind_spec = |seed: u64, rot_y_90: bool| {
        let mut spec = DynamicsLayerSpec::default();
        spec.settings.gravity_enabled = false;
        spec.settings.seed = seed;
        let mut b = DynamicsBodySpec::dynamic("leaf", "leaf", DynamicsShape::Sphere { radius: 0.1 });
        b.props.density = 10.0;
        spec.bodies.push(b);

        let mut wind = DynamicsWindSpec {
            strength: 8.0,
            turbulence_strength: 3.0,
            turbulence_frequency: 1.2,
            turbulence_speed: 2.5,
            seed,
            ..DynamicsWindSpec::default()
        };
        if rot_y_90 {
            // Rotating +90 deg about Y maps local +Z to +X.
            let half = std::f32::consts::FRAC_PI_4;
            wind.frame.rotation = [0.0, half.sin(), 0.0, half.cos()];
        }
        spec.winds.push(wind);
        spec
    };

    let opts = BakeOptions {
        start_frame: 0,
        end_frame: 30,
        clip_fps: 60.0,
        mode: FlattenMode::every_frame(),
        clip_name: "wind".into(),
    };

    // Unrotated wind blows along +Z.
    let mut s_z1 = AnimLayerStack::new();
    s_z1.push(AnimLayer::dynamics("w", make_wind_spec(7, false)));
    let r_z1 = s_z1.bake_stack(&sk, &opts).expect("wind z 1");

    let mut s_z2 = AnimLayerStack::new();
    s_z2.push(AnimLayer::dynamics("w", make_wind_spec(7, false)));
    let r_z2 = s_z2.bake_stack(&sk, &opts).expect("wind z 2");
    assert_eq!(
        clip_canonical_key_bytes(&r_z1.clip),
        clip_canonical_key_bytes(&r_z2.clip),
        "identical wind seed must produce identical keys"
    );

    let mut p_z = sk.bind_pose_pose();
    r_z1.clip.sample_pose(0.5, &mut p_z);
    assert!(
        p_z.translations[0].z > 0.3,
        "wind +Z moves leaf in +Z: {:?}",
        p_z.translations[0]
    );

    // Rotated +90 deg about Y aims wind along +X.
    let mut s_x = AnimLayerStack::new();
    s_x.push(AnimLayer::dynamics("w", make_wind_spec(7, true)));
    let r_x = s_x.bake_stack(&sk, &opts).expect("wind x");
    let mut p_x = sk.bind_pose_pose();
    r_x.clip.sample_pose(0.5, &mut p_x);
    assert!(
        p_x.translations[0].x > 0.3,
        "rotated wind moves leaf in +X: {:?}",
        p_x.translations[0]
    );

    // Different seed changes turbulence.
    let mut s_other = AnimLayerStack::new();
    s_other.push(AnimLayer::dynamics("w", make_wind_spec(99, false)));
    let r_other = s_other.bake_stack(&sk, &opts).expect("wind other");
    assert_ne!(r_z1.canonical_key_hash, r_other.canonical_key_hash);
}

#[test]
fn body_to_body_joint_and_world_space_attractor() {
    let sk = Skeleton::from_local_bind(
        vec!["a".into(), "b".into(), "orb".into()],
        vec![None, None, None],
        vec![
            translated(Vec3::new(0.0, 2.0, 0.0)),
            translated(Vec3::new(0.5, 2.0, 0.0)),
            translated(Vec3::new(0.0, 0.0, 0.0)),
        ],
    )
    .expect("skeleton");

    let mut spec = DynamicsLayerSpec::default();
    spec.settings.gravity_enabled = false;
    spec.bodies.push(DynamicsBodySpec::kinematic(
        "a",
        "a",
        DynamicsShape::Sphere { radius: 0.1 },
    ));
    spec.bodies.push(DynamicsBodySpec::dynamic(
        "b",
        "b",
        DynamicsShape::Sphere { radius: 0.1 },
    ));
    let mut orb = DynamicsBodySpec::dynamic("orb", "orb", DynamicsShape::Sphere { radius: 0.1 });
    orb.props.density = 10.0;
    spec.bodies.push(orb);

    // Rigid weld-like joint tying body `b` to kinematic `a` at offset 0.5 m.
    let mut link = DynamicsJointSpec::between(
        "a_to_b",
        DynamicsBodyRef::Body("a".into()),
        DynamicsBodyRef::Body("b".into()),
    );
    link.local_pose0 = LocalFrame::from_position([0.5, 0.0, 0.0]);
    link.limits = JointAxisLimits::all_locked();
    spec.joints.push(link);

    // Single-body world-space attractor pulling `orb` from (0, 0, 0) toward (2, 1, 0).
    let attractor = DynamicsJointSpec::world_attractor(
        "pull_orb",
        DynamicsBodyRef::Body("orb".into()),
        LocalFrame::from_position([2.0, 1.0, 0.0]),
        JointDriveConfig::new(25.0, 6.0, 200.0),
        JointDriveConfig::default(),
    );
    spec.joints.push(attractor);

    // Move kinematic `a` up to y = 3.0.
    let mut base = AnimationClip::empty("move_a", 1.0);
    base.sample_rate = 60.0;
    base.tracks.push(JointTrack {
        joint: 0,
        translations: TrackCurve::Animated {
            times: vec![0.0, 1.0],
            values: vec![Vec3::new(0.0, 2.0, 0.0), Vec3::new(0.0, 3.0, 0.0)],
            exact_rotation: false,
        },
        rotations: TrackCurve::Static(Quat::IDENTITY),
        scales: TrackCurve::Static(Vec3::ONE),
    });

    let mut stack = AnimLayerStack::new();
    stack.push(AnimLayer::keyframe("base", base));
    stack.push(AnimLayer::dynamics("dyn", spec));

    let baked = stack
        .bake_stack(
            &sk,
            &BakeOptions {
                start_frame: 0,
                end_frame: 60,
                clip_fps: 60.0,
                mode: FlattenMode::every_frame(),
                clip_name: "joints_bake".into(),
            },
        )
        .expect("bake joints");

    let mut end = sk.bind_pose_pose();
    baked.clip.sample_pose(1.0, &mut end);
    assert!(
        (end.translations[1].y - 3.0).abs() < 0.15,
        "jointed body b should rise with kinematic body a, got y={}",
        end.translations[1].y
    );
    assert!(
        end.translations[2].x > 1.2 && end.translations[2].y > 0.6,
        "world attractor should pull orb toward (2, 1, 0), got {:?}",
        end.translations[2]
    );
}

#[test]
fn layer_stack_polish_above_independent_layers_and_flatten_modes() {
    let sk = Skeleton::from_local_bind(
        vec!["box_a".into(), "box_b".into()],
        vec![None, None],
        vec![
            translated(Vec3::new(0.0, 1.0, 0.0)),
            translated(Vec3::new(0.0, 1.0, 0.0)),
        ],
    )
    .expect("skeleton");

    // Two overlapping bodies in TWO separate dynamics layers must never collide or interact.
    let mut spec1 = DynamicsLayerSpec::default();
    spec1.settings.gravity = [0.0, -5.0, 0.0];
    spec1.bodies.push(DynamicsBodySpec::dynamic(
        "box_a",
        "box_a",
        DynamicsShape::Sphere { radius: 0.25 },
    ));

    let mut spec2 = DynamicsLayerSpec::default();
    spec2.settings.gravity = [0.0, 5.0, 0.0];
    spec2.bodies.push(DynamicsBodySpec::dynamic(
        "box_b",
        "box_b",
        DynamicsShape::Sphere { radius: 0.25 },
    ));

    // Upper additive polish layer offsets box_a by +0.5 in X.
    let mut polish = AnimationClip::empty("polish", 0.5);
    polish.sample_rate = 60.0;
    polish.tracks.push(JointTrack {
        joint: 0,
        translations: TrackCurve::Static(Vec3::new(0.5, 1.0, 0.0)),
        rotations: TrackCurve::Static(Quat::IDENTITY),
        scales: TrackCurve::Static(Vec3::ONE),
    });

    // Base keyframe layer with keys at frames 0, 15, 30.
    let mut base = AnimationClip::empty("base", 0.5);
    base.sample_rate = 60.0;
    base.tracks.push(JointTrack {
        joint: 0,
        translations: TrackCurve::Animated {
            times: vec![0.0, 0.25, 0.5],
            values: vec![
                Vec3::new(0.0, 1.0, 0.0),
                Vec3::new(0.0, 1.0, 0.0),
                Vec3::new(0.0, 1.0, 0.0),
            ],
            exact_rotation: false,
        },
        rotations: TrackCurve::Static(Quat::IDENTITY),
        scales: TrackCurve::Static(Vec3::ONE),
    });

    let mut stack = AnimLayerStack::new();
    stack.push(AnimLayer::keyframe("base", base));
    stack.push(AnimLayer::dynamics("dyn_a", spec1));
    stack.push(AnimLayer::dynamics("dyn_b", spec2));
    stack.push(AnimLayer::additive_keyframe("polish", polish));

    let full = stack
        .bake_stack(
            &sk,
            &BakeOptions {
                start_frame: 0,
                end_frame: 30,
                clip_fps: 60.0,
                mode: FlattenMode::every_frame(),
                clip_name: "full".into(),
            },
        )
        .expect("bake full");
    let mut end = sk.bind_pose_pose();
    full.clip.sample_pose(0.5, &mut end);
    // box_a fell under -5 gravity and got +0.5 X from the polish layer above.
    assert!(
        end.translations[0].y < 0.6,
        "box_a fell: {:?}",
        end.translations[0]
    );
    assert!(
        (end.translations[0].x - 0.5).abs() < 1e-3,
        "polish layer added +0.5 X on top of dynamics: {:?}",
        end.translations[0]
    );
    // box_b rose under +5 gravity independently (no collision with box_a at the same origin!).
    assert!(
        end.translations[1].y > 1.4,
        "box_b rose independently: {:?}",
        end.translations[1]
    );

    // Test Flatten On Twos (interval 2, offset 0 -> frames 0, 2, ..., 30 = 16 keys).
    let mut stack_twos = stack.clone();
    let baked_twos = stack_twos
        .bake_dynamics_layer_in_place(
            &sk,
            1,
            &BakeOptions {
                start_frame: 0,
                end_frame: 30,
                clip_fps: 60.0,
                mode: FlattenMode::on_twos(0),
                clip_name: "twos".into(),
            },
        )
        .expect("bake on twos");
    assert_eq!(baked_twos.key_frame_count, 16);
    assert!(!stack_twos.layers[1].is_dynamics(), "baked layer is now keyframe");

    // Test Flatten Layer In Dest Keys (base has 3 keys at 0.0, 0.25, 0.5).
    let mut stack_in_keys = stack.clone();
    let flattened = stack_in_keys
        .flatten_layer_down(
            &sk,
            1,
            &BakeOptions {
                start_frame: 0,
                end_frame: 30,
                clip_fps: 60.0,
                mode: FlattenMode::InDestKeys,
                clip_name: "in_keys".into(),
            },
        )
        .expect("flatten in dest keys");
    assert_eq!(flattened.key_frame_count, 3);
    assert_eq!(stack_in_keys.layers.len(), 3);
}

#[test]
fn deterministic_bake_canonical_bytes_cross_arch() {
    let sk = full_scene_skeleton(8);
    let base = full_scene_base_clip(&sk);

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

    // Kinematic hand sweeping into a dynamic falling prop.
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

    // Anchored hinged flap with spring drive.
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

    // Dynamic orb pulled by a world attractor.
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

    // 8-link FK tail articulation with auto-guessed shapes.
    let tail_names: Vec<String> = (0..8).map(|i| format!("tail_{i}")).collect();
    let tail = build_articulation_from_chain(&sk, "tail", &tail_names, JointDriveConfig::new(3.0, 0.6, 80.0))
        .expect("tail articulation");
    spec.articulations.push(tail);

    // Turbulent wind blowing diagonally.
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

    // Upper additive polish layer on tail_7.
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

    let opts = BakeOptions {
        start_frame: 0,
        end_frame: 60,
        clip_fps: 60.0,
        mode: FlattenMode::every_frame(),
        clip_name: "det_scene".into(),
    };

    let run_a = stack.bake_stack(&sk, &opts).expect("bake A");
    let run_b = stack.bake_stack(&sk, &opts).expect("bake B");

    let bytes_a = clip_canonical_key_bytes(&run_a.clip);
    let bytes_b = clip_canonical_key_bytes(&run_b.clip);
    assert_eq!(bytes_a, bytes_b, "repeated bakes must be byte-for-byte equal");
    assert_eq!(run_a.canonical_key_hash, run_b.canonical_key_hash);
    assert_eq!(run_a.canonical_key_hash, clip_canonical_key_hash(&run_a.clip));
    assert!(run_a.simulated_steps >= 60);

    // Check gizmo generation produces shapes, wind arrow, and joints.
    let gizmos = stack.layers[1]
        .as_dynamics()
        .expect("dyn")
        .gizmos(true, &sk, &sk.bind_pose_pose());
    assert!(gizmos.iter().any(|g| matches!(g, DynamicsGizmo::Shape { .. })));
    assert!(gizmos.iter().any(|g| matches!(g, DynamicsGizmo::Wind { .. })));
    assert!(gizmos.iter().any(|g| matches!(g, DynamicsGizmo::Joint { .. })));

    // The inertia rotation order `(R * I) * Rᵀ` (ADR-14732) moves the simulated chain and so the
    // hash; the byte length is unchanged. A tree with only `Mat3::rotate_tensor` put back to the
    // earlier `R * (I * Rᵀ)` reproduces the earlier pin `0x3e29_ce10_22c7_ba47` exactly.
    const EXPECTED_CANONICAL_BYTES: usize = 17_543;
    const EXPECTED_CANONICAL_HASH: u64 = 0x29f9_cc0a_9129_108a;

    assert_eq!(
        bytes_a.len(),
        EXPECTED_CANONICAL_BYTES,
        "baked canonical byte length must match pinned x86_64/aarch64 golden"
    );
    assert_eq!(
        run_a.canonical_key_hash, EXPECTED_CANONICAL_HASH,
        "baked canonical key hash must match pinned x86_64/aarch64 golden (got 0x{:016x})",
        run_a.canonical_key_hash
    );

    eprintln!(
        "DYNAMICS_BAKE_DETERMINISM bytes={} hash=0x{:016x} steps={}",
        bytes_a.len(),
        run_a.canonical_key_hash,
        run_a.simulated_steps
    );
}

#[test]
fn runtime_ecs_dynamics_layer_runs_alongside_spring_bones() {
    let mut app = App::new();
    app.add_plugins((regia_app::MinimalPlugins, AnimationPlugin));
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
        std::time::Duration::from_micros(16_667),
    ));

    // Skeleton with two independent branches: branch_dyn (dynamics layer) and branch_spring (spring bones).
    let sk = Arc::new(
        Skeleton::from_local_bind(
            vec![
                "root".into(),
                "dyn_tip".into(),
                "spring_a".into(),
                "spring_b".into(),
            ],
            vec![None, Some(0), Some(0), Some(2)],
            vec![
                LocalBind::default(),
                translated(Vec3::new(0.0, 1.0, 0.0)),
                translated(Vec3::new(0.5, 0.0, 0.0)),
                translated(Vec3::new(0.0, 0.4, 0.0)),
            ],
        )
        .expect("skeleton"),
    );

    let clip = AnimationClip::empty("idle", 1.0);
    let rig = app.world_mut().spawn(Transform::default()).id();
    let binding = regia_animation::components::spawn_skeleton(app.world_mut(), Arc::clone(&sk));
    let dyn_tip_entity = binding.joints[1];

    let mut dyn_spec = DynamicsLayerSpec::default();
    dyn_spec.bodies.push(DynamicsBodySpec::dynamic(
        "falling_tip",
        "dyn_tip",
        DynamicsShape::Sphere { radius: 0.1 },
    ));
    let mut dynamics = DynamicsLayers::new();
    dynamics.push_dynamics("props", dyn_spec);

    let spring_setup = SpringBoneSetup {
        chains: vec![SpringChain {
            name: "antenna".into(),
            joints: vec!["spring_a".into(), "spring_b".into()],
            stiffness: 0.3,
            damping: 0.2,
            gravity_dir: Vec3::NEG_Y,
            gravity_power: 1.0,
            hit_radius: 0.05,
            colliders: Vec::new(),
            enabled: true,
        }],
        ..SpringBoneSetup::default()
    };
    let springs = SpringBones::new(spring_setup);

    app.world_mut()
        .entity_mut(rig)
        .insert((binding, Animator::single(clip, true), dynamics, springs));

    for _ in 0..20 {
        app.update();
    }

    let tip_xf = app
        .world()
        .get::<Transform>(dyn_tip_entity)
        .copied()
        .expect("tip transform");
    assert!(
        tip_xf.translation.y < 0.9,
        "dynamics layer should let dyn_tip fall under gravity in runtime ECS, got y={}",
        tip_xf.translation.y
    );
}

/// Performance benchmark for a 32-link chain layer on one desktop thread at 60 Hz and four substeps.
#[test]
#[ignore]
fn bench_32_link_chain_60hz_4_substeps() {
    let sk = chain_skeleton("link", 33, 0.15);
    let chain_names: Vec<String> = (1..=32).map(|i| format!("link_{i}")).collect();
    let mut art = build_articulation_from_chain(
        &sk,
        "chain32",
        &chain_names,
        JointDriveConfig::new(5.0, 0.8, 120.0),
    )
    .expect("32-link chain");
    for link in &mut art.links {
        link.props.enable_collisions = false;
    }

    let mut spec = DynamicsLayerSpec {
        settings: DynamicsLayerSettings {
            gravity_enabled: true,
            gravity: [0.0, -9.81, 0.0],
            substeps: 4,
            scale: 1.0,
            step_hz: 60.0,
            show_gizmos: false,
            seed: 1,
        },
        ..DynamicsLayerSpec::default()
    };
    spec.articulations.push(art);
    spec.winds.push(DynamicsWindSpec::default());

    let mut world =
        regia_animation::dynamics_layer::DynamicsWorldState::build(&spec, &sk, &sk.bind_pose_pose())
            .expect("build 32-link world");
    let input = sk.bind_pose_pose();
    let mut out = input.clone();

    // Warm up 10 steps.
    for _ in 0..10 {
        world.step_once(
            &sk,
            &input,
            &mut out,
            1.0,
            regia_animation::dynamics_layer::LayerBlendMode::Blend,
        );
    }

    const STEPS: usize = 300;
    let start = std::time::Instant::now();
    for _ in 0..STEPS {
        world.step_once(
            &sk,
            &input,
            &mut out,
            1.0,
            regia_animation::dynamics_layer::LayerBlendMode::Blend,
        );
    }
    let elapsed = start.elapsed();
    let ms_per_step = (elapsed.as_secs_f64() * 1000.0) / (STEPS as f64);
    eprintln!(
        "BENCH_32_LINK_CHAIN steps={STEPS} bodies={} joints={} total_ms={:.3} ms_per_step={:.4}",
        world.body_count(),
        world.joint_count(),
        elapsed.as_secs_f64() * 1000.0,
        ms_per_step
    );
}

#[test]
fn bake_in_place_preserves_weighted_and_additive_output() {
    use regia_animation::dynamics_layer::LayerBlendMode;
    let sk = chain_skeleton("joint", 2, 1.0);
    for mode in [
        LayerBlendMode::Blend,
        LayerBlendMode::Additive,
        LayerBlendMode::Subtractive,
    ] {
        let mut spec = DynamicsLayerSpec::default();
        spec.bodies.push(DynamicsBodySpec::dynamic(
            "tip",
            "joint_1",
            DynamicsShape::Sphere { radius: 0.1 },
        ));
        let mut stack = AnimLayerStack::new();
        stack.push(AnimLayer::keyframe("base", AnimationClip::empty("base", 1.0)));
        let mut layer = AnimLayer::dynamics("secondary", spec);
        layer.weight = 0.25;
        layer.blend_mode = mode;
        stack.push(layer);
        let options = BakeOptions {
            end_frame: 12,
            ..BakeOptions::default()
        };
        let before = stack.bake_stack(&sk, &options).expect("before");
        stack
            .bake_dynamics_layer_in_place(&sk, 1, &options)
            .expect("replace");
        let after = stack.bake_stack(&sk, &options).expect("after");
        assert_eq!(
            clip_canonical_key_bytes(&before.clip),
            clip_canonical_key_bytes(&after.clip),
            "mode {mode:?}"
        );
    }
}

#[test]
fn stacked_dynamics_do_not_depend_on_recording_interval() {
    let sk = chain_skeleton("joint", 3, 0.5);
    let mut stack = AnimLayerStack::new();
    stack.push(AnimLayer::keyframe("base", AnimationClip::empty("base", 1.0)));
    let mut lower = DynamicsLayerSpec::default();
    lower.bodies.push(DynamicsBodySpec::dynamic(
        "middle",
        "joint_1",
        DynamicsShape::Sphere { radius: 0.1 },
    ));
    stack.push(AnimLayer::dynamics("lower", lower));
    let mut upper = DynamicsLayerSpec::default();
    upper.bodies.push(DynamicsBodySpec::anchored(
        "tip",
        "joint_2",
        DynamicsShape::Sphere { radius: 0.1 },
    ));
    stack.push(AnimLayer::dynamics("upper", upper));
    let options = BakeOptions {
        end_frame: 12,
        ..BakeOptions::default()
    };
    let dense = stack.bake_stack(&sk, &options).expect("dense");
    let sparse = stack
        .bake_stack(
            &sk,
            &BakeOptions {
                mode: FlattenMode::on_twos(0),
                ..options
            },
        )
        .expect("sparse");
    for frame in (0..=12).step_by(2) {
        let mut a = sk.bind_pose_pose();
        let mut b = a.clone();
        regia_animation::dynamics_layer::strict_sample_clip(&sk, &dense.clip, frame as f32 / 60.0, &mut a);
        regia_animation::dynamics_layer::strict_sample_clip(&sk, &sparse.clip, frame as f32 / 60.0, &mut b);
        assert_eq!(a, b, "frame {frame}");
    }
}

#[test]
fn strict_fk_accumulates_ancestor_scale_and_roundtrips_dynamic_translation() {
    let sk = chain_skeleton("joint", 3, 1.0);
    let mut pose = sk.bind_pose_pose();
    pose.scales[0] = Vec3::splat(2.0);
    pose.scales[1] = Vec3::splat(3.0);
    let globals = strict_rig_transforms(&sk, &pose);
    assert_eq!(globals[2].p.y, 8.0);
    let mut spec = DynamicsLayerSpec::default();
    spec.settings.gravity_enabled = false;
    spec.bodies.push(DynamicsBodySpec::dynamic(
        "tip",
        "joint_2",
        DynamicsShape::Sphere { radius: 0.1 },
    ));
    let world = regia_animation::dynamics_layer::DynamicsWorldState::build(&spec, &sk, &pose).expect("world");
    let mut output = pose.clone();
    world.write_pose(&sk, &pose, &globals, &mut output, 1.0, Default::default());
    assert_eq!(output, pose);
}

#[test]
fn preview_and_live_joint_gizmos_use_authored_pivots() {
    use regia_animation::dynamics_layer::{DynamicsWorldState, preview_gizmos};
    let sk = chain_skeleton("joint", 2, 1.0);
    let pose = sk.bind_pose_pose();
    let mut spec = DynamicsLayerSpec::default();
    let mut body = DynamicsBodySpec::anchored("tip", "joint_1", DynamicsShape::Sphere { radius: 0.1 });
    body.shape_offset.position = [0.4, 0.0, 0.0];
    body.anchor_local_pose0.position = [0.2, 0.0, 0.0];
    body.anchor_local_pose1.position = [0.0, 0.3, 0.0];
    spec.bodies.push(body);
    let mut attractor = DynamicsJointSpec::world_attractor(
        "pull",
        DynamicsBodyRef::Body("tip".into()),
        LocalFrame::default(),
        JointDriveConfig::default(),
        JointDriveConfig::default(),
    );
    attractor.local_pose1.position = [0.0, 0.5, 0.0];
    spec.joints.push(attractor);
    let world = DynamicsWorldState::build(&spec, &sk, &pose).expect("world");
    for gizmos in [preview_gizmos(&spec, &sk, &pose), world.gizmos(&spec)] {
        for (id, expected_a, expected_b) in [
            ("anchor:tip", [0.2, 1.0, 0.0], [0.0, 1.3, 0.0]),
            ("joint:pull", [0.0, 0.0, 0.0], [0.0, 1.5, 0.0]),
        ] {
            let gizmo = gizmos
                .iter()
                .find(|g| matches!(g, DynamicsGizmo::Joint { id: key, .. } if key == id))
                .expect("joint gizmo");
            if let DynamicsGizmo::Joint {
                position_a,
                position_b,
                ..
            } = gizmo
            {
                for (actual, expected) in position_a
                    .iter()
                    .zip(expected_a)
                    .chain(position_b.iter().zip(expected_b))
                {
                    assert!((actual - expected).abs() < 1e-6, "{id}: {gizmo:?}");
                }
            }
        }
    }
}

#[test]
fn runtime_clone_restores_fractional_step_accumulator() {
    let sk = chain_skeleton("joint", 2, 0.5);
    let mut spec = DynamicsLayerSpec::default();
    spec.bodies.push(DynamicsBodySpec::dynamic(
        "tip",
        "joint_1",
        DynamicsShape::Sphere { radius: 0.1 },
    ));
    spec.winds.push(DynamicsWindSpec::default());
    let mut a = AnimLayer::dynamics("secondary", spec);
    let bind = sk.bind_pose_pose();
    a.as_dynamics_mut()
        .expect("layer")
        .step_runtime(true, 1.0, Default::default(), &sk, &mut bind.clone(), 0.021)
        .expect("warmup");
    let mut b = a.clone();
    for dt in [0.005, 0.02, 0.0, 0.012, 0.034] {
        let mut out_a = bind.clone();
        let mut out_b = bind.clone();
        a.as_dynamics_mut()
            .expect("layer")
            .step_runtime(true, 1.0, Default::default(), &sk, &mut out_a, dt)
            .expect("step");
        b.as_dynamics_mut()
            .expect("layer")
            .step_runtime(true, 1.0, Default::default(), &sk, &mut out_b, dt)
            .expect("step restored");
        assert_eq!(out_a, out_b);
        assert_eq!(
            a.as_dynamics()
                .expect("layer")
                .world_state()
                .expect("world")
                .step_count(),
            b.as_dynamics()
                .expect("layer")
                .world_state()
                .expect("world")
                .step_count()
        );
    }
}

#[test]
fn bake_options_refuse_nonfinite_or_unbounded_time_ranges() {
    let options = BakeOptions {
        end_frame: 1,
        clip_fps: 1e-30,
        ..BakeOptions::default()
    };
    assert_eq!(
        options.validate().expect_err("unbounded duration").code,
        "bad_range"
    );
    let sk = chain_skeleton("joint", 1, 1.0);
    let mut spec = DynamicsLayerSpec::default();
    spec.settings.step_hz = 480.0;
    let mut stack = AnimLayerStack::new();
    stack.push(AnimLayer::dynamics("secondary", spec));
    assert_eq!(
        stack
            .bake_stack(
                &sk,
                &BakeOptions {
                    end_frame: 1,
                    clip_fps: 0.0001,
                    ..BakeOptions::default()
                }
            )
            .expect_err("step budget")
            .code,
        "bad_range"
    );
}

#[test]
fn articulation_refuses_swing_ranges_the_core_cannot_represent() {
    let sk = chain_skeleton("joint", 2, 0.5);
    let mut art = build_articulation_from_chain(
        &sk,
        "chain",
        &["joint_0".into(), "joint_1".into()],
        JointDriveConfig::default(),
    )
    .expect("chain");
    art.links[0].swing1 = AxisMotion::Limited { low: 0.1, high: 0.5 };
    assert_eq!(art.validate().expect_err("asymmetric swing").code, "bad_setting");
}

#[test]
fn cone_joint_refuses_asymmetric_swing_but_pyramid_accepts_it() {
    let mut limits = JointAxisLimits::all_locked();
    limits.swing1 = AxisMotion::Limited { low: 0.1, high: 0.5 };
    assert_eq!(
        limits.validate().expect_err("asymmetric cone").code,
        "bad_setting"
    );
    limits.swing_type = regia_animation::dynamics_layer::DynamicsSwingType::Pyramid;
    limits.validate().expect("asymmetric pyramid");
}

#[test]
fn rotated_nonuniform_ancestor_scales_use_affine_translation() {
    let sk = chain_skeleton("joint", 3, 1.0);
    let mut pose = sk.bind_pose_pose();
    pose.translations[1] = Vec3::ZERO;
    pose.translations[2] = Vec3::X;
    pose.scales[0] = Vec3::new(2.0, 4.0, 1.0);
    pose.scales[1] = Vec3::new(3.0, 1.0, 1.0);
    pose.rotations[1] = Quat::from_rotation_z(std::f32::consts::FRAC_PI_2);
    let globals = strict_rig_transforms(&sk, &pose);
    assert!((globals[2].p.y - 12.0).abs() < 1e-5, "{:?}", globals[2].p);
    let mut spec = DynamicsLayerSpec::default();
    spec.settings.gravity_enabled = false;
    spec.bodies.push(DynamicsBodySpec::dynamic(
        "tip",
        "joint_2",
        DynamicsShape::Sphere { radius: 0.1 },
    ));
    let world = regia_animation::dynamics_layer::DynamicsWorldState::build(&spec, &sk, &pose).expect("world");
    let mut out = pose.clone();
    world.write_pose(&sk, &pose, &globals, &mut out, 1.0, Default::default());
    assert!((out.translations[2] - pose.translations[2]).length() < 1e-5);
}

#[test]
fn baked_layer_keeps_unowned_lower_tracks_live() {
    let sk = chain_skeleton("joint", 2, 1.0);
    let mut base = AnimationClip::empty("base", 1.0);
    base.tracks.push(JointTrack {
        joint: 0,
        translations: TrackCurve::Static(Vec3::ZERO),
        rotations: TrackCurve::Static(Quat::IDENTITY),
        scales: TrackCurve::Static(Vec3::ONE),
    });
    let mut spec = DynamicsLayerSpec::default();
    spec.bodies.push(DynamicsBodySpec::dynamic(
        "tip",
        "joint_1",
        DynamicsShape::Sphere { radius: 0.1 },
    ));
    let mut stack = AnimLayerStack::new();
    stack.push(AnimLayer::keyframe("base", base));
    stack.push(AnimLayer::dynamics("secondary", spec));
    let options = BakeOptions {
        end_frame: 2,
        ..BakeOptions::default()
    };
    stack
        .bake_dynamics_layer_in_place(&sk, 1, &options)
        .expect("bake layer");
    if let regia_animation::dynamics_layer::AnimLayerKind::Keyframe(layer) = &mut stack.layers[0].kind {
        layer.clip.tracks[0].translations = TrackCurve::Static(Vec3::new(2.0, 0.0, 0.0));
    }
    let result = stack.bake_stack(&sk, &options).expect("evaluate edit below");
    let mut pose = sk.bind_pose_pose();
    result.clip.sample_pose(0.0, &mut pose);
    assert_eq!(
        pose.translations[0].x, 2.0,
        "baking the tip must not freeze the lower root track"
    );
}

#[test]
fn mixed_rate_step_order_does_not_change_near_recording_boundaries() {
    let sk = chain_skeleton("joint", 3, 0.5);
    let mut base = AnimationClip::empty("base", 0.2);
    base.tracks.push(JointTrack {
        joint: 0,
        translations: TrackCurve::Animated {
            times: vec![0.0, 0.099_993, 0.2],
            values: vec![Vec3::ZERO; 3],
            exact_rotation: false,
        },
        rotations: TrackCurve::Static(Quat::IDENTITY),
        scales: TrackCurve::Static(Vec3::ONE),
    });
    let mut lower = DynamicsLayerSpec::default();
    lower.settings.step_hz = 9.9999;
    lower.bodies.push(DynamicsBodySpec::dynamic(
        "middle",
        "joint_1",
        DynamicsShape::Sphere { radius: 0.1 },
    ));
    let mut upper = DynamicsLayerSpec::default();
    upper.settings.step_hz = 20.0;
    upper.bodies.push(DynamicsBodySpec::anchored(
        "tip",
        "joint_2",
        DynamicsShape::Sphere { radius: 0.1 },
    ));
    let mut stack = AnimLayerStack::new();
    stack.push(AnimLayer::keyframe("base", base));
    stack.push(AnimLayer::dynamics("lower", lower));
    stack.push(AnimLayer::dynamics("upper", upper));
    let options = BakeOptions {
        clip_fps: 10.0,
        end_frame: 2,
        ..BakeOptions::default()
    };
    let sparse = stack.bake_stack(&sk, &options).expect("sparse");
    let dense = stack
        .bake_stack(
            &sk,
            &BakeOptions {
                mode: FlattenMode::UnionKeys,
                ..options
            },
        )
        .expect("extra key near step boundary");
    for time in [0.0, 0.1, 0.2] {
        let mut a = sk.bind_pose_pose();
        let mut b = a.clone();
        regia_animation::dynamics_layer::strict_sample_clip(&sk, &sparse.clip, time, &mut a);
        regia_animation::dynamics_layer::strict_sample_clip(&sk, &dense.clip, time, &mut b);
        assert_eq!(a, b, "time {time}");
    }
}

#[test]
fn flattening_disabled_layers_does_not_capture_lower_tracks() {
    let sk = chain_skeleton("joint", 1, 1.0);
    let mut base = AnimationClip::empty("base", 1.0);
    base.tracks.push(JointTrack {
        joint: 0,
        translations: TrackCurve::Static(Vec3::ZERO),
        rotations: TrackCurve::Static(Quat::IDENTITY),
        scales: TrackCurve::Static(Vec3::ONE),
    });
    let mut stack = AnimLayerStack::new();
    stack.push(AnimLayer::keyframe("base", base.clone()));
    for name in ["disabled destination", "disabled source"] {
        let mut layer = AnimLayer::keyframe(name, base.clone());
        layer.set_enabled(false);
        stack.push(layer);
    }
    let options = BakeOptions {
        end_frame: 2,
        ..BakeOptions::default()
    };
    stack
        .flatten_layer_down(&sk, 2, &options)
        .expect("flatten disabled pair");
    if let regia_animation::dynamics_layer::AnimLayerKind::Keyframe(layer) = &mut stack.layers[0].kind {
        layer.clip.tracks[0].translations = TrackCurve::Static(Vec3::new(2.0, 0.0, 0.0));
    }
    let result = stack.bake_stack(&sk, &options).expect("evaluate lower edit");
    let mut pose = sk.bind_pose_pose();
    result.clip.sample_pose(0.0, &mut pose);
    assert_eq!(pose.translations[0].x, 2.0);
}

#[test]
fn layer_settings_refuse_a_nonfinite_fixed_step() {
    let settings = DynamicsLayerSettings {
        step_hz: f32::MIN_POSITIVE / 16.0,
        ..DynamicsLayerSettings::default()
    };
    assert_eq!(
        settings.validate().expect_err("nonfinite fixed dt").code,
        "bad_setting"
    );
}

#[test]
fn lookup_names_are_unique_within_each_dynamics_namespace() {
    let sk = chain_skeleton("joint", 2, 0.5);
    let body = DynamicsBodySpec::dynamic("tip", "joint_1", DynamicsShape::Sphere { radius: 0.1 });
    let art = build_articulation_from_chain(
        &sk,
        "chain",
        &["joint_1".into()],
        JointDriveConfig::new(1.0, 1.0, 1.0),
    )
    .expect("articulation");
    let wind = DynamicsWindSpec::default();
    let joint = DynamicsJointSpec::world_attractor(
        "pull",
        DynamicsBodyRef::Body("tip".into()),
        LocalFrame::default(),
        JointDriveConfig::new(1.0, 1.0, 1.0),
        JointDriveConfig::new(1.0, 1.0, 1.0),
    );
    body.validate().expect("valid body");
    art.validate().expect("valid articulation");
    wind.validate().expect("valid wind");
    joint.validate().expect("valid joint");
    for (kind, spec) in [
        (
            "body",
            DynamicsLayerSpec {
                bodies: vec![body.clone(), body.clone()],
                ..Default::default()
            },
        ),
        (
            "articulation",
            DynamicsLayerSpec {
                articulations: vec![art.clone(), art],
                ..Default::default()
            },
        ),
        (
            "wind",
            DynamicsLayerSpec {
                winds: vec![wind.clone(), wind],
                ..Default::default()
            },
        ),
        (
            "joint",
            DynamicsLayerSpec {
                bodies: vec![body],
                joints: vec![joint.clone(), joint],
                ..Default::default()
            },
        ),
    ] {
        let error = spec.validate().expect_err("ambiguous lookup name");
        assert_eq!(error.code, "bad_setting", "{kind}");
        assert!(error.message.starts_with("duplicate"), "{kind}: {error}");
    }
}

#[test]
fn zero_weight_bake_keeps_the_lower_joint_live() {
    let sk = chain_skeleton("joint", 2, 1.0);
    let mut base = AnimationClip::empty("base", 1.0);
    base.tracks.push(JointTrack {
        joint: 1,
        translations: TrackCurve::Static(Vec3::Y),
        rotations: TrackCurve::Static(Quat::IDENTITY),
        scales: TrackCurve::Static(Vec3::ONE),
    });
    let mut spec = DynamicsLayerSpec::default();
    spec.bodies.push(DynamicsBodySpec::dynamic(
        "tip",
        "joint_1",
        DynamicsShape::Sphere { radius: 0.1 },
    ));
    let mut layer = AnimLayer::dynamics("secondary", spec);
    layer.weight = 0.0;
    let mut stack = AnimLayerStack::new();
    stack.push(AnimLayer::keyframe("base", base));
    stack.push(layer);
    let options = BakeOptions {
        end_frame: 2,
        ..BakeOptions::default()
    };
    stack
        .bake_dynamics_layer_in_place(&sk, 1, &options)
        .expect("bake");
    if let regia_animation::dynamics_layer::AnimLayerKind::Keyframe(layer) = &mut stack.layers[0].kind {
        layer.clip.tracks[0].translations = TrackCurve::Static(Vec3::new(0.0, 3.0, 0.0));
    }
    let result = stack.bake_stack(&sk, &options).expect("evaluate lower edit");
    let mut pose = sk.bind_pose_pose();
    result.clip.sample_pose(0.0, &mut pose);
    assert_eq!(pose.translations[1].y, 3.0);
}
