// SPDX-License-Identifier: MPL-2.0
//! `physics.capture_probe`: runs the per-step capture hook (spec 15 "Capture hook", ADR-14718)
//! over a fixed Strict scene and reports what an observer saw.
//!
//! The probe builds its own `regia_phys_core` world, so it needs no scene and changes nothing in
//! the app: a ground, a 16-body pile of spheres and boxes, and a distance joint. Each step it also
//! casts one ray through the pile, moves one swept capsule over a floor slab and queues one user
//! draw, so every channel has something to report when it is on. The same scene runs a second
//! time without an observer; `hash_matches_uncaptured` says whether the final state hashes agree
//! (they must: capture never changes the simulation).

use std::mem::{size_of, size_of_val};
use std::sync::{Arc, Mutex, PoisonError};

use regia_phys_core::capture::{
    BodyRecord, CaptureChannels, CharacterMoveRecord, ContactRecord, JointRecord, ProxyRecord, QueryRecord,
    ShapeRecord, StepInfo, StepObserver, StepView, UserDraw, UserShape,
};
use regia_phys_core::joint::{DistanceJointDef, JointDef};
use regia_phys_core::motion::mover_world::{ConvexPiece, ConvexSet, MoverBody};
use regia_phys_core::motion::{MoverShape, SweptSlide, SweptSlideParams};
use regia_phys_core::query::unified::{
    BruteForceBodyBackend, QueryFilter, RayInput, StaticScene, UnifiedQueryWorld,
};
use regia_phys_core::{BodyDef, BodyId, BodyType, Mode, Shape, ShapeDef, StateHash, Vec3, World, WorldDef};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::protocol::{self, RpcError};

/// Most steps one probe runs.
#[doc(hidden)]
pub const MAX_STEPS: u32 = 600;
/// The probe's fixed step, seconds.
const DT: f32 = 1.0 / 60.0;
/// Solver sub-steps per step in the probe world.
const SUBSTEPS: usize = 4;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    #[serde(default = "default_steps")]
    steps: u32,
    #[serde(default)]
    channels: Option<Vec<String>>,
    #[serde(default)]
    solver_substeps: bool,
}

fn default_steps() -> u32 {
    60
}

fn bad_input(message: impl Into<String>) -> RpcError {
    RpcError::new(
        protocol::INVALID_PARAMS,
        "capture_probe_bad_input",
        message,
        "steps is 1..=600; channels names bodies, shapes, contacts, queries, joints, characters, \
         broadphase or user. See book/agents/physics-capture.md.",
    )
}

/// Records and in-memory bytes per channel, in [`CaptureChannels::NAMED`] order.
#[derive(Default)]
struct Tally {
    steps_seen: u64,
    substeps_seen: u64,
    records: [u64; 8],
    bytes: [u64; 8],
    supported: CaptureChannels,
}

impl Tally {
    fn add(&mut self, channel: CaptureChannels, records: usize, bytes: usize) {
        if let Some(i) = CaptureChannels::NAMED.iter().position(|(_, c)| *c == channel) {
            self.records[i] += records as u64;
            self.bytes[i] += bytes as u64;
        }
    }
}

struct ProbeObserver {
    channels: CaptureChannels,
    substeps: bool,
    tally: Arc<Mutex<Tally>>,
}

impl StepObserver for ProbeObserver {
    fn channels(&self) -> CaptureChannels {
        self.channels
    }

    fn solver_substeps(&self) -> bool {
        self.substeps
    }

    fn on_step(&mut self, info: &StepInfo, view: &StepView<'_>) {
        let mut tally = self.tally.lock().unwrap_or_else(PoisonError::into_inner);
        if info.solver_substep.is_some() {
            // Sub-step calls are counted only in `solver_substeps_seen`: the per-channel record
            // and byte counts describe the step calls, so `records.bodies` stays steps x bodies
            // whether or not `solver_substeps` is on.
            tally.substeps_seen += 1;
            return;
        }
        tally.steps_seen += 1;
        tally.supported = view.supported();
        if let Some(bodies) = view.bodies() {
            let n = bodies.count();
            tally.add(CaptureChannels::BODIES, n, n * size_of::<BodyRecord>());
        }
        if let Some(shapes) = view.shapes() {
            let mut n = 0usize;
            shapes.changed_since(info.step, |_| n += 1);
            tally.add(CaptureChannels::SHAPES, n, n * size_of::<ShapeRecord>());
        }
        if let Some(contacts) = view.contacts() {
            let n = contacts.count();
            tally.add(CaptureChannels::CONTACTS, n, n * size_of::<ContactRecord>());
        }
        if let Some(joints) = view.joints() {
            let n = joints.count();
            tally.add(CaptureChannels::JOINTS, n, n * size_of::<JointRecord>());
        }
        if let Some(proxies) = view.proxies() {
            let n = proxies.count();
            tally.add(CaptureChannels::BROADPHASE, n, n * size_of::<ProxyRecord>());
        }
        if let Some(user) = view.user() {
            let bytes = user.iter().map(|d| size_of::<UserDraw>() + d.tag.len()).sum();
            tally.add(CaptureChannels::USER, user.len(), bytes);
        }
    }

    fn on_query(&mut self, query: &QueryRecord<'_>) {
        let mut tally = self.tally.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes = size_of::<QueryRecord<'_>>() + size_of_val(query.hits);
        tally.add(CaptureChannels::QUERIES, 1, bytes);
    }

    fn on_character_move(&mut self, _record: &CharacterMoveRecord) {
        let mut tally = self.tally.lock().unwrap_or_else(PoisonError::into_inner);
        tally.add(CaptureChannels::CHARACTERS, 1, size_of::<CharacterMoveRecord>());
    }
}

/// The probe scene: ground, a 16-body pile and a distance joint between the first two bodies.
fn scene() -> Result<(World, BodyId), RpcError> {
    let scene_error =
        |e: &dyn std::fmt::Debug| RpcError::internal(format!("the probe scene could not be built: {e:?}"));
    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        substeps: SUBSTEPS,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::new(0.0, 1.0, 0.0), 0.0)),
        ))
        .map_err(|e| scene_error(&e))?;
    let mut pile = Vec::new();
    for i in 0..16u16 {
        let x = f32::from(i % 4) * 0.9 - 1.35;
        let z = f32::from((i / 4) % 4) * 0.9 - 1.35;
        let y = 0.6 + f32::from(i % 3) * 0.3;
        let shape = if i % 2 == 0 {
            Shape::sphere(Vec3::ZERO, 0.4)
        } else {
            Shape::cuboid(0.35, 0.35, 0.35)
        };
        let id = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(x, y, z),
                ShapeDef::new(shape),
            ))
            .map_err(|e| scene_error(&e))?;
        pile.push(id);
    }
    let (Some(&a), Some(&b)) = (pile.first(), pile.get(1)) else {
        return Err(scene_error(&"empty pile"));
    };
    world
        .create_distance_joint(
            a,
            b,
            &DistanceJointDef {
                base: JointDef::default(),
                length: 0.9,
                ..DistanceJointDef::default()
            },
        )
        .map_err(|e| scene_error(&e))?;
    Ok((world, a))
}

/// A floor slab for the swept capsule.
fn floor() -> Result<ConvexSet, RpcError> {
    let mut set = ConvexSet::new();
    set.add(ConvexPiece::cuboid(
        Vec3::new(0.0, -0.5, 0.0),
        Vec3::new(20.0, 0.5, 20.0),
        MoverBody::fixed(1),
    ))
    .map_err(|e| RpcError::internal(format!("the probe floor could not be built: {e:?}")))?;
    Ok(set)
}

/// One probe run: `steps` steps of the scene, with the per-step query, move and user draw.
/// Returns the final state hash.
fn run(steps: u32, observer: Option<Box<dyn StepObserver>>) -> Result<u64, RpcError> {
    let (mut world, tracked) = scene()?;
    let set = floor()?;
    let mover_world = set.mover_world();
    world.set_observer(observer);
    let ray = RayInput {
        origin: Vec3::new(0.0, 10.0, 0.0),
        translation: Vec3::new(0.0, -20.0, 0.0),
        max_fraction: 1.0,
    };
    let mut position = Vec3::new(-4.0, 0.95, 4.0);
    let velocity = Vec3::new(2.0, -1.0, 0.0);
    for _ in 0..steps {
        world.begin_frame();
        world.step(DT);
        {
            let statics = StaticScene::new();
            let bodies = BruteForceBodyBackend::new(&world);
            let queries = UnifiedQueryWorld::new(&statics, &bodies);
            let _ = queries.ray_cast_all(ray, &QueryFilter::ALL, Mode::Strict);
            let mut mover = SweptSlide::new(
                SweptSlideParams::REGIA,
                MoverShape::upright_capsule(0.5, 0.4),
                &mover_world,
            );
            mover.set_capture(Some(&world), 1);
            position = mover
                .move_shape(position, velocity, position + velocity.scale(DT))
                .position;
        }
        if world.capture_channels().contains(CaptureChannels::USER) {
            let center = world.position(tracked);
            world.capture_user_draw(UserDraw {
                tag: "probe".to_owned(),
                color: [1.0, 0.5, 0.0, 1.0],
                entity: u64::try_from(tracked.index()).ok(),
                shape: UserShape::Sphere {
                    center: [center.x, center.y, center.z],
                    radius: 0.45,
                },
            });
        }
    }
    world.set_observer(None);
    Ok(world.state_hash())
}

fn names(channels: CaptureChannels) -> Vec<&'static str> {
    channels.names().collect()
}

/// `physics.capture_probe`: run the capture hook over the probe scene and report per-channel
/// record and byte counts, the calls seen and whether capture left the state hash unchanged.
#[doc(hidden)]
pub fn probe(params: &Value) -> Result<Value, RpcError> {
    let request: Params = serde_json::from_value(params.clone()).map_err(|e| bad_input(e.to_string()))?;
    if request.steps == 0 || request.steps > MAX_STEPS {
        return Err(bad_input(format!(
            "steps {} is outside 1..={MAX_STEPS}",
            request.steps
        )));
    }
    let channels = match &request.channels {
        None => CaptureChannels::DEFAULT,
        Some(list) => {
            let mut channels = CaptureChannels::NONE;
            for name in list {
                let Some(channel) = CaptureChannels::from_name(name) else {
                    return Err(bad_input(format!("unknown capture channel `{name}`")));
                };
                channels = channels.union(channel);
            }
            channels
        }
    };
    let tally = Arc::new(Mutex::new(Tally::default()));
    let observer = ProbeObserver {
        channels,
        substeps: request.solver_substeps,
        tally: Arc::clone(&tally),
    };
    let captured = run(request.steps, Some(Box::new(observer)))?;
    let plain = run(request.steps, None)?;
    let tally = tally.lock().unwrap_or_else(PoisonError::into_inner);
    let mut records = Map::new();
    let mut bytes = Map::new();
    let mut total = 0u64;
    for (i, (name, channel)) in CaptureChannels::NAMED.iter().enumerate() {
        if channels.contains(*channel) {
            records.insert((*name).to_owned(), json!(tally.records[i]));
            bytes.insert((*name).to_owned(), json!(tally.bytes[i]));
            total += tally.bytes[i];
        }
    }
    Ok(json!({
        "steps": request.steps,
        "steps_seen": tally.steps_seen,
        "solver_substeps_seen": tally.substeps_seen,
        "channels": names(channels),
        "supported": names(tally.supported),
        "records": records,
        "bytes": bytes,
        "total_bytes": total,
        "state_hash": format!("{captured:016x}"),
        "hash_matches_uncaptured": captured == plain,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_channels_over_sixty_steps() {
        let out = probe(&json!({ "steps": 60, "channels": ["bodies", "contacts"] })).expect("probe");
        assert_eq!(out["steps_seen"], 60);
        assert_eq!(out["solver_substeps_seen"], 0);
        assert_eq!(out["channels"], json!(["bodies", "contacts"]));
        // 17 bodies (ground and the pile) every step.
        assert_eq!(out["records"]["bodies"], 60 * 17);
        assert!(out["records"]["contacts"].as_u64().unwrap_or(0) > 0);
        assert!(out["records"].get("shapes").is_none());
        assert_eq!(out["hash_matches_uncaptured"], true);
    }

    #[test]
    fn all_channels_and_substeps() {
        let all = [
            "bodies",
            "shapes",
            "contacts",
            "queries",
            "joints",
            "characters",
            "broadphase",
            "user",
        ];
        let out = probe(&json!({ "steps": 10, "channels": all, "solver_substeps": true })).expect("probe");
        assert_eq!(out["steps_seen"], 10);
        assert_eq!(out["solver_substeps_seen"], 10 * SUBSTEPS as u64);
        // Body records come from step calls only: sub-step calls do not add to the count.
        assert_eq!(out["records"]["bodies"], 10 * 17);
        assert_eq!(out["records"]["queries"], 10);
        assert_eq!(out["records"]["characters"], 10);
        assert_eq!(out["records"]["joints"], 10);
        // Draws queued after step n are handed out with step n + 1.
        assert_eq!(out["records"]["user"], 9);
        assert_eq!(out["records"]["shapes"], 17);
        assert_eq!(out["hash_matches_uncaptured"], true);
    }

    #[test]
    fn bad_input_is_rejected() {
        for params in [
            json!({ "steps": 0 }),
            json!({ "steps": 601 }),
            json!({ "channels": ["nope"] }),
            json!({ "frames": 1 }),
        ] {
            let err = probe(&params).expect_err("rejected");
            assert_eq!(err.code, protocol::INVALID_PARAMS);
            let code = err.data.as_ref().and_then(|d| d["code"].as_str());
            assert_eq!(code, Some("capture_probe_bad_input"));
        }
    }
}
