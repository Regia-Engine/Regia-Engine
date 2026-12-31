// SPDX-License-Identifier: MPL-2.0
//! ECS surface tests for contact-lead drawn pose blending (`NetContactLead`, `NetDrawnViewTick`,
//! `drawn_view_tick`, `ecs_contact_lead_report`, `LagCompensation::validate_claim_with_lead`;
//! ADR-17379).

#![cfg(feature = "ecs")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use glam::{Quat, Vec3};
use regia_ecs::prelude::World;
use regia_net::interp::{
    NetContactLead, NetDrawnViewTick, NetInterpolation, contact_lag_offset_m, drawn_view_tick,
    ecs_contact_lead_report, install_interpolation,
};
use regia_net::lagcomp::{
    ClaimInvalid, ClaimVerdict, HitClaim, HitFilter, HitShape, HitShapeKind, HitShapes, LagCompensation,
    PoseSource, install_lag_compensation, lagcomp_record,
};
use regia_net::model::{NetMode, NetPlayer, NetPlayerId, PeerId};
use regia_net::predict_driver::max_correction_step_for;
use regia_net::runtime::{NetEntities, NetNode, ensure_resources, server_add_peer};
use regia_net::testing::LoopbackHub;
use regia_net::{
    ContactLeadConfig, NetId, NetTick, NetViewTick, Replicated, contact_approach_weight, net_interpolate,
};
use regia_scene::transform::Transform;

const TICK_HZ: f64 = 60.0;
const STEP_MS: f64 = 1000.0 / TICK_HZ;

fn setup(_: &mut World) {}

fn transform_bit_eq(a: Transform, b: Transform) -> bool {
    a.translation.x.to_bits() == b.translation.x.to_bits()
        && a.translation.y.to_bits() == b.translation.y.to_bits()
        && a.translation.z.to_bits() == b.translation.z.to_bits()
        && a.rotation.x.to_bits() == b.rotation.x.to_bits()
        && a.rotation.y.to_bits() == b.rotation.y.to_bits()
        && a.rotation.z.to_bits() == b.rotation.z.to_bits()
        && a.rotation.w.to_bits() == b.rotation.w.to_bits()
        && a.scale.x.to_bits() == b.scale.x.to_bits()
        && a.scale.y.to_bits() == b.scale.y.to_bits()
        && a.scale.z.to_bits() == b.scale.z.to_bits()
}

#[test]
fn ecs_contact_lead_eliminates_overlap_blends_out_smoothly_and_leaves_bystanders_bit_identical() {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 4, setup);
    let client_led = hub.add_client();
    let client_ctrl = hub.add_client();
    install_interpolation(&mut hub.clients[client_led].world, TICK_HZ, 1.0);
    install_interpolation(&mut hub.clients[client_ctrl].world, TICK_HZ, 1.0);

    let remote_srv = hub
        .server
        .world
        .spawn((
            Replicated::default(),
            Transform::from_translation(Vec3::new(0.0, 0.0, 10.0)),
        ))
        .id();
    let bystander_srv = hub
        .server
        .world
        .spawn((
            Replicated::default(),
            Transform::from_translation(Vec3::new(60.0, 0.0, 0.0)),
        ))
        .id();

    let cap_m =
        max_correction_step_for(ContactLeadConfig::default().max_correction_speed_mps, STEP_MS).expect("cap");

    // Warm up and move remote at 18 m/s (+0.3 m/tick) as if shoved by the local vehicle.
    let mut remote_id = None;
    let mut bystander_id = None;
    let mut worst_ctrl_gap = 0.0_f32;
    let mut worst_led_gap = 0.0_f32;
    let lead_ahead_ticks = 8u32;

    for step in 1..=140u32 {
        let now = f64::from(step) * STEP_MS;
        let remote_z = 10.0 + f32::from(step as u16) * 0.3;
        let bystander_z = f32::from(step as u16) * 0.15;
        if let Some(mut t) = hub.server.world.get_mut::<Transform>(remote_srv) {
            t.translation.z = remote_z;
        }
        if let Some(mut t) = hub.server.world.get_mut::<Transform>(bystander_srv) {
            t.translation.z = bystander_z;
        }
        for c in [client_led, client_ctrl] {
            hub.clients[c].world.resource_mut::<NetInterpolation>().now_ms = now;
        }
        hub.step();

        if remote_id.is_none() {
            remote_id = hub.server.world.get::<NetId>(remote_srv).copied();
            bystander_id = hub.server.world.get::<NetId>(bystander_srv).copied();
        }
        let (Some(rid), Some(bid)) = (remote_id, bystander_id) else {
            continue;
        };

        // Predicted remote pose 8 ticks ahead of server (as when shoved by predicted local body).
        let pred_tick = f64::from(step + lead_ahead_ticks);
        let pred_z = 10.0 + (step + lead_ahead_ticks) as f32 * 0.3;
        let pred_pose = Transform::from_translation(Vec3::new(0.0, 0.0, pred_z));

        let led_proxy = hub.clients[client_led]
            .world
            .resource::<NetEntities>()
            .entity(rid);
        if let Some(proxy) = led_proxy {
            if (30..=70).contains(&step) {
                let lag_m =
                    contact_lag_offset_m(&hub.clients[client_led].world, proxy, pred_pose.translation)
                        .expect("interpolated proxy");
                // The lag stays the full interpolation gap while led: it never reads the blended pose.
                assert!(lag_m > 1.0, "step {step}: lag offset {lag_m:.3} m");
                let w = contact_approach_weight(0.0, 18.0, lag_m, f64::from(lead_ahead_ticks), TICK_HZ);
                assert_eq!(w, 1.0);
                hub.clients[client_led]
                    .world
                    .entity_mut(proxy)
                    .insert(NetContactLead {
                        weight: w,
                        predicted_tick: pred_tick,
                        predicted_pose: pred_pose,
                        predicted_velocity: Some(Vec3::new(0.0, 0.0, 18.0)),
                    });
            } else if step == 71 {
                // Remove component completely on separation: buffer must smoothly blend out without pop.
                hub.clients[client_led]
                    .world
                    .entity_mut(proxy)
                    .remove::<NetContactLead>();
            }
        }

        net_interpolate(&mut hub.clients[client_led].world, now);
        net_interpolate(&mut hub.clients[client_ctrl].world, now);

        // Verify unled bystander is bit-identical between led and control clients every frame.
        if let (Some(b_led), Some(b_ctrl)) = (
            hub.clients[client_led]
                .world
                .resource::<NetEntities>()
                .entity(bid),
            hub.clients[client_ctrl]
                .world
                .resource::<NetEntities>()
                .entity(bid),
        ) {
            let t_led = *hub.clients[client_led].world.get::<Transform>(b_led).expect("t");
            let t_ctrl = *hub.clients[client_ctrl]
                .world
                .get::<Transform>(b_ctrl)
                .expect("t");
            assert!(
                transform_bit_eq(t_led, t_ctrl),
                "step {step}: unled ECS bystander transform differed: {t_led:?} vs {t_ctrl:?}"
            );
            let tick_led = drawn_view_tick(&hub.clients[client_led].world, b_led);
            let tick_ctrl = drawn_view_tick(&hub.clients[client_ctrl].world, b_ctrl);
            assert_eq!(tick_led.map(f64::to_bits), tick_ctrl.map(f64::to_bits));
        }

        // Verify contact-led proxy aligns with predicted pose during contact and reports exact tick.
        if let (Some(r_led), Some(r_ctrl)) = (
            hub.clients[client_led]
                .world
                .resource::<NetEntities>()
                .entity(rid),
            hub.clients[client_ctrl]
                .world
                .resource::<NetEntities>()
                .entity(rid),
        ) {
            let t_led = *hub.clients[client_led].world.get::<Transform>(r_led).expect("t");
            let t_ctrl = *hub.clients[client_ctrl]
                .world
                .get::<Transform>(r_ctrl)
                .expect("t");
            if (35..=70).contains(&step) {
                worst_ctrl_gap = worst_ctrl_gap.max((pred_z - t_ctrl.translation.z).abs());
                worst_led_gap = worst_led_gap.max((pred_z - t_led.translation.z).abs());
                let drawn = drawn_view_tick(&hub.clients[client_led].world, r_led).expect("drawn");
                assert!(
                    (drawn - pred_tick).abs() < 1e-9,
                    "step {step}: expected drawn tick {pred_tick}, got {drawn}"
                );
                let report = ecs_contact_lead_report(&mut hub.clients[client_led].world).expect("report");
                assert_eq!(report.stats.active_entities, 1);
                assert_eq!(report.entities.len(), 1);
                assert_eq!(report.entities[0].drawn_tick, drawn);
            }
        }
    }

    assert!(
        worst_ctrl_gap > 1.0,
        "control proxy must exhibit lag gap (> 1 m), got {worst_ctrl_gap:.3} m"
    );
    assert!(
        worst_led_gap <= 0.001,
        "contact-led ECS proxy must match predicted pose (<= 1 mm), got {worst_led_gap:.4} m"
    );

    let report = ecs_contact_lead_report(&mut hub.clients[client_led].world).expect("final report");
    assert_eq!(report.stats.active_entities, 0, "blend-out must finish");
    assert_eq!(report.stats.lead_entries, 1);
    assert_eq!(report.stats.lead_exits, 1);
    assert!(
        report.stats.max_blend_out_step_m <= cap_m + 1e-4,
        "ECS blend-out pop {:.4} m exceeded correction cap {:.4} m",
        report.stats.max_blend_out_step_m,
        cap_m
    );
    let rid = remote_id.expect("rid");
    let r_led = hub.clients[client_led]
        .world
        .resource::<NetEntities>()
        .entity(rid)
        .expect("proxy");
    assert!(
        hub.clients[client_led]
            .world
            .get::<NetDrawnViewTick>(r_led)
            .is_none()
    );
}

#[test]
fn ecs_lag_compensation_validates_contact_led_drawn_tick_and_clamps_forged_ticks() {
    let mut world = World::new();
    world.insert_resource(NetMode::DedicatedServer);
    ensure_resources(&mut world);
    install_lag_compensation(&mut world);
    server_add_peer(&mut world, PeerId(1));

    let shooter_id = NetPlayerId {
        peer: PeerId(1),
        local: 0,
    };
    let shooter = world
        .spawn((
            NetPlayer { id: shooter_id },
            // Shooter's shared interpolation view tick sits 12 ticks behind present tick 40.
            NetViewTick {
                tick: 28.0,
                delay_ms: 100.0,
            },
        ))
        .id();
    let _ = shooter;

    let target = world
        .spawn((
            NetId(42),
            Replicated::default(),
            Transform::from_translation(Vec3::ZERO),
            HitShapes {
                shapes: vec![HitShape::new(
                    HitShapeKind::Box {
                        half_extents: Vec3::new(2.5, 1.1, 4.0),
                    },
                    "hull",
                )],
                pose_source: PoseSource::Root,
            },
        ))
        .id();

    // Record 41 ticks (0..=40) with target moving along +Z at 0.35 m/tick.
    for t in 0..=40u32 {
        world.resource_mut::<NetNode>().tick = NetTick(t);
        if let Some(mut tr) = world.get_mut::<Transform>(target) {
            tr.translation = Vec3::new(0.0, 0.0, f32::from(t as u16) * 0.35);
            tr.rotation = Quat::IDENTITY;
        }
        lagcomp_record(&mut world);
    }

    let lc = LagCompensation::new(&world).expect("lagcomp");
    // Target was drawn via contact lead at tick 39.5 (11.5 ticks ahead of shared NetViewTick 28.0).
    let drawn_tick = 39.5_f64;
    let drawn_z = 39.5_f32 * 0.35;
    let muzzle = Vec3::new(15.0, 0.0, drawn_z);
    let claim = HitClaim {
        target,
        tag: "hull".to_owned(),
        origin: muzzle,
        direction: Vec3::new(-1.0, 0.0, 0.0),
        view_tick: drawn_tick,
        weapon_seq: 1,
    };

    // Standard validate_claim refuses because 39.5 is > 2 ticks past shared NetViewTick 28.0.
    let standard = lc.validate_claim(shooter_id, &claim, muzzle).expect("validate");
    assert!(matches!(
        standard,
        ClaimVerdict::Invalid(ClaimInvalid::ViewTickOutOfRange)
    ));

    // validate_claim_with_lead accepts the honest contact-led drawn tick and rewinds to 39.5.
    let led = lc
        .validate_claim_with_lead(shooter_id, &claim, muzzle, &HitFilter::default(), 16.0)
        .expect("validate_with_lead");
    match led {
        ClaimVerdict::Valid(hit) => {
            assert_eq!(hit.entity, target);
            assert!((hit.rewound_tick.0 - drawn_tick).abs() < 1e-9);
        }
        ClaimVerdict::Invalid(reason) => panic!("expected Valid hit at drawn_tick, got {reason:?}"),
    }

    // Forged future tick (> now = 40.0) is still refused.
    let future_claim = HitClaim {
        view_tick: 41.0,
        ..claim.clone()
    };
    let future = lc
        .validate_claim_with_lead(shooter_id, &future_claim, muzzle, &HitFilter::default(), 24.0)
        .expect("future");
    assert!(matches!(
        future,
        ClaimVerdict::Invalid(ClaimInvalid::ViewTickOutOfRange)
    ));

    // Forged backward tick (< reported 28.0 - slack 2.0 = 26.0) is still refused (backward never widened).
    let past_claim = HitClaim {
        view_tick: 25.0,
        ..claim
    };
    let past = lc
        .validate_claim_with_lead(shooter_id, &past_claim, muzzle, &HitFilter::default(), 24.0)
        .expect("past");
    assert!(matches!(
        past,
        ClaimVerdict::Invalid(ClaimInvalid::ViewTickOutOfRange)
    ));
}
