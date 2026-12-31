// SPDX-License-Identifier: MPL-2.0
//! Backend parity harness: runs one scene on two backends and compares what the public facade
//! reports.
//!
//! A scene is built only through the public API (components, `WorldQueries`, messages) into a
//! fresh [`App`] per backend. Every entity the scene cares about gets a label, and observations
//! name entities by label, so the two runs compare without depending on entity ids.
//!
//! Comparison rules:
//! - Ray, shape-cast and overlap hits: the same labelled entity, distance within
//!   [`DIST_ABS`] + [`DIST_REL`] × distance, normal within [`NORMAL_DEG`]. Multi-hit lists are
//!   ordered by (distance, label) before the pairwise compare.
//! - Events: one set per tick. The facade documents no order between pairs within a step, so a
//!   tick's events compare as a set; the start-before-end order of one pair is carried by the
//!   tick each lands on.
//! - Poses: a body at rest within [`POSE_MM`] millimeters and [`POSE_DEG`] degrees. Scenes
//!   sample poses only where the motion is not chaotic (one body, or a settled rest state).
//!
//! The candidate is [`Backend::PhysV2`], the same Regia solver as the reference. The rapier
//! stepper is retired (ADR-15726). The run checks the harness and the scenes against themselves.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_ecs::ecs::message::{Message, MessageCursor, Messages};
use regia_ecs::ecs::world::World;
use regia_ecs::prelude::{Bundle, Entity};
use regia_physics::{
    ClosestPointResult, CollisionEnded, CollisionStarted, PhysicsPlugin, PhysicsWorld, RayHit, ShapeHit,
    TriggerEnter, TriggerExit, WorldQueries,
};
use regia_scene::Transform;

/// Absolute distance tolerance, meters.
pub const DIST_ABS: f32 = 1.0e-3;
/// Relative distance tolerance.
pub const DIST_REL: f32 = 1.0e-3;
/// Normal tolerance, degrees.
pub const NORMAL_DEG: f32 = 1.0;
/// Rest-pose translation tolerance, millimeters.
pub const POSE_MM: f32 = 5.0;
/// Rest-pose rotation tolerance, degrees.
pub const POSE_DEG: f32 = 1.0;

/// A physics backend the harness can build a scene on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// The Regia solver, reference and candidate.
    PhysV2,
}

impl Backend {
    /// The reference backend.
    pub const REFERENCE: Self = Self::PhysV2;
    /// The backend under test.
    pub const CANDIDATE: Self = Self::PhysV2;

    /// An app with the physics plugin on this backend, stepping once per `update` at 60 Hz.
    fn app(self) -> App {
        match self {
            Self::PhysV2 => {
                let mut app = App::new();
                app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
                    1.0 / 60.0,
                )));
                let mut fixed = FixedTime::default();
                fixed.hz = 60.0;
                app.insert_resource(fixed);
                app.add_plugins(PhysicsPlugin);
                app
            }
        }
    }
}

/// A hit in label terms.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// Label of the hit entity (`?` for an unlabelled one).
    pub label: String,
    /// Distance or time of impact, meters.
    pub distance: f32,
    /// Surface normal.
    pub normal: Vec3,
}

/// A labelled pose.
#[derive(Debug, Clone, PartialEq)]
pub struct Pose {
    /// The entity's label.
    pub label: String,
    /// World translation.
    pub translation: Vec3,
    /// World rotation.
    pub rotation: Quat,
}

/// Event kinds as they appear in a tick's set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EventKind {
    /// `CollisionStarted`.
    Started,
    /// `CollisionEnded`.
    Ended,
    /// `TriggerEnter`.
    Enter,
    /// `TriggerExit`.
    Exit,
}

/// One event: kind and the two labels. Collision pairs are stored with the labels sorted (the
/// pair is unordered); trigger events keep (trigger, other).
pub type EventRow = (EventKind, String, String);

/// Everything a scene reports.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Observation {
    /// Closest-hit queries (ray, shape cast, closest point), in issue order.
    pub closest: Vec<Option<Hit>>,
    /// Multi-hit queries (`raycast_all`), each ordered by (distance, label).
    pub all: Vec<Vec<Hit>>,
    /// Overlap queries as label sets.
    pub overlaps: Vec<BTreeSet<String>>,
    /// Events per tick; ticks without events are absent.
    pub events: BTreeMap<u32, BTreeSet<EventRow>>,
    /// Sampled poses, in sample order.
    pub poses: Vec<Pose>,
}

impl Observation {
    /// Number of recorded items, so a scene can assert it observed something.
    pub fn len(&self) -> usize {
        self.closest.iter().flatten().count()
            + self.all.iter().map(Vec::len).sum::<usize>()
            + self.overlaps.iter().map(BTreeSet::len).sum::<usize>()
            + self.events.values().map(BTreeSet::len).sum::<usize>()
            + self.poses.len()
    }

    /// Events of one kind over the whole run, with the tick.
    pub fn events_of(&self, kind: EventKind) -> Vec<(u32, String, String)> {
        self.events
            .iter()
            .flat_map(|(t, set)| {
                set.iter()
                    .filter(move |(k, _, _)| *k == kind)
                    .map(move |(_, a, b)| (*t, a.clone(), b.clone()))
            })
            .collect()
    }
}

/// Message cursors for the four event kinds.
#[derive(Default)]
struct Cursors {
    started: MessageCursor<CollisionStarted>,
    ended: MessageCursor<CollisionEnded>,
    enter: MessageCursor<TriggerEnter>,
    exit: MessageCursor<TriggerExit>,
}

/// A scene under construction or running on one backend.
pub struct Scene {
    /// The app.
    pub app: App,
    labels: BTreeMap<Entity, String>,
    cursors: Cursors,
    tick: u32,
    /// What the scene has observed so far.
    pub obs: Observation,
}

impl Scene {
    /// A fresh scene on `backend`.
    pub fn new(backend: Backend) -> Self {
        Self {
            app: backend.app(),
            labels: BTreeMap::new(),
            cursors: Cursors::default(),
            tick: 0,
            obs: Observation::default(),
        }
    }

    /// Spawns a labelled entity.
    pub fn spawn(&mut self, label: &str, bundle: impl Bundle) -> Entity {
        let e = self.app.world_mut().spawn(bundle).id();
        self.labels.insert(e, label.to_string());
        e
    }

    /// The label of `e`, `?` when unlabelled.
    pub fn label(&self, e: Entity) -> String {
        self.labels.get(&e).cloned().unwrap_or_else(|| "?".into())
    }

    /// Runs one frame (one fixed step) and records its events under the tick number.
    pub fn tick(&mut self) {
        self.app.update();
        self.tick += 1;
        let mut set = BTreeSet::new();
        let world = self.app.world();
        let pair = |a: String, b: String| if a <= b { (a, b) } else { (b, a) };
        for m in read(world, &mut self.cursors.started) {
            let (a, b) = pair(self.label(m.entity_a), self.label(m.entity_b));
            set.insert((EventKind::Started, a, b));
        }
        for m in read(world, &mut self.cursors.ended) {
            let (a, b) = pair(self.label(m.entity_a), self.label(m.entity_b));
            set.insert((EventKind::Ended, a, b));
        }
        for m in read(world, &mut self.cursors.enter) {
            set.insert((EventKind::Enter, self.label(m.trigger), self.label(m.other)));
        }
        for m in read(world, &mut self.cursors.exit) {
            set.insert((EventKind::Exit, self.label(m.trigger), self.label(m.other)));
        }
        if !set.is_empty() {
            self.obs.events.insert(self.tick, set);
        }
    }

    /// Runs `n` ticks.
    pub fn run(&mut self, n: u32) {
        for _ in 0..n {
            self.tick();
        }
    }

    /// The public query view of the world.
    pub fn queries(&self) -> WorldQueries<'_> {
        WorldQueries {
            world: self.app.world().resource::<PhysicsWorld>(),
            layers: None,
        }
    }

    /// Records a closest ray hit.
    pub fn record_ray(&mut self, hit: Option<RayHit>) {
        let hit = hit.map(|h| Hit {
            label: self.label(h.entity),
            distance: h.distance,
            normal: h.normal,
        });
        self.obs.closest.push(hit);
    }

    /// Records a `raycast_all` result, ordered by (distance, label).
    pub fn record_ray_all(&mut self, hits: Vec<RayHit>) {
        let mut hits: Vec<Hit> = hits
            .into_iter()
            .map(|h| Hit {
                label: self.label(h.entity),
                distance: h.distance,
                normal: h.normal,
            })
            .collect();
        hits.sort_by(|a, b| {
            a.distance
                .total_cmp(&b.distance)
                .then_with(|| a.label.cmp(&b.label))
        });
        self.obs.all.push(hits);
    }

    /// Records a shape-cast hit.
    pub fn record_cast(&mut self, hit: Option<ShapeHit>) {
        let hit = hit.map(|h| Hit {
            label: self.label(h.entity),
            distance: h.time_of_impact,
            normal: h.normal,
        });
        self.obs.closest.push(hit);
    }

    /// Records a closest-point result (distance is the signed surface distance).
    pub fn record_point(&mut self, hit: Option<ClosestPointResult>) {
        let hit = hit.map(|h| Hit {
            label: self.label(h.entity),
            distance: h.distance,
            normal: h.normal,
        });
        self.obs.closest.push(hit);
    }

    /// Records an overlap result as a label set.
    pub fn record_overlap(&mut self, hits: Vec<Entity>) {
        let set = hits.into_iter().map(|e| self.label(e)).collect();
        self.obs.overlaps.push(set);
    }

    /// Records the current `Transform` of a labelled entity.
    pub fn record_pose(&mut self, e: Entity) {
        let t = self.app.world().get::<Transform>(e).copied().unwrap_or_default();
        self.obs.poses.push(Pose {
            label: self.label(e),
            translation: t.translation,
            rotation: t.rotation,
        });
    }

    /// The current `Transform` of an entity.
    pub fn transform(&self, e: Entity) -> Transform {
        self.app.world().get::<Transform>(e).copied().unwrap_or_default()
    }

    /// Mutable `Transform` of an entity (a kinematic body's next pose).
    pub fn set_translation(&mut self, e: Entity, translation: Vec3) {
        if let Some(mut t) = self.app.world_mut().get_mut::<Transform>(e) {
            t.translation = translation;
        }
    }
}

fn read<M: Message + Copy>(world: &World, cursor: &mut MessageCursor<M>) -> Vec<M> {
    match world.get_resource::<Messages<M>>() {
        Some(messages) => cursor.read(messages).copied().collect(),
        None => Vec::new(),
    }
}

/// Angle between two directions, degrees (0 when either is zero).
pub fn angle_deg(a: Vec3, b: Vec3) -> f32 {
    let (a, b) = (a.normalize_or_zero(), b.normalize_or_zero());
    if a == Vec3::ZERO || b == Vec3::ZERO {
        return if a == b { 0.0 } else { 180.0 };
    }
    a.dot(b).clamp(-1.0, 1.0).acos().to_degrees()
}

/// Angle between two rotations, degrees.
pub fn rotation_deg(a: Quat, b: Quat) -> f32 {
    let d = a.normalize().dot(b.normalize()).abs().clamp(0.0, 1.0);
    (2.0 * d.acos()).to_degrees()
}

/// `value <= limit`, false for NaN (a NaN measurement is a difference).
fn within(value: f32, limit: f32) -> bool {
    matches!(
        value.partial_cmp(&limit),
        Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
    )
}

fn hit_diff(what: &str, a: &Hit, b: &Hit) -> Option<String> {
    if a.label != b.label {
        return Some(format!("{what}: entity {} vs {}", a.label, b.label));
    }
    let tol = DIST_ABS + DIST_REL * a.distance.abs().max(b.distance.abs());
    if !within((a.distance - b.distance).abs(), tol) {
        return Some(format!(
            "{what} ({}): distance {} vs {}",
            a.label, a.distance, b.distance
        ));
    }
    let n = angle_deg(a.normal, b.normal);
    if !within(n, NORMAL_DEG) {
        return Some(format!(
            "{what} ({}): normal {:?} vs {:?} ({n:.3} deg)",
            a.label, a.normal, b.normal
        ));
    }
    None
}

/// Every difference between two observations under the tolerances; empty means parity.
pub fn diff(a: &Observation, b: &Observation) -> Vec<String> {
    let mut out = Vec::new();
    if a.closest.len() != b.closest.len() {
        out.push(format!(
            "closest-query count {} vs {}",
            a.closest.len(),
            b.closest.len()
        ));
    }
    for (i, (x, y)) in a.closest.iter().zip(&b.closest).enumerate() {
        match (x, y) {
            (None, None) => {}
            (Some(x), Some(y)) => out.extend(hit_diff(&format!("closest[{i}]"), x, y)),
            _ => out.push(format!("closest[{i}]: {x:?} vs {y:?}")),
        }
    }
    if a.all.len() != b.all.len() {
        out.push(format!("all-query count {} vs {}", a.all.len(), b.all.len()));
    }
    for (i, (x, y)) in a.all.iter().zip(&b.all).enumerate() {
        if x.len() != y.len() {
            out.push(format!("all[{i}]: {} hits vs {}", x.len(), y.len()));
            continue;
        }
        for (j, (p, q)) in x.iter().zip(y).enumerate() {
            out.extend(hit_diff(&format!("all[{i}][{j}]"), p, q));
        }
    }
    if a.overlaps != b.overlaps {
        out.push(format!("overlaps {:?} vs {:?}", a.overlaps, b.overlaps));
    }
    if a.events != b.events {
        out.push(format!("events per tick {:?} vs {:?}", a.events, b.events));
    }
    if a.poses.len() != b.poses.len() {
        out.push(format!("pose count {} vs {}", a.poses.len(), b.poses.len()));
    }
    for (i, (p, q)) in a.poses.iter().zip(&b.poses).enumerate() {
        if p.label != q.label {
            out.push(format!("pose[{i}]: {} vs {}", p.label, q.label));
            continue;
        }
        let mm = (p.translation - q.translation).length() * 1000.0;
        let deg = rotation_deg(p.rotation, q.rotation);
        if !within(mm, POSE_MM) || !within(deg, POSE_DEG) {
            out.push(format!(
                "pose[{i}] ({}): {:?} vs {:?} ({mm:.2} mm, {deg:.3} deg)",
                p.label, p.translation, q.translation
            ));
        }
    }
    out
}

/// Runs `scene` on the reference and the candidate backend and asserts parity. Returns the
/// reference observation so the caller can check the scene observed what it is about.
pub fn assert_parity(name: &str, scene: impl Fn(Backend) -> Observation) -> Observation {
    let reference = scene(Backend::REFERENCE);
    let candidate = scene(Backend::CANDIDATE);
    let diffs = diff(&reference, &candidate);
    assert!(
        diffs.is_empty(),
        "{name}: {:?} and {:?} differ:\n{}",
        Backend::REFERENCE,
        Backend::CANDIDATE,
        diffs.join("\n")
    );
    assert!(reference.len() > 0, "{name}: the scene observed nothing");
    reference
}
