// SPDX-License-Identifier: MPL-2.0
//! Headless fixed-tick vehicle destruction and pickup probe.

use regia_phys_core::arena::EntityId;
use regia_phys_core::body::ShapeRole;
use regia_phys_core::collide::response::{DiscBody, DiscPushParams, DiscPushSolver};
use regia_phys_core::debris::replay::{DebrisParams, DebrisState, FlatFloor};
use regia_phys_core::seam::{ControllerDef, Seam, StandIn};
use regia_phys_core::types::ColliderShape;
use regia_phys_core::wreck::{WreckPhase, collect_nearest};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Mode, PinnedLibm, Quaternion, Shape, ShapeDef, StateHash, Vec3, WorldDef,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::RpcError;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Request {
    steps: Option<u32>,
    pickup_tick: Option<u32>,
    collector: Option<[f32; 3]>,
    radius_m: Option<f32>,
    restitution: Option<f32>,
    replay_chunks: bool,
}

#[doc(hidden)]
pub fn simulate(params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::debug_span!("physics.wreck_simulate").entered();
    let request: Request = serde_json::from_value(params.clone())
        .map_err(|error| RpcError::invalid_params(format!("invalid wreck request: {error}")))?;
    let steps = request.steps.unwrap_or(90);
    let radius = request.radius_m.unwrap_or(10.0);
    let restitution = request.restitution.unwrap_or(0.75);
    if steps > 600
        || request.pickup_tick.is_some_and(|tick| tick > steps)
        || !radius.is_finite()
        || radius < 0.0
        || !(radius * radius).is_finite()
        || !(0.0..=1.0).contains(&restitution)
        || request
            .collector
            .is_some_and(|p| !p.into_iter().all(f32::is_finite))
    {
        return Err(RpcError::invalid_params(
            "expected 0..=600 steps, a pickup tick within the run, a finite collector and squared radius, and restitution in 0..=1",
        ));
    }
    let mut seam = Seam::new(
        WorldDef {
            mode: Mode::Strict,
            ..WorldDef::default()
        },
        Default::default(),
    );
    let center = Vec3::Y;
    let ground = BodyDef::new(
        BodyType::Static,
        Vec3::new(0.0, -1.0, 0.0),
        ShapeDef::new(Shape::cuboid(30.0, 1.0, 30.0)),
    );
    let core_error =
        |error: regia_phys_core::BodyError| RpcError::internal(format!("wreck fixture: {error}"));
    seam.world_mut().create_body(&ground).map_err(core_error)?;
    let vehicle = DiscBody::new(
        EntityId {
            index: 2,
            generation: 0,
        },
        center.to_array(),
        [0.0; 3],
        1.0,
    );
    seam.add_controller(&ControllerDef {
        entity: vehicle.id,
        position: center,
        rotation: Quaternion::IDENTITY,
        velocity: Vec3::ZERO,
        shape: ColliderShape::Sphere {
            radius: vehicle.radius,
        },
        mass: 1.0,
        stand_in: StandIn::Kinematic,
    })
    .map_err(|e| RpcError::internal(format!("wreck controller: {e}")))?;
    let mut chunk = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(3.0, 2.0, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.25)),
    );
    chunk.linear_velocity = Vec3::new(1.0, -2.0, 0.0);
    chunk.shape.material.restitution = restitution;
    let mut replay = DebrisState::new();
    let replay_params = DebrisParams {
        throw: chunk.linear_velocity,
        spread: Vec3::ZERO,
        gravity: seam.world().def().gravity,
        restitution,
        ..DebrisParams::default()
    };
    if request.replay_chunks {
        chunk.body_type = BodyType::Kinematic;
        chunk.shape.role = ShapeRole::QueryOnly;
        replay.spawn(vehicle.id, chunk.position, 1, steps + 1);
    }
    let mut wreck = seam.destroy_vehicle(&vehicle, &[chunk]).map_err(core_error)?;
    let world = seam.world_mut();
    let piece = BodyId::from_index(wreck.chunks()[0].index);
    let mut discs = [
        DiscBody::new(
            EntityId {
                index: 1,
                generation: 0,
            },
            [-1.0, 1.0, 0.0],
            [2.0, 0.0, 0.0],
            1.0,
        ),
        wreck
            .disc(world)
            .ok_or_else(|| RpcError::internal("missing wreck"))?,
    ];
    let mut contacts = Vec::new();
    DiscPushSolver::new(PinnedLibm).step(
        &DiscPushParams::default(),
        &mut discs,
        &mut |_, _| true,
        &mut contacts,
    );

    let mut bounced = false;
    for tick in 0..=steps {
        let incoming = world
            .is_shape_alive(wreck.chunks()[0])
            .then(|| world.linear_velocity(piece).y);
        if tick > 0 {
            world.step(1.0 / 60.0);
            if request.replay_chunks {
                replay.advance(Mode::Strict);
            }
        }
        if request.replay_chunks && incoming.is_some() {
            let sample = replay
                .piece_at(vehicle.id, 0, &replay_params, &FlatFloor::default())
                .map_err(|e| RpcError::internal(e.code()))?;
            let rotation = sample.map_or(Quaternion::IDENTITY, |p| {
                Quaternion::from_axis_angle(Vec3::Z, p.tumble, &PinnedLibm)
            });
            wreck.sync_replay_chunk(world, 0, sample, rotation);
        }
        if tick > 0 && world.is_shape_alive(wreck.chunks()[0]) {
            bounced |= incoming.is_some_and(|vy| vy < 0.0) && world.linear_velocity(piece).y > 0.0;
        }
        if request.pickup_tick == Some(tick) {
            wreck.make_pickup(world);
            if let Some([x, y, z]) = request.collector {
                collect_nearest(std::slice::from_mut(&mut wreck), Vec3::new(x, y, z), radius);
            }
        }
    }
    let phase = match wreck.phase() {
        WreckPhase::Solid(_) => "solid",
        WreckPhase::Pickup(_) => "pickup",
        WreckPhase::Collected => "collected",
    };
    let present = world.is_shape_alive(wreck.chunks()[0]);
    Ok(json!({
        "phase": phase, "disc_contacts": contacts.len(), "chunk_bounced": bounced,
        "chunk_position": present.then(|| world.position(piece).to_array()),
        "chunk_velocity": present.then(|| world.linear_velocity(piece).to_array()),
        "world_hash": format!("{:016x}", world.state_hash()),
        "wreck_hash": format!("{:016x}", wreck.state_hash()),
    }))
}
