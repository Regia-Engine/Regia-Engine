// SPDX-License-Identifier: MPL-2.0
//! Hull-to-hull and hull-to-static contacts for [`super::DetHoverPlugin`] (ADR-15613).
//!
//! A hull with [`DetHoverContact`] steps through [`regia_detsim::hover::host::HoverSeam`] instead of
//! [`super::tick_hull`]. The seam is kept across ticks and rebuilt only when the set of contact
//! hulls, their shapes, or the static boxes change. A rebuild drops queued solver push reactions.
//! Hulls without the component stay on [`super::tick_hull`].
//!
//! Static boxes are [`DetHoverObstacle`] entities: axis-aligned, yaw is not applied. Invalid boxes
//! (a non-finite centre, a half extent that is not finite and positive, or an id at or above
//! `0x8000_0000`) are skipped. Hull entity indexes are `slot + 1` in ascending [`super::DetHoverId`]
//! order. Obstacle entity indexes are `0x8000_0000 | id`.

use regia_app::prelude::*;
use regia_detsim::hover::host::{
    FleetHull, FleetInput, FloorSampler, HoverBody, HoverContactEvent, HoverDrivePlan, HoverHullShape,
    HoverSeam, HoverSeamError, HoverSlotDrive,
};
use regia_detsim::hover::{ClimbTuning, HoverLimits, WorldPhysics};

use super::{
    DetHoverConfig, DetHoverFloor, DetHoverHull, DetHoverId, DetHoverInput, DetHoverState, DetHoverStats,
    DetHoverSteppedExternally, HopSpeedCache, tick_hull,
};

/// Opt a hull into seam contacts. Without it, [`super::step_det_hover_hulls`] steps the hull alone.
#[derive(Component, Debug, Clone, PartialEq)]
pub struct DetHoverContact {
    shape: HoverHullShape,
}

impl DetHoverContact {
    /// A box footprint from the hull's length and width, with `half_height_m` along Y and `mass_kg`.
    ///
    /// The box is centered on the hull origin. [`HoverHullShape::from_fleet_hull`] does not validate;
    /// the contact step checks the shape and, when it is invalid, steps that hull with
    /// [`super::tick_hull`] instead.
    #[must_use]
    pub fn footprint(hull: &DetHoverHull, half_height_m: f32, mass_kg: f32) -> Self {
        let collider = regia_detsim::hover::host::HullCollider {
            half_height_m,
            mass_kg,
        };
        Self {
            shape: HoverHullShape::from_fleet_hull(&hull.fleet_hull(), &collider),
        }
    }

    /// An explicit seam shape, including a multi-part convex hull.
    #[must_use]
    pub fn from_shape(shape: HoverHullShape) -> Self {
        Self { shape }
    }

    /// The shape registered with the seam.
    #[must_use]
    pub fn shape(&self) -> &HoverHullShape {
        &self.shape
    }
}

/// An axis-aligned static box the contact seam treats as an obstacle.
///
/// `id` must be below `0x8000_0000`. `centre` is the world centre in metres. `half` is
/// `[half_x, half_y, half_z]`.
#[derive(Component, Debug, Clone, Copy, PartialEq)]
pub struct DetHoverObstacle {
    /// Stable id. Duplicate ids keep the first box in sorted order and skip the rest.
    pub id: u32,
    /// World centre, metres.
    pub centre: [f32; 3],
    /// Half extents, metres. Each must be finite and positive.
    pub half: [f32; 3],
}

/// One hull passed to [`simulate_hover_contacts`].
#[derive(Clone, Debug, PartialEq)]
pub struct ContactParticipant {
    /// Sim id. Hulls step in ascending `(id, tie)` order.
    pub id: u64,
    /// Tie break when two hulls share `id` (an entity bit pattern, or the caller's index).
    pub tie: u64,
    /// Tuning. Limits and climb are read every tick and do not rebuild the seam.
    pub hull: DetHoverHull,
    /// Collision shape. A change rebuilds the seam and drops queued push reactions.
    pub shape: HoverHullShape,
    /// Pose and hover state copied into the seam at the start of the tick.
    pub body: HoverBody,
    /// Axes, hop and jump for this tick.
    pub input: DetHoverInput,
}

/// What one [`simulate_hover_contacts`] call reads besides the hull slice and the floor.
#[derive(Clone, Copy, Debug)]
pub struct ContactSimRequest<'a> {
    /// Static boxes. Invalid entries are skipped and counted on [`ContactSim::skipped_obstacles`].
    pub obstacles: &'a [DetHoverObstacle],
    /// Gravity, air and vacuum.
    pub world: &'a WorldPhysics,
    /// Fixed step, seconds.
    pub dt: f32,
    /// How many ticks to run. Zero leaves the bodies unchanged.
    pub steps: u32,
    /// [`HoverSeam::with_mode`] fast flag. The plugin always passes false (Strict).
    pub fast: bool,
}

/// The last tick of a contact run, plus hop, jump and recovery totals over every tick.
#[derive(Clone, Debug, PartialEq)]
pub struct ContactSim {
    /// Hulls whose pose or velocity the controller pipeline changed on the last tick.
    pub contacts_applied: u32,
    /// Contacts of the last tick, in `(kind, a, b)` order.
    pub events: Vec<HoverContactEvent>,
    /// [`HoverSeam::state_hash_bits`] after the last tick, or 0 when no seam was built.
    pub state_hash: u64,
    /// Hops that fired across every tick of the run.
    pub hops: u32,
    /// Jumps that fired across every tick of the run.
    pub jumps: u32,
    /// Hulls the step's bad-state guard reset, across every tick of the run.
    pub recovered: u32,
    /// Obstacle entries skipped on the last tick.
    pub skipped_obstacles: u32,
    /// Hull bodies in the same order as the input slice.
    pub bodies: Vec<HoverBody>,
}

impl ContactSim {
    fn empty(parts: &[ContactParticipant]) -> Self {
        Self {
            contacts_applied: 0,
            events: Vec::new(),
            state_hash: 0,
            hops: 0,
            jumps: 0,
            recovered: 0,
            skipped_obstacles: 0,
            bodies: parts.iter().map(|p| p.body).collect(),
        }
    }
}

/// Last contact tick published by [`step_det_hover_contacts`].
///
/// Absent when [`super::DetHoverPlugin`] is not installed. A live inspect reads this and does not
/// allocate a scene.
#[derive(Resource, Default)]
pub struct DetHoverContacts {
    keep: ContactKeep,
    events: Vec<HoverContactEvent>,
    contacts_applied: u32,
    contact_hulls: u32,
    state_hash: u64,
    error: Option<&'static str>,
    skipped_obstacles: u32,
}

impl DetHoverContacts {
    /// Contacts of the last tick.
    #[must_use]
    pub fn events(&self) -> &[HoverContactEvent] {
        &self.events
    }

    /// Hulls the controller pipeline moved on the last tick.
    #[must_use]
    pub fn contacts_applied(&self) -> u32 {
        self.contacts_applied
    }

    /// Contact hulls stepped on the seam on the last tick (invalid shapes that fell back are not
    /// included).
    #[must_use]
    pub fn contact_hulls(&self) -> u32 {
        self.contact_hulls
    }

    /// Seam state hash after the last tick, or 0 when the seam is clear.
    #[must_use]
    pub fn state_hash(&self) -> u64 {
        self.state_hash
    }

    /// Stable error code when the last rebuild failed (`bad_mass`, `bad_hull_shape`, `bad_hull_type`,
    /// `seam_error`). `None` after a successful tick.
    #[must_use]
    pub fn error(&self) -> Option<&'static str> {
        self.error
    }

    /// Obstacle entries skipped on the last tick.
    #[must_use]
    pub fn skipped_obstacles(&self) -> u32 {
        self.skipped_obstacles
    }

    fn publish(&mut self, sim: &ContactSim, hulls: u32) {
        self.events.clone_from(&sim.events);
        self.contacts_applied = sim.contacts_applied;
        self.contact_hulls = hulls;
        self.state_hash = sim.state_hash;
        self.error = None;
        self.skipped_obstacles = sim.skipped_obstacles;
    }

    fn fail(&mut self, code: &'static str) {
        self.events.clear();
        self.contacts_applied = 0;
        self.contact_hulls = 0;
        self.state_hash = 0;
        self.error = Some(code);
        self.skipped_obstacles = 0;
        self.keep.clear();
    }

    fn clear_tick(&mut self) {
        self.events.clear();
        self.contacts_applied = 0;
        self.contact_hulls = 0;
        self.state_hash = self.keep.hash_bits();
        self.skipped_obstacles = 0;
    }
}

#[derive(Clone, PartialEq)]
struct HullKey {
    id: u64,
    tie: u64,
    fleet: FleetHull,
    shape: HoverHullShape,
}

#[derive(Clone, PartialEq, Default)]
struct MembershipKey {
    fast: bool,
    hulls: Vec<HullKey>,
    obstacles: Vec<DetHoverObstacle>,
}

#[derive(Default)]
struct ContactKeep {
    seam: Option<HoverSeam>,
    key: MembershipKey,
    hops: HopSpeedCache,
    inputs: Vec<FleetInput>,
    slots: Vec<HoverSlotDrive>,
    order: Vec<usize>,
}

impl ContactKeep {
    fn clear(&mut self) {
        self.seam = None;
        self.key = MembershipKey::default();
    }

    fn hash_bits(&self) -> u64 {
        self.seam.as_ref().map(HoverSeam::state_hash_bits).unwrap_or(0)
    }

    fn step<S: FloorSampler + ?Sized>(
        &mut self,
        parts: &mut [ContactParticipant],
        floor: &S,
        request: &ContactSimRequest<'_>,
    ) -> Result<ContactSim, HoverSeamError> {
        if !(request.dt.is_finite() && request.dt > 0.0) || parts.is_empty() {
            self.clear();
            return Ok(ContactSim::empty(parts));
        }
        self.order.clear();
        self.order.extend(0..parts.len());
        self.order
            .sort_by(|&a, &b| (parts[a].id, parts[a].tie).cmp(&(parts[b].id, parts[b].tie)));
        let (obstacles, skipped) = valid_obstacles(request.obstacles);
        let key = membership_key(parts, &self.order, &obstacles, request.fast);
        if self.seam.is_none() || self.key != key {
            let built = build_seam(parts, &self.order, &obstacles, request.fast)?;
            self.seam = Some(built);
            self.key = key;
        } else if let Some(seam) = self.seam.as_mut() {
            for (slot, &index) in self.order.iter().enumerate() {
                if let Some(body) = seam.fleet_mut().get_mut(slot as u32) {
                    *body = parts[index].body;
                }
                seam.sync_hull_to_seam(slot as u32);
            }
        }
        self.inputs.clear();
        self.slots.clear();
        for (slot, &index) in self.order.iter().enumerate() {
            let part = &parts[index];
            self.inputs.push(FleetInput::new(slot as u32, part.input.axes()));
            let hop_speed = if part.input.hop {
                self.hops.get(&part.hull, request.world, request.dt)
            } else {
                0.0
            };
            self.slots.push(HoverSlotDrive {
                limits: part.hull.limits,
                climb: *part.hull.climb(),
                jump: part.input.jump,
                hop_speed,
            });
        }
        let shared_limits = HoverLimits::DEFAULT;
        let shared_climb = ClimbTuning::AIR_TIME;
        let plan = HoverDrivePlan {
            inputs: &self.inputs,
            world: request.world,
            limits: &shared_limits,
            climb: &shared_climb,
            slots: &self.slots,
            dt: request.dt,
        };
        let Some(seam) = self.seam.as_mut() else {
            return Err(HoverSeamError::BadHullShape("contact seam was not built".into()));
        };
        let report = seam.step_driven(floor, &plan);
        let mut bodies: Vec<HoverBody> = parts.iter().map(|p| p.body).collect();
        let fleet_bodies = seam.fleet().bodies();
        for (slot, &index) in self.order.iter().enumerate() {
            if let Some(body) = fleet_bodies.get(slot).copied() {
                parts[index].body = body;
                bodies[index] = body;
            }
        }
        let events = seam.contact_events();
        let state_hash = seam.state_hash_bits();
        Ok(ContactSim {
            contacts_applied: u32::try_from(report.contacts_applied).unwrap_or(u32::MAX),
            events,
            state_hash,
            hops: report.hops,
            jumps: report.jumps,
            recovered: report.fleet.recovered,
            skipped_obstacles: skipped,
            bodies,
        })
    }
}

fn membership_key(
    parts: &[ContactParticipant],
    order: &[usize],
    obstacles: &[DetHoverObstacle],
    fast: bool,
) -> MembershipKey {
    MembershipKey {
        fast,
        hulls: order
            .iter()
            .map(|&index| HullKey {
                id: parts[index].id,
                tie: parts[index].tie,
                fleet: parts[index].hull.fleet_hull(),
                shape: parts[index].shape.clone(),
            })
            .collect(),
        obstacles: obstacles.to_vec(),
    }
}

fn build_seam(
    parts: &[ContactParticipant],
    order: &[usize],
    obstacles: &[DetHoverObstacle],
    fast: bool,
) -> Result<HoverSeam, HoverSeamError> {
    let pairs = order
        .iter()
        .map(|&index| (parts[index].hull.fleet_hull(), parts[index].shape.clone()))
        .collect();
    let mut seam = HoverSeam::with_mode(fast, pairs)?;
    for (slot, &index) in order.iter().enumerate() {
        seam.push_hull_at((slot as u32) + 1, parts[index].body, slot as u32)?;
    }
    for obstacle in obstacles {
        seam.add_static_box(0x8000_0000 | obstacle.id, obstacle.centre, obstacle.half)?;
    }
    Ok(seam)
}

fn obstacle_ok(obstacle: &DetHoverObstacle) -> bool {
    obstacle.id < 0x8000_0000
        && obstacle.centre.iter().all(|v| v.is_finite())
        && obstacle.half.iter().all(|v| v.is_finite() && *v > 0.0)
}

fn valid_obstacles(obstacles: &[DetHoverObstacle]) -> (Vec<DetHoverObstacle>, u32) {
    let mut indexed: Vec<&DetHoverObstacle> = obstacles.iter().collect();
    indexed.sort_by(|a, b| {
        a.id.cmp(&b.id).then_with(|| {
            a.centre
                .map(f32::to_bits)
                .cmp(&b.centre.map(f32::to_bits))
                .then(a.half.map(f32::to_bits).cmp(&b.half.map(f32::to_bits)))
        })
    });
    let mut kept: Vec<DetHoverObstacle> = Vec::new();
    let mut skipped = 0_u32;
    for obstacle in indexed {
        if !obstacle_ok(obstacle) || kept.iter().any(|kept| kept.id == obstacle.id) {
            skipped = skipped.saturating_add(1);
            continue;
        }
        kept.push(*obstacle);
    }
    (kept, skipped)
}

/// Step `parts` for `request.steps` ticks on one seam.
///
/// Bodies are written back into `parts` and returned in that same input order. The seam steps in
/// ascending `(id, tie)` order. A membership change rebuilds the seam and drops queued push
/// reactions. `request.steps == 0` returns the input bodies and builds nothing.
pub fn simulate_hover_contacts<S: FloorSampler + ?Sized>(
    parts: &mut [ContactParticipant],
    floor: &S,
    request: &ContactSimRequest<'_>,
) -> Result<ContactSim, HoverSeamError> {
    if request.steps == 0 {
        return Ok(ContactSim::empty(parts));
    }
    let mut keep = ContactKeep::default();
    let mut total_hops = 0_u32;
    let mut total_jumps = 0_u32;
    let mut total_recovered = 0_u32;
    let mut last = ContactSim::empty(parts);
    for _ in 0..request.steps {
        last = keep.step(parts, floor, request)?;
        total_hops = total_hops.saturating_add(last.hops);
        total_jumps = total_jumps.saturating_add(last.jumps);
        total_recovered = total_recovered.saturating_add(last.recovered);
    }
    last.hops = total_hops;
    last.jumps = total_jumps;
    last.recovered = total_recovered;
    Ok(last)
}

type ContactRow<'a> = (
    Entity,
    &'a DetHoverId,
    &'a DetHoverHull,
    &'a DetHoverContact,
    &'a mut DetHoverState,
    &'a DetHoverInput,
);

type ContactHullFilter = (
    With<DetHoverHull>,
    Without<DetHoverSteppedExternally>,
    With<DetHoverContact>,
);

/// `FixedUpdate`, after [`super::step_det_hover_hulls`]: step every [`DetHoverContact`] hull on the
/// shared seam, in ascending [`DetHoverId`] order.
pub fn step_det_hover_contacts(
    config: Res<DetHoverConfig>,
    floor: Res<DetHoverFloor>,
    mut stats: ResMut<DetHoverStats>,
    mut contacts: ResMut<DetHoverContacts>,
    mut hulls: Query<ContactRow<'_>, ContactHullFilter>,
    obstacles: Query<&DetHoverObstacle>,
) {
    let _span = tracing::trace_span!("det_hover_contacts").entered();
    let dt = config.dt;
    if !(dt.is_finite() && dt > 0.0) {
        contacts.clear_tick();
        stats.contact_hulls = 0;
        stats.contact_events = 0;
        return;
    }
    let mut rows: Vec<(
        u64,
        u64,
        Entity,
        DetHoverHull,
        HoverHullShape,
        HoverBody,
        DetHoverInput,
    )> = Vec::new();
    for (entity, id, hull, contact, state, input) in &hulls {
        rows.push((
            id.0,
            entity.to_bits(),
            entity,
            *hull,
            contact.shape().clone(),
            state.0,
            *input,
        ));
    }
    rows.sort_unstable_by_key(|row| (row.0, row.1));
    let sampler: &(dyn FloorSampler + Send + Sync) = &*floor.0;
    let mut fallbacks: Vec<Entity> = Vec::new();
    let mut entities: Vec<Entity> = Vec::new();
    let mut parts: Vec<ContactParticipant> = Vec::new();
    for (id, tie, entity, hull, shape, body, input) in rows {
        if hull.validate().is_err() || shape.validate().is_err() {
            fallbacks.push(entity);
            continue;
        }
        entities.push(entity);
        parts.push(ContactParticipant {
            id,
            tie,
            hull,
            shape,
            body,
            input,
        });
    }
    let mut stepped = 0_u32;
    for entity in &fallbacks {
        if apply_tick(
            &mut hulls,
            *entity,
            sampler,
            &config.world,
            dt,
            &mut contacts.keep.hops,
            &mut stats,
        ) {
            stepped = stepped.saturating_add(1);
        }
    }
    if parts.is_empty() {
        contacts.keep.clear();
        contacts.clear_tick();
        stats.hulls = stats.hulls.saturating_add(stepped);
        stats.contact_hulls = 0;
        stats.contact_events = 0;
        return;
    }
    let obstacle_list: Vec<DetHoverObstacle> = obstacles.iter().copied().collect();
    let request = ContactSimRequest {
        obstacles: &obstacle_list,
        world: &config.world,
        dt,
        steps: 1,
        fast: false,
    };
    match contacts.keep.step(&mut parts, sampler, &request) {
        Ok(sim) => {
            for (entity, body) in entities.iter().zip(&sim.bodies) {
                if let Ok((_, _, _, _, mut state, _)) = hulls.get_mut(*entity) {
                    state.0 = *body;
                }
            }
            stats.recovered += u64::from(sim.recovered);
            stats.hops += u64::from(sim.hops);
            stats.jumps += u64::from(sim.jumps);
            let n = u32::try_from(entities.len()).unwrap_or(u32::MAX);
            stepped = stepped.saturating_add(n);
            stats.hulls = stats.hulls.saturating_add(stepped);
            stats.contact_hulls = n;
            stats.contact_events = u32::try_from(sim.events.len()).unwrap_or(u32::MAX);
            contacts.publish(&sim, n);
        }
        Err(error) => {
            for entity in &entities {
                if apply_tick(
                    &mut hulls,
                    *entity,
                    sampler,
                    &config.world,
                    dt,
                    &mut contacts.keep.hops,
                    &mut stats,
                ) {
                    stepped = stepped.saturating_add(1);
                }
            }
            stats.hulls = stats.hulls.saturating_add(stepped);
            stats.contact_hulls = 0;
            stats.contact_events = 0;
            contacts.fail(error.code());
        }
    }
}

fn apply_tick(
    hulls: &mut Query<ContactRow<'_>, ContactHullFilter>,
    entity: Entity,
    sampler: &(dyn FloorSampler + Send + Sync),
    world: &WorldPhysics,
    dt: f32,
    hops: &mut HopSpeedCache,
    stats: &mut DetHoverStats,
) -> bool {
    let Ok((_, _, hull, _, mut state, input)) = hulls.get_mut(entity) else {
        return false;
    };
    let speed = if input.hop { hops.get(hull, world, dt) } else { 0.0 };
    let tick = tick_hull(hull, &mut state.0, input, sampler, world, speed, dt);
    stats.recovered += u64::from(tick.recovered);
    stats.hops += u64::from(tick.hopped);
    stats.jumps += u64::from(tick.jumped);
    true
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use regia_detsim::hover::host::FlatFloor;
    use regia_detsim::tick::tick_dt;

    use regia_detsim::hover::WorldPhysics;
    use regia_detsim::hover::host::HoverBody;

    use super::*;
    use crate::det_hover::{
        DetHoverFloor, DetHoverHull, DetHoverId, DetHoverInput, DetHoverPlugin, DetHoverSet, DetHoverState,
        DetHoverStats, hop_speed, tick_hull,
    };

    const FRAME: Duration = Duration::from_nanos(16_666_667);

    /// Hop at tick 5, then jump at tick 200 once that hop has landed. Throttle holds the hull on
    /// the ground so a wall in front of it is met instead of cleared.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    enum Script {
        #[default]
        HopThenJump,
        Throttle,
    }

    fn script(which: Script, tick: u32) -> DetHoverInput {
        match which {
            Script::HopThenJump => DetHoverInput {
                throttle: 1.0,
                hop: tick == 5,
                jump: tick == 200,
                ..DetHoverInput::default()
            },
            Script::Throttle => DetHoverInput {
                throttle: 1.0,
                ..DetHoverInput::default()
            },
        }
    }

    #[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct Drive(Script);

    #[derive(Resource, Default)]
    struct Tick(u32);

    #[derive(Resource, Default)]
    struct BodyLog(Vec<String>);

    #[derive(Resource, Default)]
    struct PlainLog(Vec<String>);

    #[derive(Resource, Default)]
    struct SawContact(bool);

    fn drive(mut tick: ResMut<Tick>, motion: Res<Drive>, mut inputs: Query<&mut DetHoverInput>) {
        let input = script(motion.0, tick.0);
        for mut slot in &mut inputs {
            *slot = input;
        }
        tick.0 = tick.0.saturating_add(1);
    }

    fn record_contact(mut log: ResMut<BodyLog>, hulls: Query<&DetHoverState, With<DetHoverContact>>) {
        let mut lines: Vec<String> = hulls.iter().map(|state| format!("{:?}", state.0)).collect();
        lines.sort();
        log.0.push(lines.join("|"));
    }

    fn record_plain(mut log: ResMut<PlainLog>, hulls: Query<&DetHoverState, Without<DetHoverContact>>) {
        let mut lines: Vec<String> = hulls.iter().map(|state| format!("{:?}", state.0)).collect();
        lines.sort();
        log.0.push(lines.join("|"));
    }

    fn note_contacts(stats: Res<DetHoverStats>, mut saw: ResMut<SawContact>) {
        if stats.contact_events > 0 {
            saw.0 = true;
        }
    }

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins(DetHoverPlugin);
        app.insert_resource(DetHoverFloor::new(FlatFloor(0.0)));
        app.init_resource::<Drive>();
        app.init_resource::<Tick>();
        app.init_resource::<BodyLog>();
        app.init_resource::<PlainLog>();
        app.init_resource::<SawContact>();
        app.add_systems(FixedUpdate, drive.before(DetHoverSet::Step));
        app.add_systems(
            FixedUpdate,
            (record_contact, record_plain, note_contacts).after(DetHoverSet::Step),
        );
        app.insert_resource(TimeUpdateStrategy::ManualDuration(FRAME));
        app
    }

    fn pump(app: &mut App, ticks: u32) {
        for _ in 0..(ticks as usize).saturating_mul(8) {
            if app.world().resource::<Tick>().0 >= ticks {
                break;
            }
            app.update();
        }
        let got = app.world().resource::<Tick>().0;
        assert!(got >= ticks, "only {got} of {ticks} fixed ticks ran");
    }

    fn reference(hull: &DetHoverHull, ticks: u32, pos: [f32; 3], motion: Script) -> Vec<String> {
        let world = WorldPhysics::EARTH;
        let dt = tick_dt();
        let floor = FlatFloor(0.0);
        let mut body = HoverBody::at_rest(pos, 0.0, &hull.params);
        let mut log = Vec::new();
        for tick in 0..ticks {
            let input = script(motion, tick);
            let speed = if input.hop {
                hop_speed(hull, &world, dt)
            } else {
                0.0
            };
            tick_hull(hull, &mut body, &input, &floor, &world, speed, dt);
            log.push(format!("{body:?}"));
        }
        log
    }

    #[test]
    fn one_contact_hull_matches_tick_hull_including_hop_and_jump() {
        let hull = DetHoverHull::DEFAULT;
        let ticks = 240_u32;
        let expected = reference(&hull, ticks, [0.0, 0.0, 0.0], Script::HopThenJump);
        let mut app = app();
        app.world_mut().spawn((
            hull,
            DetHoverId(1),
            DetHoverState::at_rest([0.0, 0.0, 0.0], 0.0, &hull.params),
            DetHoverContact::footprint(&hull, 0.75, 1000.0),
        ));
        pump(&mut app, ticks);
        let log = &app.world().resource::<BodyLog>().0;
        assert!(log.len() >= ticks as usize, "contact log length {}", log.len());
        for (tick, line) in log.iter().take(ticks as usize).enumerate() {
            assert_eq!(line, &expected[tick], "tick {tick} diverged");
        }
        let stats = app.world().resource::<DetHoverStats>();
        assert!(stats.hops > 0, "the hop tick did not fire");
        assert!(stats.jumps > 0, "the jump tick did not fire");
        assert_eq!(stats.contact_hulls, 1);
        assert!(app.world().resource::<DetHoverContacts>().error().is_none());
    }

    #[test]
    fn two_contact_hulls_stay_separated() {
        let hull = DetHoverHull::DEFAULT.with_footprint(2.0, 1.0);
        let mut app = app();
        let spawn = |app: &mut App, id: u64, z: f32| -> Entity {
            app.world_mut()
                .spawn((
                    hull,
                    DetHoverId(id),
                    DetHoverState::at_rest([0.0, 0.0, z], 0.0, &hull.params),
                    DetHoverContact::footprint(&hull, 0.75, 1000.0),
                ))
                .id()
        };
        let a = spawn(&mut app, 1, 0.0);
        let b = spawn(&mut app, 2, 3.0);
        app.insert_resource(Drive(Script::Throttle));
        pump(&mut app, 60);
        let za = app.world().get::<DetHoverState>(a).expect("hull a").0.pos[2];
        let zb = app.world().get::<DetHoverState>(b).expect("hull b").0.pos[2];
        let gap = zb - za;
        assert!(gap >= 3.5, "centres closed to {gap}");
        assert!(app.world().resource::<SawContact>().0, "no contact events");
    }

    #[test]
    fn a_plain_hull_stays_on_tick_hull_beside_a_contact_hull() {
        let hull = DetHoverHull::DEFAULT;
        let ticks = 20_u32;
        let expected = reference(&hull, ticks, [0.0, 0.0, -40.0], Script::HopThenJump);
        let mut app = app();
        app.world_mut().spawn((
            hull,
            DetHoverId(1),
            DetHoverState::at_rest([0.0, 0.0, -40.0], 0.0, &hull.params),
        ));
        app.world_mut().spawn((
            hull,
            DetHoverId(2),
            DetHoverState::at_rest([0.0, 0.0, 0.0], 0.0, &hull.params),
            DetHoverContact::footprint(&hull, 0.75, 1000.0),
        ));
        pump(&mut app, ticks);
        let log = &app.world().resource::<PlainLog>().0;
        assert!(log.len() >= ticks as usize, "plain log length {}", log.len());
        for (tick, line) in log.iter().take(ticks as usize).enumerate() {
            assert_eq!(line, &expected[tick], "plain hull tick {tick} diverged");
        }
        assert_eq!(app.world().resource::<DetHoverStats>().contact_hulls, 1);
    }

    #[test]
    fn a_contact_hull_stops_at_a_static_box() {
        let hull = DetHoverHull::DEFAULT;
        let mut app = app();
        let entity = app
            .world_mut()
            .spawn((
                hull,
                DetHoverId(1),
                DetHoverState::at_rest([0.0, 0.0, 0.0], 0.0, &hull.params),
                DetHoverContact::footprint(&hull, 0.75, 1000.0),
            ))
            .id();
        app.world_mut().spawn(DetHoverObstacle {
            id: 1,
            centre: [0.0, 1.0, 6.0],
            half: [4.0, 2.0, 0.5],
        });
        app.insert_resource(Drive(Script::Throttle));
        pump(&mut app, 180);
        let z = app.world().get::<DetHoverState>(entity).expect("hull").0.pos[2];
        assert!(z < 5.0, "hull reached z={z} through the wall");
        assert!(
            app.world().resource::<SawContact>().0,
            "the wall produced no contact events"
        );
    }

    #[test]
    fn strict_and_fast_contact_scenes_hash_equal() {
        let hull = DetHoverHull::DEFAULT;
        let floor = FlatFloor(0.0);
        let world = WorldPhysics::EARTH;
        let mut parts = vec![ContactParticipant {
            id: 1,
            tie: 0,
            hull,
            shape: DetHoverContact::footprint(&hull, 0.75, 1000.0).shape,
            body: HoverBody::at_rest([0.0, 0.0, 0.0], 0.0, &hull.params),
            input: DetHoverInput {
                throttle: 1.0,
                ..DetHoverInput::default()
            },
        }];
        let mut fast_parts = parts.clone();
        let obstacles = [DetHoverObstacle {
            id: 7,
            centre: [0.0, 1.0, 8.0],
            half: [3.0, 2.0, 0.4],
        }];
        let run = |parts: &mut [ContactParticipant], fast: bool| {
            let request = ContactSimRequest {
                obstacles: &obstacles,
                world: &world,
                dt: tick_dt(),
                steps: 20,
                fast,
            };
            simulate_hover_contacts(parts, &floor, &request).expect("scene")
        };
        let strict = run(&mut parts, false);
        let fast = run(&mut fast_parts, true);
        assert_eq!(strict.state_hash, fast.state_hash);
        assert_ne!(strict.state_hash, 0);
        assert_eq!(format!("{:?}", strict.bodies), format!("{:?}", fast.bodies));
        println!("strict_fast_contact_hash={:016x}", strict.state_hash);
    }
}
