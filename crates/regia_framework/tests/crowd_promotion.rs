// SPDX-License-Identifier: MPL-2.0
//! Crowd promotion (ADR-10992, `book/agents/crowd-promotion.md`): hand-off, the nearest-first cap
//! and the demotion timer, on a world stepped by hand (crowd step, then the promotion pass, then
//! the link records), as the fixed schedule runs them.

use std::sync::Arc;

use regia_animation::demo_rig::{DemoGait, DemoRig, demo_humanoid, demo_locomotion};
use regia_animation::foot_ik::FootPlacement;
use regia_animation::{
    Animator, CrowdAgentDesc, CrowdAgentId, CrowdAnimation, CrowdAnimator, CrowdArchetype, CrowdLod,
    CrowdMember, CrowdSettings, JointGlobals, Pose, Skeleton, SkinPalette,
};
use regia_app::prelude::*;
use regia_core::math::{Mat4, Vec3, det_yaw_of, det_yaw_quat};
use regia_ecs::ecs::system::RunSystemOnce;
use regia_framework::character::{
    Character, CharacterInput, CharacterMovement, CharacterState, FlatPlaneQuery, MovementMode,
    RootMotionDriven, step_character,
};
use regia_framework::crowd_promotion::{
    CODE_ALREADY_PROMOTED, CODE_CAP_REACHED, CODE_NOT_AGENT, CODE_NOT_PROMOTED, CrowdAgentLink, CrowdBodyOf,
    CrowdCharacterBody, CrowdGaitTable, CrowdGaitTarget, CrowdHandoff, CrowdHiddenByPromotion,
    CrowdPoseHandoff, CrowdPromoted, CrowdPromotion, CrowdPromotionHooks, CrowdPromotionPlayer,
    CrowdPromotionState, PromotionReason, crowd_debug_rows, crowd_promotion_step, demote_entity,
    fade_promoted_poses, promote_agent, promotion_status, publish_crowd_links, select_nearest, tier_color,
};
use regia_framework::foot_probe::sync_foot_grounded;
use regia_framework::ragdoll::{Ragdoll, RagdollMode, RagdollProfile};
use regia_framework::traversal::{
    CharacterTraversal, FlatWater, TraversalKind, TraversalSettings, TraversalWater,
};
use regia_scene::Transform;
use regia_scene::components::Visibility;

const DT: f32 = 1.0 / 30.0;

fn skeleton() -> Skeleton {
    demo_humanoid(&DemoRig::default()).expect("rig")
}

fn crowd(lods: Vec<CrowdLod>) -> CrowdAnimator {
    let sk = skeleton();
    let clips = demo_locomotion(&sk, &DemoGait::standard());
    let archetype = CrowdArchetype::new("plain", Arc::new(sk), clips).expect("archetype");
    let mut crowd = CrowdAnimator::new(CrowdSettings {
        fixed_step: DT,
        lods,
        chunk: 0,
        ..CrowdSettings::default()
    });
    crowd.add_archetype(archetype);
    crowd
}

fn exact() -> Vec<CrowdLod> {
    vec![CrowdLod {
        distance: f32::INFINITY,
        interval: 1,
        phase_buckets: 0,
    }]
}

fn world_with(crowd: CrowdAnimator, settings: CrowdPromotion) -> World {
    let mut world = World::new();
    world.insert_resource(CrowdAnimation(crowd));
    world.insert_resource(settings);
    world.init_resource::<CrowdPromotionState>();
    world
}

/// One fixed step as `CrowdPromotionPlugin` orders it: walk the unpromoted agents, step the crowd,
/// promote and demote, publish the link records.
fn step(world: &mut World, walkers: &[(u32, Vec3)]) {
    {
        let mut crowd = world.resource_mut::<CrowdAnimation>();
        for &(agent, velocity) in walkers {
            let id = CrowdAgentId(agent);
            if crowd.0.is_suspended(id) {
                continue;
            }
            let at = crowd.0.agent_state(id).expect("agent").position;
            crowd.0.set_motion(id, at + velocity * DT, velocity);
        }
        crowd.0.step();
    }
    crowd_promotion_step(world);
    publish_crowd_links(world);
}

fn wrapped(a: f32, b: f32) -> f32 {
    let d = (a - b).rem_euclid(std::f32::consts::TAU);
    d.min(std::f32::consts::TAU - d)
}

fn add_state(world: &mut World, entity: Entity, _handoff: &CrowdHandoff) {
    world.entity_mut(entity).insert(CharacterState::default());
}

/// World positions of a rig's joints from object-space joint matrices and its transform.
fn joint_worlds(transform: &Transform, globals: &[Mat4]) -> Vec<Vec3> {
    globals
        .iter()
        .map(|g| transform.transform_point(g.w_axis.truncate()))
        .collect()
}

#[test]
fn crowd_promote_hands_off_state() {
    let mut c = crowd(exact());
    let velocity = Vec3::new(1.3, 0.0, -0.4);
    c.add_agent(CrowdAgentDesc {
        position: Vec3::new(2.0, 0.0, 3.0),
        velocity,
        phase: 0.3,
        ..CrowdAgentDesc::default()
    })
    .expect("agent");
    let mut world = world_with(
        c,
        CrowdPromotion {
            radius_m: 5.0,
            ..CrowdPromotion::default()
        },
    );
    world.insert_resource(CrowdPromotionHooks {
        on_promote: Some(add_state),
        on_demote: None,
        on_placed: None,
    });
    let link = world
        .spawn((CrowdAgentLink { agent: 0 }, Transform::default()))
        .id();
    let player = world
        .spawn((
            Transform::from_translation(Vec3::new(500.0, 0.0, 0.0)),
            CrowdPromotionPlayer,
        ))
        .id();
    for _ in 0..99 {
        step(&mut world, &[(0, velocity)]);
    }
    assert!(world.get::<CrowdPromoted>(link).is_none(), "nobody near yet");
    // Step 100: the player walks up; the promotion pass runs after this step's crowd step.
    let at = world
        .resource::<CrowdAnimation>()
        .0
        .agent_state(CrowdAgentId(0))
        .expect("agent")
        .position;
    world.get_mut::<Transform>(player).expect("player").translation = at + Vec3::new(1.0, 0.0, 0.0);
    step(&mut world, &[(0, velocity)]);

    let crowd = &world.resource::<CrowdAnimation>().0;
    let id = CrowdAgentId(0);
    let agent = crowd.agent_state(id).expect("agent");
    assert!(
        crowd.is_suspended(id),
        "the crowd instance is suspended the same step"
    );
    let promoted = world
        .get::<CrowdPromoted>(link)
        .copied()
        .expect("promoted on its link entity");
    assert_eq!(promoted.agent, 0);
    assert_eq!(
        PromotionReason::from_code(promoted.reason),
        PromotionReason::Proximity
    );
    let t = *world.get::<Transform>(link).expect("transform");
    // Position and velocity: bit for bit.
    assert_eq!(
        t.translation.to_array().map(f32::to_bits),
        agent.position.to_array().map(f32::to_bits)
    );
    let v = world
        .get::<CharacterState>(link)
        .expect("character state")
        .velocity;
    let crowd_v = crowd.velocity(id).expect("velocity");
    assert_eq!(
        v.to_array().map(f32::to_bits),
        crowd_v.to_array().map(f32::to_bits)
    );
    let handoff = *world.get::<CrowdHandoff>(link).expect("handoff");
    assert_eq!(
        handoff.position.to_array().map(f32::to_bits),
        agent.position.to_array().map(f32::to_bits)
    );
    assert_eq!(handoff.phase.to_bits(), agent.phase.to_bits());
    assert_eq!(usize::from(handoff.gait), agent.gait);
    // Heading.
    let heading_error = wrapped(det_yaw_of(t.rotation), agent.yaw);
    assert!(heading_error <= 1e-5, "heading off by {heading_error} rad");
    // Pose: the rig's joints on the promoted frame against the crowd's.
    let globals = world
        .get::<JointGlobals>(link)
        .expect("joint globals")
        .globals
        .clone();
    let shown = joint_worlds(&t, &globals);
    let mut worst = 0.0f32;
    for (j, p) in shown.iter().enumerate() {
        let truth = crowd.joint_world_position(id, j).expect("joint");
        worst = worst.max(p.distance(truth));
    }
    println!("hand-off: worst joint {worst:.6} m over {} joints", shown.len());
    assert!(!shown.is_empty());
    assert!(worst < 0.01, "pose differs by {worst} m");

    // A full character's animator starts from the crowd pose: its evaluated pose (here the bind
    // pose, far from a walk) is faded to the crowd's on the promoted frame.
    let crowd_pose: Pose = crowd.pose(id).expect("pose").clone();
    let sk = skeleton();
    let clips = demo_locomotion(&sk, &DemoGait::standard());
    let mut animator = Animator::single(clips[0].clone(), true);
    *animator.evaluated_pose_mut() = Pose {
        translations: sk.bind_pose.iter().map(|b| b.translation).collect(),
        rotations: sk.bind_pose.iter().map(|b| b.rotation).collect(),
        scales: sk.bind_pose.iter().map(|b| b.scale).collect(),
    };
    world.entity_mut(link).insert(animator);
    assert!(world.get::<CrowdPoseHandoff>(link).is_some());
    world.run_system_once(fade_promoted_poses).expect("fade");
    let faded = world
        .get::<Animator>(link)
        .expect("animator")
        .evaluated_pose()
        .clone();
    let faded_globals = sk.globals(&faded, None);
    let crowd_globals = sk.globals(&crowd_pose, None);
    let mut worst = 0.0f32;
    for (a, b) in faded_globals.iter().zip(&crowd_globals) {
        worst = worst.max(a.w_axis.truncate().distance(b.w_axis.truncate()));
    }
    println!("animator on the promoted frame: worst joint {worst:.6} m");
    assert!(worst < 0.01, "animator pose differs by {worst} m");
}

#[test]
fn crowd_promote_cap_nearest_first() {
    let mut c = crowd(exact());
    // Ten agents at 1..10 m from the player, added in a scrambled order.
    let distances = [7.0, 2.0, 9.0, 4.0, 1.0, 10.0, 3.0, 6.0, 8.0, 5.0];
    for d in distances {
        c.add_agent(CrowdAgentDesc {
            position: Vec3::new(d, 0.0, 0.0),
            ..CrowdAgentDesc::default()
        })
        .expect("agent");
    }
    let mut world = world_with(
        c,
        CrowdPromotion {
            radius_m: 12.0,
            max_promoted: 3,
            ..CrowdPromotion::default()
        },
    );
    world.spawn((Transform::default(), CrowdPromotionPlayer));
    step(&mut world, &[]);
    let promoted: Vec<u32> = world
        .resource::<CrowdPromotionState>()
        .promoted_agents()
        .collect();
    // Agents 4 (1 m), 1 (2 m), 6 (3 m).
    assert_eq!(promoted, vec![1, 4, 6]);
    let status = promotion_status(&world).expect("status");
    assert_eq!(status.promoted.len(), 3);
    assert_eq!(status.settings.max_promoted, 3);
    // More steps keep the same three: the cap holds, nothing churns.
    for _ in 0..10 {
        step(&mut world, &[]);
    }
    let again: Vec<u32> = world
        .resource::<CrowdPromotionState>()
        .promoted_agents()
        .collect();
    assert_eq!(again, vec![1, 4, 6]);
    assert_eq!(world.resource::<CrowdPromotionState>().counters.promotions, 3);
    // A gameplay promotion past the cap is refused with its code.
    let err = promote_agent(&mut world, 0, PromotionReason::Gameplay).expect_err("cap");
    assert_eq!(err.code(), CODE_CAP_REACHED);
    let err = promote_agent(&mut world, 4, PromotionReason::Agent).expect_err("promoted");
    assert_eq!(err.code(), CODE_ALREADY_PROMOTED);
    let err = promote_agent(&mut world, 99, PromotionReason::Agent).expect_err("unknown");
    assert_eq!(err.code(), CODE_NOT_AGENT);
    // The pure rule: ties by id.
    let tie = select_nearest(
        &[(5, Vec3::X), (2, Vec3::NEG_X), (9, Vec3::Z)],
        &[Vec3::ZERO],
        2.0,
        2,
    );
    assert_eq!(tie.iter().map(|t| t.0).collect::<Vec<_>>(), vec![2, 5]);
}

#[test]
fn crowd_demote_after_timeout() {
    let mut c = crowd(exact());
    c.add_agent(CrowdAgentDesc {
        position: Vec3::new(1.0, 0.0, 0.0),
        ..CrowdAgentDesc::default()
    })
    .expect("agent");
    let settings = CrowdPromotion {
        radius_m: 5.0,
        demote_radius_m: 8.0,
        demote_after_s: 1.0,
        ..CrowdPromotion::default()
    };
    let mut world = world_with(c, settings);
    let rig = world
        .spawn((
            CrowdMember {
                agent: CrowdAgentId(0),
                drive_transform: true,
            },
            Visibility::Visible,
        ))
        .id();
    let player = world.spawn((Transform::default(), CrowdPromotionPlayer)).id();
    step(&mut world, &[]);
    let entity = world
        .resource::<CrowdPromotionState>()
        .entity_of(0)
        .expect("promoted");
    assert_eq!(
        world.get::<Visibility>(rig),
        Some(&Visibility::Hidden),
        "crowd instance hidden"
    );
    assert!(world.get::<CrowdHiddenByPromotion>(rig).is_some());
    // The character walks away from the crowd's spot; the player stays with it for a while.
    let walk = Vec3::new(0.0, 0.0, 1.5);
    for _ in 0..20 {
        let mut t = world.get_mut::<Transform>(entity).expect("character");
        t.translation += walk * DT;
        t.rotation = regia_core::math::det_yaw_quat(0.7);
        step(&mut world, &[]);
    }
    assert!(world.get::<CrowdPromoted>(entity).is_some());
    // The player leaves: 100 m away. The character stands.
    world.get_mut::<Transform>(player).expect("player").translation = Vec3::new(100.0, 0.0, 0.0);
    let last = world.get::<Transform>(entity).expect("character").translation;
    let mut steps = 0;
    while world.get::<CrowdPromoted>(entity).is_some() {
        step(&mut world, &[]);
        steps += 1;
        assert!(steps < 200, "never demoted");
    }
    // T = 1 s at 30 Hz: the demotion comes on the 30th step outside (within one step of
    // float accumulation).
    println!("demoted after {steps} steps");
    assert!((30..=31).contains(&steps), "demoted after {steps} steps");
    let crowd = &world.resource::<CrowdAnimation>().0;
    let agent = crowd.agent_state(CrowdAgentId(0)).expect("agent");
    assert!(!crowd.is_suspended(CrowdAgentId(0)));
    assert_eq!(
        agent.position.to_array().map(f32::to_bits),
        last.to_array().map(f32::to_bits)
    );
    assert!(wrapped(agent.yaw, 0.7) < 1e-4, "yaw {}", agent.yaw);
    assert_eq!(
        world.get::<Visibility>(rig),
        Some(&Visibility::Visible),
        "crowd instance shown again"
    );
    assert!(world.get::<CrowdHiddenByPromotion>(rig).is_none());
    assert!(world.get::<CrowdHandoff>(entity).is_none());
    assert_eq!(world.resource::<CrowdPromotionState>().counters.demotions, 1);
    // The link record goes on from where the character stood.
    step(&mut world, &[]);
    let record = world.get::<Transform>(entity).expect("link").translation;
    assert!(record.distance(last) < 1e-6, "record {record} vs {last}");
    let err = demote_entity(&mut world, entity).expect_err("not promoted");
    assert_eq!(err.code(), CODE_NOT_PROMOTED);
}

#[test]
fn crowd_debug_rows_color_by_tier_and_promotion() {
    let lods = vec![
        CrowdLod {
            distance: 10.0,
            interval: 1,
            phase_buckets: 0,
        },
        CrowdLod {
            distance: f32::INFINITY,
            interval: 4,
            phase_buckets: 16,
        },
    ];
    let mut c = crowd(lods);
    for x in [3.0, 30.0, 1.0] {
        c.add_agent(CrowdAgentDesc {
            position: Vec3::new(x, 0.0, 0.0),
            ..CrowdAgentDesc::default()
        })
        .expect("agent");
    }
    c.set_viewer(Some(Vec3::ZERO));
    let mut world = world_with(
        c,
        CrowdPromotion {
            radius_m: 2.0,
            ..CrowdPromotion::default()
        },
    );
    world.spawn((Transform::default(), CrowdPromotionPlayer));
    step(&mut world, &[]);
    let rows = crowd_debug_rows(&world);
    assert_eq!(rows.len(), 3);
    assert_eq!(
        (rows[0].tier, rows[0].promoted, rows[0].color),
        (0, false, tier_color(0))
    );
    assert_eq!(
        (rows[1].tier, rows[1].promoted, rows[1].color),
        (1, false, tier_color(1))
    );
    assert!(rows[2].promoted);
    assert_eq!(rows[2].color, regia_framework::crowd_promotion::PROMOTED_COLOR);
}

fn add_animator(world: &mut World, entity: Entity, _handoff: &CrowdHandoff) {
    let sk = skeleton();
    let clips = demo_locomotion(&sk, &DemoGait::standard());
    world
        .entity_mut(entity)
        .insert(Animator::single(clips[0].clone(), true));
}

#[test]
fn crowd_gameplay_request_sets_the_gait_table_params_and_respects_the_cap() {
    let mut c = crowd(exact());
    let velocity = Vec3::new(1.3, 0.0, 0.0);
    for x in [50.0, 60.0] {
        c.add_agent(CrowdAgentDesc {
            position: Vec3::new(x, 0.0, 0.0),
            velocity,
            ..CrowdAgentDesc::default()
        })
        .expect("agent");
    }
    let mut world = world_with(
        c,
        CrowdPromotion {
            radius_m: 2.0,
            max_promoted: 1,
            ..CrowdPromotion::default()
        },
    );
    world.insert_resource(CrowdPromotionHooks {
        on_promote: Some(add_animator),
        on_demote: None,
        on_placed: None,
    });
    // Gait g sets Speed = 10 + g and names its state.
    let targets: Vec<CrowdGaitTarget> = (0..4)
        .map(|g| CrowdGaitTarget {
            state: format!("gait{g}"),
            params: vec![("Speed".into(), 10.0 + g as f32)],
        })
        .collect();
    world.insert_resource(CrowdGaitTable {
        archetypes: vec![targets],
    });
    // A player far from both agents: only a request promotes.
    world.spawn((Transform::default(), CrowdPromotionPlayer));
    for _ in 0..10 {
        step(&mut world, &[(0, velocity), (1, velocity)]);
    }
    assert_eq!(
        world.resource::<CrowdPromotionState>().promoted_agents().count(),
        0
    );
    world
        .resource_mut::<CrowdPromotionState>()
        .request(1, PromotionReason::Gameplay);
    world
        .resource_mut::<CrowdPromotionState>()
        .request(0, PromotionReason::Gameplay);
    step(&mut world, &[(0, velocity), (1, velocity)]);
    let state = world.resource::<CrowdPromotionState>();
    // Requests run in order: agent 1 takes the only place, agent 0 is refused by the cap.
    assert_eq!(state.promoted_agents().collect::<Vec<_>>(), vec![1]);
    assert_eq!(state.counters.cap_refusals, 1);
    let entity = state.entity_of(1).expect("entity");
    let promoted = *world.get::<CrowdPromoted>(entity).expect("promoted");
    assert_eq!(
        PromotionReason::from_code(promoted.reason),
        PromotionReason::Gameplay
    );
    let handoff = *world.get::<CrowdHandoff>(entity).expect("handoff");
    let speed = world
        .get::<Animator>(entity)
        .expect("animator")
        .parameters
        .float("Speed");
    assert_eq!(speed, 10.0 + f32::from(handoff.gait), "gait {}", handoff.gait);
    let status = promotion_status(&world).expect("status");
    assert_eq!(status.promoted[0].reason, PromotionReason::Gameplay);
    // A request outside the radius stays promoted until the timer: the player is far, so after
    // demote_after_s it goes back like any other.
    let steps = (CrowdPromotion::default().demote_after_s / DT).ceil() as usize + 2;
    for _ in 0..steps {
        step(&mut world, &[(0, velocity), (1, velocity)]);
    }
    assert!(
        world.get::<CrowdPromoted>(entity).is_none(),
        "demoted after the timer"
    );
}

fn add_full_character(world: &mut World, entity: Entity, _handoff: &CrowdHandoff) {
    world.entity_mut(entity).insert((
        Character,
        CharacterMovement::default(),
        CharacterInput::default(),
        CharacterState::default(),
    ));
}

fn remove_full_character(world: &mut World, entity: Entity) {
    world
        .entity_mut(entity)
        .remove::<(Character, CharacterMovement, CharacterInput, CharacterState)>();
}

#[test]
fn crowd_promote_character_movement_applies_capsule_pivot_without_pop() {
    let mut c = crowd(exact());
    let velocity = Vec3::new(1.3, 0.0, 0.0);
    c.add_agent(CrowdAgentDesc {
        position: Vec3::new(2.0, 0.0, 3.0),
        velocity,
        ..CrowdAgentDesc::default()
    })
    .expect("agent");
    let mut world = world_with(
        c,
        CrowdPromotion {
            radius_m: 5.0,
            ..CrowdPromotion::default()
        },
    );
    world.insert_resource(CrowdPromotionHooks {
        on_promote: Some(add_full_character),
        on_demote: Some(remove_full_character),
        on_placed: None,
    });
    let link = world
        .spawn((CrowdAgentLink { agent: 0 }, Transform::default()))
        .id();
    world.spawn((
        Transform::from_translation(Vec3::new(2.5, 0.0, 3.0)),
        CrowdPromotionPlayer,
    ));
    step(&mut world, &[(0, velocity)]);
    assert!(world.get::<CrowdPromoted>(link).is_some(), "promoted");

    let movement = CharacterMovement::default();
    let expected_pivot_y = movement.radius + movement.half_height;
    let handoff = *world.get::<CrowdHandoff>(link).expect("handoff");
    assert!(
        (handoff.pivot - Vec3::new(0.0, expected_pivot_y, 0.0)).length() < 1e-6,
        "handoff.pivot should record capsule pivot (0, {expected_pivot_y}, 0), got {}",
        handoff.pivot
    );
    let agent_pos = world
        .resource::<CrowdAnimation>()
        .0
        .agent_state(CrowdAgentId(0))
        .expect("agent")
        .position;
    // The capsule lives on the body; the replicated link stays at the agent's feet.
    let body = world
        .get::<CrowdCharacterBody>(link)
        .expect("character body")
        .body;
    assert_eq!(world.get::<CrowdBodyOf>(body).map(|b| b.link), Some(link));
    assert_eq!(world.resource::<CrowdPromotionState>().body_of(0), Some(body));
    assert!(
        world.get::<CharacterMovement>(link).is_none(),
        "the capsule moved off the link"
    );
    assert!(
        world.get::<CharacterMovement>(body).is_some(),
        "the capsule is on the body"
    );
    let link_at = world.get::<Transform>(link).expect("link").translation;
    assert_eq!(link_at, agent_pos, "the link stays at the agent's feet");
    let before = *world.get::<Transform>(body).expect("transform");
    assert!(
        (before.translation.y - (agent_pos.y + expected_pivot_y)).abs() < 1e-6,
        "capsule centre should sit at ground + radius + half_height ({}), got {}",
        agent_pos.y + expected_pivot_y,
        before.translation.y
    );
    assert_eq!(before.translation.x.to_bits(), agent_pos.x.to_bits());
    assert_eq!(before.translation.z.to_bits(), agent_pos.z.to_bits());

    let input = CharacterInput {
        move_dir: Vec3::X,
        ..CharacterInput::default()
    };
    let result = step_character(&mut world, &FlatPlaneQuery, body, &input, DT);
    let after = *world.get::<Transform>(body).expect("transform");
    assert!(
        (after.translation.y - before.translation.y).abs() < 1e-6,
        "first character step popped vertically from {} to {} (result {:?})",
        before.translation.y,
        after.translation.y,
        result.position
    );
    assert!(
        (after.translation.y - expected_pivot_y).abs() < 1e-6,
        "expected capsule centre at {expected_pivot_y}, got {}",
        after.translation.y
    );
    // The link record follows the body at the feet.
    publish_crowd_links(&mut world);
    let link_after = world.get::<Transform>(link).expect("link").translation;
    assert!(
        (link_after - (after.translation - handoff.pivot)).length() < 1e-6,
        "the link follows the body at the feet: link {link_after}, body {}",
        after.translation
    );
}

/// Where a feet-origin mesh sits relative to the promoted entity's `Transform`.
#[derive(Component, Clone, Copy, Debug)]
struct MeshMount(Vec3);

/// Adds the character and mounts a feet-origin mesh at `-handoff.pivot`, reading the pivot from
/// both the hook argument and the stored `CrowdHandoff`.
fn add_character_and_feet_mesh(world: &mut World, entity: Entity, handoff: &CrowdHandoff) {
    let stored = world.get::<CrowdHandoff>(entity).map_or(Vec3::ZERO, |h| h.pivot);
    assert_eq!(stored, handoff.pivot, "hook argument and stored hand-off agree");
    add_full_character(world, entity, handoff);
    world.entity_mut(entity).insert(MeshMount(-handoff.pivot));
}

#[test]
fn crowd_promote_feet_mesh_mounted_by_on_promote_stands_on_the_ground() {
    let mut c = crowd(exact());
    let velocity = Vec3::new(1.3, 0.0, 0.0);
    c.add_agent(CrowdAgentDesc {
        position: Vec3::new(2.0, 0.0, 3.0),
        velocity,
        ..CrowdAgentDesc::default()
    })
    .expect("agent");
    let mut world = world_with(
        c,
        CrowdPromotion {
            radius_m: 5.0,
            ..CrowdPromotion::default()
        },
    );
    world.insert_resource(CrowdPromotionHooks {
        on_promote: Some(add_character_and_feet_mesh),
        on_demote: Some(remove_full_character),
        ..CrowdPromotionHooks::default()
    });
    let link = world
        .spawn((CrowdAgentLink { agent: 0 }, Transform::default()))
        .id();
    world.spawn((
        Transform::from_translation(Vec3::new(2.5, 0.0, 3.0)),
        CrowdPromotionPlayer,
    ));
    step(&mut world, &[(0, velocity)]);
    assert!(world.get::<CrowdPromoted>(link).is_some(), "promoted");
    let feet = world
        .resource::<CrowdAnimation>()
        .0
        .agent_state(CrowdAgentId(0))
        .expect("agent")
        .position;
    let link_at = world.get::<Transform>(link).expect("transform").translation;
    let mount = world.get::<MeshMount>(link).expect("mesh mount").0;
    let mesh_at = link_at + mount;
    assert!(
        (mesh_at - feet).length() < 1e-5,
        "the feet-origin mesh stands at {mesh_at}, the agent's feet are at {feet} (link {link_at}, mount {mount})"
    );
}

/// What `on_placed` observed: the hook argument's pivot, the stored `CrowdHandoff` pivot, the
/// body and its `Transform` at that moment.
#[derive(Resource, Clone, Copy, Debug, Default)]
struct Placed {
    argument: Option<Vec3>,
    stored: Option<Vec3>,
    body: Option<Entity>,
    body_at: Option<Vec3>,
    link_at: Option<Vec3>,
}

fn add_root_motion_character(world: &mut World, entity: Entity, handoff: &CrowdHandoff) {
    add_full_character(world, entity, handoff);
    world.entity_mut(entity).insert(RootMotionDriven::default());
}

fn record_placed(world: &mut World, entity: Entity, handoff: &CrowdHandoff) {
    let stored = world.get::<CrowdHandoff>(entity).map(|h| h.pivot);
    let body = world.get::<CrowdCharacterBody>(entity).map(|b| b.body);
    let body_at = body
        .and_then(|b| world.get::<Transform>(b))
        .map(|t| t.translation);
    let link_at = world.get::<Transform>(entity).map(|t| t.translation);
    world.insert_resource(Placed {
        argument: Some(handoff.pivot),
        stored,
        body,
        body_at,
        link_at,
    });
}

fn promoted_character_world(on_promote: fn(&mut World, Entity, &CrowdHandoff)) -> (World, Entity, Vec3) {
    let mut c = crowd(exact());
    let at = Vec3::new(2.0, 0.0, 3.0);
    c.add_agent(CrowdAgentDesc {
        position: at,
        velocity: Vec3::new(1.3, 0.0, 0.0),
        ..CrowdAgentDesc::default()
    })
    .expect("agent");
    let mut world = world_with(c, CrowdPromotion::default());
    world.insert_resource(CrowdPromotionHooks {
        on_promote: Some(on_promote),
        on_placed: Some(record_placed),
        on_demote: Some(remove_full_character),
    });
    let link = world
        .spawn((CrowdAgentLink { agent: 0 }, Transform::default()))
        .id();
    promote_agent(&mut world, 0, PromotionReason::Gameplay).expect("promote");
    (world, link, at)
}

#[test]
fn crowd_promote_on_placed_sees_capsule_pivot() {
    let (world, link, at) = promoted_character_world(add_root_motion_character);
    let movement = CharacterMovement::default();
    let pivot = Vec3::new(0.0, movement.radius + movement.half_height, 0.0);
    let placed = *world.resource::<Placed>();
    assert_eq!(
        placed.argument,
        Some(pivot),
        "on_placed's hand-off argument carries the pivot"
    );
    assert_eq!(
        placed.stored,
        Some(pivot),
        "the stored CrowdHandoff carries the pivot in on_placed"
    );
    let body = placed.body.expect("on_placed sees the character body");
    assert_eq!(
        placed.body_at,
        Some(at + pivot),
        "the body is at the capsule centre"
    );
    assert_eq!(placed.link_at, Some(at), "the link is at the feet");
    assert_eq!(world.get::<CrowdHandoff>(link).map(|h| h.pivot), Some(pivot));
    // The root-motion rig stays on the link, which keeps the Animator and the mesh.
    assert_eq!(
        world.get::<RootMotionDriven>(body).and_then(|d| d.rig),
        Some(link),
        "a RootMotionDriven with rig None points at the link after the move"
    );
    assert!(world.get::<RootMotionDriven>(link).is_none());
    assert!(world.get::<Character>(body).is_some());
    assert!(world.get::<CharacterInput>(body).is_some());
    let row = promotion_status(&world).expect("status").promoted[0];
    assert_eq!(row.entity, link);
    assert_eq!(row.body, Some(body));
}

/// A hook that places the capsule itself by moving the link's `Transform`.
fn add_character_at_hook_height(world: &mut World, entity: Entity, handoff: &CrowdHandoff) {
    add_full_character(world, entity, handoff);
    if let Some(mut t) = world.get_mut::<Transform>(entity) {
        t.translation = handoff.position + Vec3::new(0.0, 0.9, 0.0);
    }
}

#[test]
fn crowd_promote_hook_placed_capsule_moves_to_the_body() {
    let (world, link, at) = promoted_character_world(add_character_at_hook_height);
    let placed = *world.resource::<Placed>();
    assert_eq!(placed.argument, Some(Vec3::new(0.0, 0.9, 0.0)));
    assert_eq!(placed.body_at, Some(at + Vec3::new(0.0, 0.9, 0.0)));
    assert_eq!(world.get::<Transform>(link).map(|t| t.translation), Some(at));
}

#[test]
fn crowd_demote_by_body_entity_and_lost_body_demotes() {
    // Demoting by the body entity demotes its link.
    let (mut world, link, at) = promoted_character_world(add_full_character);
    let body = world.resource::<Placed>().body.expect("body");
    assert_eq!(demote_entity(&mut world, body), Ok(0));
    assert!(world.get::<CrowdPromoted>(link).is_none());
    assert!(world.get_entity(body).is_err());
    let resumed = world
        .resource::<CrowdAnimation>()
        .0
        .agent_state(CrowdAgentId(0))
        .expect("agent")
        .position;
    assert_eq!(resumed, at);

    // A body the game despawns demotes the agent at its last feet position.
    let (mut world, link, at) = promoted_character_world(add_full_character);
    let body = world.resource::<Placed>().body.expect("body");
    world.get_mut::<Transform>(body).expect("body").translation += Vec3::new(0.5, 0.0, 0.0);
    let player = world
        .spawn((Transform::from_translation(at), CrowdPromotionPlayer))
        .id();
    step(&mut world, &[]);
    assert!(
        world.get::<CrowdPromoted>(link).is_some(),
        "still promoted beside the player"
    );
    let feet = world.get::<Transform>(link).expect("link").translation;
    assert_eq!(feet, at + Vec3::new(0.5, 0.0, 0.0), "the link followed the body");
    // Far from the player, so the proximity pass does not promote it again on the same step
    // (the demotion timer alone would need demote_after_s).
    world.get_mut::<Transform>(player).expect("player").translation = Vec3::new(500.0, 0.0, 0.0);
    world.despawn(body);
    step(&mut world, &[]);
    assert!(
        world.get::<CrowdPromoted>(link).is_none(),
        "a lost body demotes its link"
    );
    assert!(world.get::<CrowdCharacterBody>(link).is_none());
    let resumed = world
        .resource::<CrowdAnimation>()
        .0
        .agent_state(CrowdAgentId(0))
        .expect("agent")
        .position;
    assert!(
        (resumed - feet).length() < 0.1,
        "the agent resumes where the body was last seen: {resumed} vs {feet}"
    );
    assert!(resumed.y.abs() < 1e-5, "on the ground: {resumed}");
}

fn lower_transform_on_demote(world: &mut World, entity: Entity) {
    if let Some(mut t) = world.get_mut::<Transform>(entity) {
        t.translation = Vec3::new(7.0, 0.0, -3.0);
    }
}

#[test]
fn crowd_demote_subtracts_pivot_and_samples_after_on_demote() {
    // Part A: demoting a CharacterMovement entity restores feet-level y = 0 on the crowd agent
    // and on the link Transform without requiring on_demote to adjust Transform.
    let mut c = crowd(exact());
    let velocity = Vec3::new(1.3, 0.0, 0.0);
    c.add_agent(CrowdAgentDesc {
        position: Vec3::new(2.0, 0.0, 3.0),
        velocity,
        ..CrowdAgentDesc::default()
    })
    .expect("agent");
    let mut world = world_with(
        c,
        CrowdPromotion {
            radius_m: 5.0,
            ..CrowdPromotion::default()
        },
    );
    world.insert_resource(CrowdPromotionHooks {
        on_promote: Some(add_full_character),
        on_demote: Some(remove_full_character),
        on_placed: None,
    });
    let link = world
        .spawn((CrowdAgentLink { agent: 0 }, Transform::default()))
        .id();
    world.spawn((
        Transform::from_translation(Vec3::new(2.5, 0.0, 3.0)),
        CrowdPromotionPlayer,
    ));
    step(&mut world, &[(0, velocity)]);
    let input = CharacterInput {
        move_dir: Vec3::X,
        ..CharacterInput::default()
    };
    let body = world
        .get::<CrowdCharacterBody>(link)
        .expect("character body")
        .body;
    for _ in 0..5 {
        step_character(&mut world, &FlatPlaneQuery, body, &input, DT);
    }
    let stepped = world.get::<Transform>(body).expect("transform").translation;
    assert!(
        stepped.y > 1.0,
        "capsule centre should be at ~1.2 m, got {stepped}"
    );

    demote_entity(&mut world, link).expect("demote");
    let resumed = world
        .resource::<CrowdAnimation>()
        .0
        .agent_state(CrowdAgentId(0))
        .expect("agent")
        .position;
    assert!(
        resumed.y.abs() < 1e-5,
        "demoted crowd agent should return to ground y = 0, got {resumed}"
    );
    assert!(
        (resumed.x - stepped.x).abs() < 1e-5 && (resumed.z - stepped.z).abs() < 1e-5,
        "horizontal position mismatch: resumed {resumed} vs stepped {stepped}"
    );
    let link_after = world.get::<Transform>(link).expect("link").translation;
    assert!(
        link_after.y.abs() < 1e-5,
        "link Transform should return to ground y = 0 on demote, got {link_after}"
    );
    assert_eq!(
        link_after, resumed,
        "the link and the crowd agent agree after the demotion"
    );
    assert!(world.get_entity(body).is_err(), "the body is despawned on demote");
    assert!(world.get::<CrowdCharacterBody>(link).is_none());

    // Part B: an on_demote hook that explicitly adjusts Transform is respected (Transform is
    // sampled after on_demote, not before).
    let mut c2 = crowd(exact());
    c2.add_agent(CrowdAgentDesc {
        position: Vec3::new(1.0, 0.0, 2.0),
        ..CrowdAgentDesc::default()
    })
    .expect("agent");
    let mut world2 = world_with(c2, CrowdPromotion::default());
    world2.insert_resource(CrowdPromotionHooks {
        on_promote: None,
        on_demote: Some(lower_transform_on_demote),
        on_placed: None,
    });
    let entity2 = promote_agent(&mut world2, 0, PromotionReason::Agent).expect("promote");
    world2
        .get_mut::<Transform>(entity2)
        .expect("transform")
        .translation = Vec3::new(7.0, 1.5, -3.0);
    demote_entity(&mut world2, entity2).expect("demote");
    let resumed2 = world2
        .resource::<CrowdAnimation>()
        .0
        .agent_state(CrowdAgentId(0))
        .expect("agent")
        .position;
    assert_eq!(
        resumed2,
        Vec3::new(7.0, 0.0, -3.0),
        "demote must sample Transform after on_demote runs"
    );
}

#[test]
fn crowd_promote_grounded_agent_does_not_fire_landing_on_first_step() {
    let mut c = crowd(exact());
    let velocity = Vec3::new(1.3, 0.0, 0.0);
    c.add_agent(CrowdAgentDesc {
        position: Vec3::new(2.0, 0.0, 0.0),
        velocity,
        ..CrowdAgentDesc::default()
    })
    .expect("agent");
    let mut world = world_with(
        c,
        CrowdPromotion {
            radius_m: 5.0,
            ..CrowdPromotion::default()
        },
    );
    world.insert_resource(CrowdPromotionHooks {
        on_promote: Some(add_full_character),
        on_demote: Some(remove_full_character),
        on_placed: None,
    });
    let link = world
        .spawn((CrowdAgentLink { agent: 0 }, Transform::default()))
        .id();
    world.spawn((
        Transform::from_translation(Vec3::new(2.5, 0.0, 0.0)),
        CrowdPromotionPlayer,
    ));
    step(&mut world, &[(0, velocity)]);
    let body = world
        .get::<CrowdCharacterBody>(link)
        .expect("character body")
        .body;

    let state_before = world.get::<CharacterState>(body).expect("state").clone();
    assert!(
        state_before.grounded,
        "a grounded walking crowd agent must hand off grounded = true"
    );
    assert_eq!(state_before.mode, MovementMode::Walking);
    assert!(!state_before.landed_this_frame);

    let movement = CharacterMovement::default();
    let input = CharacterInput {
        move_dir: Vec3::X,
        ..CharacterInput::default()
    };
    step_character(&mut world, &FlatPlaneQuery, body, &input, DT);

    let state_after = world.get::<CharacterState>(body).expect("state").clone();
    assert!(state_after.grounded, "character stays grounded on flat ground");
    assert!(
        !state_after.landed_this_frame,
        "first character step after promoting a grounded walk must not fire landed_this_frame"
    );
    assert_eq!(state_after.mode, MovementMode::Walking);
    assert_eq!(state_after.velocity.y, 0.0);
    let expected_vx = velocity.x + movement.acceleration * DT;
    assert!(
        (state_after.velocity.x - expected_vx).abs() < 1e-4,
        "expected ground acceleration to {expected_vx}, got {} (air control would be {})",
        state_after.velocity.x,
        velocity.x + movement.acceleration * movement.air_control * DT
    );
}

#[test]
fn crowd_explicit_demote_stays_demoted_until_leaving_radius() {
    let mut c = crowd(exact());
    c.add_agent(CrowdAgentDesc {
        position: Vec3::new(1.0, 0.0, 0.0),
        ..CrowdAgentDesc::default()
    })
    .expect("agent");
    let mut world = world_with(
        c,
        CrowdPromotion {
            radius_m: 5.0,
            demote_radius_m: 8.0,
            demote_after_s: 3.0,
            ..CrowdPromotion::default()
        },
    );
    let player = world.spawn((Transform::default(), CrowdPromotionPlayer)).id();
    step(&mut world, &[]);
    let entity = world
        .resource::<CrowdPromotionState>()
        .entity_of(0)
        .expect("promoted");
    assert_eq!(world.resource::<CrowdPromotionState>().counters.promotions, 1);

    // Explicit demote while the player is still inside radius_m must not be undone on the next
    // fixed steps.
    demote_entity(&mut world, entity).expect("demote");
    for _ in 0..5 {
        step(&mut world, &[]);
        assert!(
            world.get::<CrowdPromoted>(entity).is_none(),
            "explicitly demoted agent was re-promoted while player remained in radius"
        );
        assert!(!world.resource::<CrowdAnimation>().0.is_suspended(CrowdAgentId(0)));
        assert_eq!(world.resource::<CrowdPromotionState>().counters.promotions, 1);
    }

    // Once the player leaves radius_m and returns, proximity promotion resumes.
    world.get_mut::<Transform>(player).expect("player").translation = Vec3::new(10.0, 0.0, 0.0);
    step(&mut world, &[]);
    assert!(world.get::<CrowdPromoted>(entity).is_none());

    world.get_mut::<Transform>(player).expect("player").translation = Vec3::ZERO;
    step(&mut world, &[]);
    assert!(
        world.get::<CrowdPromoted>(entity).is_some(),
        "agent should promote again after leaving and re-entering radius_m"
    );
    assert_eq!(world.resource::<CrowdPromotionState>().counters.promotions, 2);

    // Queued request_demotion also stays demoted while the player stays inside radius_m.
    world
        .resource_mut::<CrowdPromotionState>()
        .request_demotion(entity);
    for _ in 0..5 {
        step(&mut world, &[]);
        assert!(
            world.get::<CrowdPromoted>(entity).is_none(),
            "request_demotion was undone on the same or next fixed step"
        );
        assert_eq!(world.resource::<CrowdPromotionState>().counters.promotions, 2);
    }

    // Explicit promote overrides the hold even while still inside radius_m.
    let re = promote_agent(&mut world, 0, PromotionReason::Agent).expect("explicit promote");
    assert_eq!(re, entity);
    assert!(world.get::<CrowdPromoted>(entity).is_some());
}

#[test]
fn crowd_zero_or_negative_demote_after_s_holds_near_player_and_demotes_when_far() {
    for demote_after_s in [0.0_f32, -1.0_f32] {
        let mut c = crowd(exact());
        c.add_agent(CrowdAgentDesc {
            position: Vec3::new(1.0, 0.0, 0.0),
            ..CrowdAgentDesc::default()
        })
        .expect("agent");
        let mut world = world_with(
            c,
            CrowdPromotion {
                radius_m: 5.0,
                demote_radius_m: 8.0,
                demote_after_s,
                ..CrowdPromotion::default()
            },
        );
        let player = world.spawn((Transform::default(), CrowdPromotionPlayer)).id();
        step(&mut world, &[]);
        let entity = world
            .resource::<CrowdPromotionState>()
            .entity_of(0)
            .expect("promoted");
        let initial_step = world.get::<CrowdPromoted>(entity).expect("promoted").at_step;

        // While beside the player, demote_after_s <= 0 must not demote or churn.
        for i in 0..10 {
            step(&mut world, &[]);
            let promoted = world
                .get::<CrowdPromoted>(entity)
                .unwrap_or_else(|| panic!("demoted while near player at step {i} (T={demote_after_s})"));
            assert_eq!(
                promoted.at_step, initial_step,
                "re-promoted while near player at step {i} (T={demote_after_s})"
            );
            let counters = world.resource::<CrowdPromotionState>().counters;
            assert_eq!(counters.promotions, 1, "T={demote_after_s}");
            assert_eq!(counters.demotions, 0, "T={demote_after_s}");
        }

        // The moment the player leaves demote_radius_m, it demotes immediately.
        world.get_mut::<Transform>(player).expect("player").translation = Vec3::new(100.0, 0.0, 0.0);
        step(&mut world, &[]);
        assert!(
            world.get::<CrowdPromoted>(entity).is_none(),
            "should demote immediately once outside demote_radius_m (T={demote_after_s})"
        );
        assert_eq!(
            world.resource::<CrowdPromotionState>().counters.demotions,
            1,
            "T={demote_after_s}"
        );
    }
}

#[test]
fn crowd_demote_removes_inserted_rig_pose_and_restores_existing() {
    let mut c = crowd(exact());
    for x in [1.0, 2.0] {
        c.add_agent(CrowdAgentDesc {
            position: Vec3::new(x, 0.0, 0.0),
            ..CrowdAgentDesc::default()
        })
        .expect("agent");
    }
    c.step();
    let mut world = world_with(c, CrowdPromotion::default());

    let sentinel_globals = vec![Mat4::from_translation(Vec3::new(9.0, 8.0, 7.0))];
    let sentinel_palette = vec![Mat4::from_translation(Vec3::new(1.0, 2.0, 3.0))];

    let link_plain = world
        .spawn((CrowdAgentLink { agent: 0 }, Transform::default()))
        .id();
    let link_existing = world
        .spawn((
            CrowdAgentLink { agent: 1 },
            Transform::default(),
            JointGlobals {
                globals: sentinel_globals.clone(),
            },
            SkinPalette {
                matrices: sentinel_palette.clone(),
            },
        ))
        .id();

    promote_agent(&mut world, 0, PromotionReason::Agent).expect("promote 0");
    promote_agent(&mut world, 1, PromotionReason::Agent).expect("promote 1");
    assert!(world.get::<JointGlobals>(link_plain).is_some());
    assert!(world.get::<SkinPalette>(link_plain).is_some());
    assert_ne!(
        world.get::<JointGlobals>(link_existing).expect("globals").globals,
        sentinel_globals
    );
    assert_ne!(
        world.get::<SkinPalette>(link_existing).expect("palette").matrices,
        sentinel_palette
    );

    demote_entity(&mut world, link_plain).expect("demote 0");
    demote_entity(&mut world, link_existing).expect("demote 1");

    assert!(
        world.get::<JointGlobals>(link_plain).is_none(),
        "JointGlobals inserted by promotion must be removed on demote"
    );
    assert!(
        world.get::<SkinPalette>(link_plain).is_none(),
        "SkinPalette inserted by promotion must be removed on demote"
    );
    assert_eq!(
        world
            .get::<JointGlobals>(link_existing)
            .expect("existing JointGlobals must be restored")
            .globals,
        sentinel_globals
    );
    assert_eq!(
        world
            .get::<SkinPalette>(link_existing)
            .expect("existing SkinPalette must be restored")
            .matrices,
        sentinel_palette
    );
}

fn body_of(world: &World, link: Entity) -> Entity {
    world
        .get::<CrowdCharacterBody>(link)
        .expect("character body")
        .body
}

fn translation(world: &World, entity: Entity) -> Vec3 {
    world.get::<Transform>(entity).expect("transform").translation
}

/// The character plus a kinematic ragdoll on the rig (the link, which keeps the skinned mesh).
fn add_character_and_ragdoll(world: &mut World, entity: Entity, handoff: &CrowdHandoff) {
    add_full_character(world, entity, handoff);
    world
        .entity_mut(entity)
        .insert(Ragdoll::new(RagdollProfile::default()));
}

#[test]
fn crowd_promote_limp_ragdoll_on_the_link_leaves_the_capsule_waiting() {
    let (mut world, link, _) = promoted_character_world(add_character_and_ragdoll);
    let body = body_of(&world, link);
    assert!(
        world.get::<Ragdoll>(link).is_some(),
        "the ragdoll stays on the rig"
    );
    let input = CharacterInput {
        move_dir: Vec3::X,
        ..CharacterInput::default()
    };
    let start = translation(&world, body);
    for _ in 0..10 {
        step_character(&mut world, &FlatPlaneQuery, body, &input, DT);
    }
    let walked = translation(&world, body);
    assert!(
        walked.x - start.x > 0.05,
        "a kinematic ragdoll lets the capsule walk ({start} -> {walked})"
    );
    world.get_mut::<Ragdoll>(link).expect("ragdoll").mode = RagdollMode::Limp;
    for _ in 0..10 {
        step_character(&mut world, &FlatPlaneQuery, body, &input, DT);
    }
    assert_eq!(
        translation(&world, body),
        walked,
        "a limp ragdoll on the link holds the body's capsule"
    );
    assert_eq!(
        world.get::<CharacterState>(body).expect("state").velocity,
        Vec3::ZERO,
        "the waiting capsule keeps no velocity"
    );
    world.get_mut::<Ragdoll>(link).expect("ragdoll").mode = RagdollMode::Active;
    for _ in 0..5 {
        step_character(&mut world, &FlatPlaneQuery, body, &input, DT);
    }
    assert_eq!(
        translation(&world, body),
        walked,
        "an active ragdoll on the link holds the body's capsule"
    );
}

#[test]
fn crowd_promote_link_moved_by_the_rig_carries_the_body() {
    // A ragdoll get-up with `recover_snap` moves the rig origin (the link) to where the fallen
    // root lies. The capsule follows it; the link is not pulled back to the old capsule.
    let (mut world, link, at) = promoted_character_world(add_character_and_ragdoll);
    let body = body_of(&world, link);
    let movement = CharacterMovement::default();
    let pivot = Vec3::new(0.0, movement.radius + movement.half_height, 0.0);
    step(&mut world, &[]);
    assert_eq!(translation(&world, link), at, "the link stays at the feet");
    let fallen = at + Vec3::new(0.8, 0.0, -0.4);
    let yaw = det_yaw_quat(1.1);
    {
        let mut t = world.get_mut::<Transform>(link).expect("link");
        t.translation = fallen;
        t.rotation = yaw;
    }
    step(&mut world, &[]);
    assert_eq!(translation(&world, link), fallen, "the snapped rig origin stays");
    let b = *world.get::<Transform>(body).expect("body");
    assert!(
        (b.translation - (fallen + pivot)).length() < 1e-5,
        "the capsule follows the snapped link: {} (want {})",
        b.translation,
        fallen + pivot
    );
    assert_eq!(b.rotation, yaw, "the capsule takes the snapped heading");
    // From here the capsule leads again.
    world.get_mut::<Transform>(body).expect("body").translation += Vec3::new(0.25, 0.0, 0.0);
    step(&mut world, &[]);
    assert!(
        (translation(&world, link) - (fallen + Vec3::new(0.25, 0.0, 0.0))).length() < 1e-5,
        "the link follows the capsule after the snap"
    );
}

/// The character plus traversal settings, both added on the link by `on_promote`.
fn add_swimming_character(world: &mut World, entity: Entity, handoff: &CrowdHandoff) {
    add_full_character(world, entity, handoff);
    world.entity_mut(entity).insert(TraversalSettings::default());
}

#[test]
fn crowd_promote_traversal_settings_added_in_on_promote_take_effect() {
    let (mut world, link, _) = promoted_character_world(add_swimming_character);
    let body = body_of(&world, link);
    assert!(
        world.get::<TraversalSettings>(body).is_some(),
        "the traversal settings move to the body"
    );
    assert!(world.get::<CharacterTraversal>(body).is_some());
    assert!(world.get::<TraversalSettings>(link).is_none());
    assert!(world.get::<CharacterTraversal>(link).is_none());
    // Water up to y = 3: the capsule (centre 1.2 above the feet) is chest-deep.
    world.insert_resource(TraversalWater(Box::new(FlatWater {
        height: 3.0,
        min: [-60.0, -60.0],
        max: [60.0, 60.0],
    })));
    for _ in 0..5 {
        step_character(&mut world, &FlatPlaneQuery, body, &CharacterInput::default(), DT);
    }
    assert_eq!(
        world.get::<CharacterTraversal>(body).map(|t| t.kind),
        Some(TraversalKind::Swim),
        "the promoted character swims"
    );
}

/// The character plus foot placement on the rig (the link).
fn add_character_and_feet(world: &mut World, entity: Entity, handoff: &CrowdHandoff) {
    add_full_character(world, entity, handoff);
    world.entity_mut(entity).insert(FootPlacement::default());
}

fn placement(world: &World, link: Entity) -> (Option<Entity>, Option<bool>) {
    let p = world.get::<FootPlacement>(link).expect("placement");
    (p.character, p.grounded)
}

#[test]
fn crowd_promote_foot_placement_reads_the_body_state() {
    let (mut world, link, _) = promoted_character_world(add_character_and_feet);
    let body = body_of(&world, link);
    world.get_mut::<CharacterState>(body).expect("state").grounded = false;
    world.run_system_once(sync_foot_grounded).expect("sync");
    assert_eq!(
        placement(&world, link),
        (Some(body), Some(false)),
        "the link's placement probes past and reads the body's capsule"
    );
    world.get_mut::<CharacterState>(body).expect("state").grounded = true;
    world.run_system_once(sync_foot_grounded).expect("sync");
    assert_eq!(placement(&world, link), (Some(body), Some(true)));
    // A placement added after the promotion (in `on_placed` or later) resolves the body too.
    world.entity_mut(link).insert(FootPlacement::default());
    world.get_mut::<CharacterState>(body).expect("state").grounded = false;
    world.run_system_once(sync_foot_grounded).expect("sync");
    assert_eq!(placement(&world, link), (Some(body), Some(false)));
    demote_entity(&mut world, link).expect("demote");
    assert_eq!(
        placement(&world, link).0,
        None,
        "the demoted link's placement no longer names the despawned body"
    );
}
