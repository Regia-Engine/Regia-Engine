// SPDX-License-Identifier: MPL-2.0
//! Air control and in-flight collisions for ballistic link crossings (ADR-11424, refined by
//! ADR-11915, `docs/specs/92-navmesh-offmesh.md` § 3.8).
//!
//! With [`NavAirControl::enabled`] and arcs on ([`super::NavCrowdConfig::link_arcs`]), a Jump or
//! Drop crossing is no longer a fixed parabola: from take-off the body is integrated one fixed step
//! at a time under gravity, a lateral input ([`NavCrowd::set_air_input`]) changes its horizontal
//! velocity, a wall face of the walkable surface or a standing agent stops its horizontal motion,
//! and the crossing ends where the body comes down on a polygon. With no input and nothing in the
//! way the body follows the arc and lands at its end. Fixed steps, closed-form kinematics and
//! deterministic polygon traversal only: two runs give the same digest.

use std::collections::BTreeSet;

use regia_core::math::Vec3;

use super::{CrowdAgentId, CrowdAgentState, NavCrowd, NavCrowdError, NavLinkEvent, NavLinkPhase};
use crate::mesh::{NavMesh, NavPoly};
use crate::query::find_nearest_on;

/// Height, metres, that a flight may sink below its take-off floor and still cross polygon borders
/// on that floor without a wall, when the mesh's agent has no positive `max_climb`.
const FLIGHT_SURFACE_TOLERANCE: f32 = 0.05;

/// Height tolerance for a tangent apex landing (a speed-limited jump whose apex equals the landing
/// polygon's height), metres: covers floating-point drift over the integrated flight steps.
const APEX_LANDING_TOLERANCE: f32 = 1e-3;

/// Maximum height difference between adjacent polygons treated as one continuous landing surface
/// when testing whether a rising flight clears a ledge (1 cm).
const SAME_HEIGHT_PORTAL_TOLERANCE: f32 = 0.01;

/// Squared XZ distance tolerance (1 mm) for points that fall on a polygon's half-open boundary edge.
const SURFACE_EDGE_TOLERANCE_SQ: f32 = 1e-6;

/// Whether `(x, z)` lies inside `poly` or within 1 mm of its boundary edge.
fn poly_contains_or_edge(poly: &NavPoly, x: f32, z: f32) -> bool {
    poly.contains_xz(x, z) || poly.distance_sq_xz(x, z) <= SURFACE_EDGE_TOLERANCE_SQ
}

/// Whether the flight entering `start_poly` clears its top surface: either this step descended
/// across `start_poly`'s top from above inside its XZ footprint, or the remaining rising ballistic
/// segment from `p1` with velocity `(vh.x, vy, vh.z)` under `gravity` reaches `start_poly`'s top
/// height inside `start_poly` or inside a polygon reached from it by same-height portals (heights
/// matching within `SAME_HEIGHT_PORTAL_TOLERANCE`).
fn ballistic_clears_surface(
    mesh: &NavMesh,
    start_poly: u32,
    p0: Vec3,
    p1: Vec3,
    vh: Vec3,
    vy: f32,
    gravity: f32,
) -> bool {
    let Some(poly) = mesh.polys.get(start_poly as usize) else {
        return false;
    };
    let top = poly.height();
    // A fast descending step that started above `top` and crossed downward through `top` inside
    // `poly`'s footprint lands on the top rather than hitting the side wall.
    if p0.y > top && top >= p1.y {
        let fall = p0.y - p1.y;
        if fall > 0.0 {
            let s = (p0.y - top) / fall;
            let cx = p0.x + (p1.x - p0.x) * s;
            let cz = p0.z + (p1.z - p0.z) * s;
            if poly_contains_or_edge(poly, cx, cz) {
                return true;
            }
        }
    }
    if vy <= 0.0 || gravity <= 0.0 {
        return false;
    }
    let apex = p1.y + (vy * vy) / (2.0 * gravity);
    if apex + APEX_LANDING_TOLERANCE < top {
        return false;
    }
    let disc = (vy * vy - 2.0 * gravity * (top - p1.y)).max(0.0).sqrt();
    let s_up = (vy - disc) / gravity;
    let s_down = (vy + disc) / gravity;
    let up_x = p1.x + vh.x * s_up;
    let up_z = p1.z + vh.z * s_up;
    let down_x = p1.x + vh.x * s_down;
    let down_z = p1.z + vh.z * s_down;
    if poly_contains_or_edge(poly, up_x, up_z) || poly_contains_or_edge(poly, down_x, down_z) {
        return true;
    }
    // Walk same-height portals only if at least one same-height polygon holds a crossing point.
    let mut targets = Vec::new();
    let mut scratch = Vec::new();
    for (x, z) in [(up_x, up_z), (down_x, down_z)] {
        mesh.candidate_polys(x, z, 1e-3, 1e-3, &mut scratch);
        for &q in &scratch {
            if mesh.polys.get(q as usize).is_some_and(|qp| {
                (qp.height() - top).abs() <= SAME_HEIGHT_PORTAL_TOLERANCE && poly_contains_or_edge(qp, x, z)
            }) && !targets.contains(&q)
            {
                targets.push(q);
            }
        }
    }
    if targets.is_empty() {
        return false;
    }
    let mut visited = BTreeSet::new();
    visited.insert(start_poly);
    let mut stack = vec![start_poly];
    while let Some(cur) = stack.pop() {
        let Some(cur_poly) = mesh.polys.get(cur as usize) else {
            continue;
        };
        for portal in &cur_poly.portals {
            let next = portal.neighbor;
            if !mesh
                .polys
                .get(next as usize)
                .is_some_and(|np| (np.height() - top).abs() <= SAME_HEIGHT_PORTAL_TOLERANCE)
            {
                continue;
            }
            if targets.contains(&next) {
                return true;
            }
            if visited.insert(next) {
                stack.push(next);
            }
        }
    }
    false
}

/// In-flight control of ballistic crossings (ADR-11424). Off by default, so a crowd without it
/// steps exactly as before; it acts only on crossings that have an arc
/// ([`super::NavCrowdConfig::link_arcs`] on, Jump and Drop links).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NavAirControl {
    /// Flights are integrated with input and collisions.
    pub enabled: bool,
    /// Horizontal acceleration at full input, m/s² (finite, `>= 0`; default 6).
    pub acceleration: f32,
    /// The horizontal speed input may reach, m/s (finite, `> 0`; default 6). A faster take-off
    /// keeps its own speed as the cap.
    pub max_speed: f32,
    /// A standing agent in the way stops the body (default true). Walls always do.
    pub collide_agents: bool,
    /// How far below the lower end of the link the body may fall before it is put on the nearest
    /// polygon (metres, finite, `> 0`; default 20).
    pub max_fall: f32,
}

impl Default for NavAirControl {
    fn default() -> Self {
        Self {
            enabled: false,
            acceleration: 6.0,
            max_speed: 6.0,
            collide_agents: true,
            max_fall: 20.0,
        }
    }
}

impl NavAirControl {
    /// Air control on, with the default acceleration, speed cap and fall limit.
    #[must_use]
    pub fn on() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    /// Whether every value is in range (`enabled` aside).
    pub fn is_valid(&self) -> bool {
        self.acceleration.is_finite()
            && self.acceleration >= 0.0
            && self.max_speed.is_finite()
            && self.max_speed > 0.0
            && self.max_fall.is_finite()
            && self.max_fall > 0.0
    }
}

/// What stopped a body's horizontal motion during a flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavFlightHit {
    /// The side of a walkable polygon whose top is above the body (a ledge face, a wall top).
    Wall,
    /// A standing agent's cylinder.
    Agent(CrowdAgentId),
}

impl NavFlightHit {
    /// The protocol name: `wall` or `agent`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Wall => "wall",
            Self::Agent(_) => "agent",
        }
    }
}

/// One body in flight under [`NavAirControl`] ([`super::CrowdAgent::flight`]). After its first
/// collision the body's horizontal velocity stays zero and the input is ignored until it lands.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NavFlight {
    /// Where the body is now.
    pub position: Vec3,
    /// Its velocity now (m/s).
    pub velocity: Vec3,
    /// Seconds since take-off.
    pub seconds: f32,
    /// Fixed steps since take-off (the first may be a part step).
    pub steps: u32,
    /// The lateral input of the last step (X and Z, length `<= 1`).
    pub input: Vec3,
    /// Collisions so far.
    pub collisions: u32,
    /// The last collision.
    pub last_hit: Option<NavFlightHit>,
    /// Gravity of the crossing's arc (m/s²).
    pub gravity: f32,
    /// The input speed cap of this flight: `max(max_speed, take-off horizontal speed)`.
    pub speed_cap: f32,
    /// The lowest height the body may reach before it is put back on the mesh.
    pub floor: f32,
}

/// The outcome of one integrated step.
enum FlightStep {
    /// Still in the air.
    Flying,
    /// Came down on `poly` at `point`.
    Landed { poly: Option<u32>, point: Vec3 },
}

/// Clamps an input to the XZ plane and to length 1; a non-finite input is refused.
pub(super) fn clamp_input(input: Vec3) -> Option<Vec3> {
    if !input.is_finite() {
        return None;
    }
    let flat = Vec3::new(input.x, 0.0, input.z);
    let len_sq = flat.length_squared();
    Some(if len_sq > 1.0 { flat / len_sq.sqrt() } else { flat })
}

impl NavCrowd {
    /// Changes air control (ADR-11424). The mode latches when each crossing starts: turning it on
    /// does not take over a crossing already under way on a fixed arc, and turning it off lets
    /// flights already under way finish under their own integration with no input. Errors: a value
    /// out of range.
    pub fn set_air_control(&mut self, air: NavAirControl) -> Result<(), NavCrowdError> {
        if !air.is_valid() {
            return Err(NavCrowdError::InvalidConfig(
                "air control needs a finite non-negative acceleration and a finite positive max_speed and max_fall",
            ));
        }
        self.air = air;
        Ok(())
    }

    /// The air control settings.
    pub fn air_control(&self) -> NavAirControl {
        self.air
    }

    /// Sets agent `id`'s lateral input for flights (X and Z; the length is clamped to 1, Y is
    /// ignored). It holds until changed and acts only while the agent is in the air under
    /// [`NavAirControl`]. Errors: an unknown agent or a non-finite input.
    pub fn set_air_input(&mut self, id: CrowdAgentId, input: Vec3) -> Result<(), NavCrowdError> {
        let input = clamp_input(input).ok_or(NavCrowdError::InvalidInput("air input must be finite"))?;
        let i = self.index_of(id).ok_or(NavCrowdError::UnknownAgent(id))?;
        self.agents[i].air_input = input;
        Ok(())
    }

    /// Flight collisions over the crowd's lifetime (walls and agents).
    pub fn flight_collisions(&self) -> u64 {
        self.flight_collisions
    }

    /// Moves agent `i` one step of an air-controlled crossing. Returns false when the crossing is
    /// not one (no arc, or air control was off when the crossing started): the caller steps it as
    /// before.
    pub(super) fn advance_flight(&mut self, mesh: &NavMesh, i: usize) -> bool {
        let air = self.air;
        let Some(mut t) = self.agents[i].traversal else {
            return false;
        };
        let Some(arc) = t.arc else {
            return false;
        };
        if !self.agents[i].air_traversal {
            return false;
        }
        let _span = tracing::trace_span!("nav_crowd_flight").entered();
        let dt = t.step_seconds;
        let mut flight = match self.agents[i].flight {
            Some(f) => f,
            None => {
                // The walk to the take-off point, on unstretched time. When the walk ends on an
                // exact step boundary (`elapsed == walk_seconds`), place the body at `arc.start`
                // and start flight integration on the next step instead of substituting a full `dt`.
                let elapsed = (t.steps + 1) as f32 * dt;
                if elapsed <= t.walk_seconds && t.walk_seconds > 0.0 {
                    t.steps = (t.steps + 1).min(t.total_steps.saturating_sub(1));
                    let agent = &mut self.agents[i];
                    agent.position = if elapsed >= t.walk_seconds {
                        arc.start
                    } else {
                        t.origin + (t.start - t.origin) * (elapsed / t.walk_seconds)
                    };
                    agent.traversal = Some(t);
                    return true;
                }
                let horizontal = Vec3::new(arc.takeoff_velocity.x, 0.0, arc.takeoff_velocity.z);
                NavFlight {
                    position: arc.start,
                    velocity: arc.takeoff_velocity,
                    seconds: 0.0,
                    steps: 0,
                    input: Vec3::ZERO,
                    collisions: 0,
                    last_hit: None,
                    gravity: arc.gravity,
                    speed_cap: air.max_speed.max(horizontal.length()),
                    floor: arc.start.y.min(arc.end.y) - air.max_fall,
                }
            }
        };
        // The first flight step covers only what the walk left of it; a zero remainder places the
        // body at `arc.start` and starts integrating on the next step rather than substituting `dt`.
        let h = if flight.steps == 0 {
            let rem = ((t.steps + 1) as f32 * dt - t.walk_seconds).clamp(0.0, dt);
            if rem <= 0.0 {
                t.steps = (t.steps + 1).min(t.total_steps.saturating_sub(1));
                let agent = &mut self.agents[i];
                agent.position = arc.start;
                agent.traversal = Some(t);
                return true;
            }
            rem
        } else {
            dt
        };
        flight.input = if air.enabled {
            self.agents[i].air_input
        } else {
            Vec3::ZERO
        };
        let outcome = self.integrate_flight(mesh, i, &mut flight, h, arc.start.y);
        t.steps = (t.steps + 1).min(t.total_steps);
        let agent = &mut self.agents[i];
        match outcome {
            FlightStep::Flying => {
                agent.position = flight.position;
                agent.velocity = flight.velocity;
                agent.flight = Some(flight);
                agent.traversal = Some(t);
            }
            FlightStep::Landed { poly, point } => {
                let planned = agent.corridor.first().copied();
                let off_plan = poly.is_none() || poly != planned || flight.collisions > 0;
                agent.position = point;
                agent.velocity = Vec3::ZERO;
                agent.flight = None;
                agent.traversal = None;
                agent.air_traversal = false;
                agent.walls_valid = false;
                if off_plan {
                    if let Some(p) = poly {
                        agent.corridor.clear();
                        agent.corridor.push(p);
                    }
                    agent.corners.clear();
                    agent.needs_replan = true;
                }
                let id = agent.id;
                if self.link_holders.get(&t.link) == Some(&id) {
                    self.link_holders.remove(&t.link);
                }
                let agent = &mut self.agents[i];
                agent.state = if agent.target.is_some() {
                    CrowdAgentState::Walking
                } else {
                    agent.corridor.truncate(1);
                    CrowdAgentState::Idle
                };
                self.stats.link_traversals += 1;
                self.link_events.push(NavLinkEvent {
                    agent: id,
                    link: t.link,
                    user_id: t.user_id,
                    kind: t.kind,
                    phase: NavLinkPhase::Finished,
                    position: point,
                });
            }
        }
        true
    }

    /// One step of `h` seconds for agent `i`'s body: input, gravity, collisions, landing.
    /// `takeoff_y` is the height of the arc's start point.
    fn integrate_flight(
        &mut self,
        mesh: &NavMesh,
        i: usize,
        flight: &mut NavFlight,
        h: f32,
        takeoff_y: f32,
    ) -> FlightStep {
        let air = self.air;
        let g = flight.gravity;
        let p0 = flight.position;
        let v0 = flight.velocity;
        // Horizontal: constant acceleration over the step, then the speed cap (exact for a
        // constant input; with no input the horizontal velocity does not change). A body that
        // has hit something is stopped for the rest of the flight: it only falls.
        if flight.collisions > 0 {
            flight.input = Vec3::ZERO;
        }
        let a = flight.input * air.acceleration;
        let mut vh = Vec3::new(v0.x + a.x * h, 0.0, v0.z + a.z * h);
        let speed_sq = vh.length_squared();
        if speed_sq > flight.speed_cap * flight.speed_cap {
            vh *= flight.speed_cap / speed_sq.sqrt();
        }
        let mut p1 = Vec3::new(
            p0.x + (v0.x + vh.x) * 0.5 * h,
            p0.y + v0.y * h - 0.5 * g * h * h,
            p0.z + (v0.z + vh.z) * 0.5 * h,
        );
        let vy = v0.y - g * h;
        // Entering a footprint below its top is a wall unless the step lands on that top or the
        // rising arc clears it (`ballistic_clears_surface`). The match is strict: a top within
        // `max_climb` above the body is not a step-up, because the descending landing test only
        // lands on tops the step crossed, so treating it as walkable would let the body fall
        // inside the footprint (a low overhang over the landing point, or a re-entry from below).
        // The one exception is the take-off floor: a level drop starts with no vertical speed, so
        // it is just below that floor's height when it crosses a polygon border on it.
        let climb = if mesh.config.agent.max_climb > 0.0 {
            mesh.config.agent.max_climb
        } else {
            FLIGHT_SURFACE_TOLERANCE
        };
        let solid_above = |top: f32| {
            let takeoff_floor =
                (top - takeoff_y).abs() <= SAME_HEIGHT_PORTAL_TOLERANCE && top <= p1.y + climb;
            top > p1.y + APEX_LANDING_TOLERANCE && !takeoff_floor
        };
        let (radius, height, id) = {
            let a = &self.agents[i];
            (a.params.radius, a.params.height, a.id)
        };
        let mut hit = None;
        if air.collide_agents {
            hit = self.agents.iter().find_map(|other| {
                if other.id == id || other.traversal.is_some() || other.parked() {
                    return None;
                }
                let reach = radius + other.params.radius;
                let (dx, dz) = (p1.x - other.position.x, p1.z - other.position.z);
                let overlap_y =
                    p1.y < other.position.y + other.params.height && other.position.y < p1.y + height;
                (dx * dx + dz * dz < reach * reach && overlap_y).then_some(NavFlightHit::Agent(other.id))
            });
        }
        let mut candidates = Vec::new();
        if hit.is_none() {
            mesh.candidate_polys(p1.x, p1.z, 0.0, 0.0, &mut candidates);
            let wall = candidates.iter().any(|&p| {
                mesh.polys.get(p as usize).is_some_and(|poly| {
                    poly.contains_xz(p1.x, p1.z)
                        && !poly.contains_xz(p0.x, p0.z)
                        && solid_above(poly.height())
                        && !ballistic_clears_surface(mesh, p, p0, p1, vh, vy, g)
                })
            });
            if wall {
                hit = Some(NavFlightHit::Wall);
            }
        }
        if let Some(hit) = hit {
            // The body stops where it was and falls.
            p1.x = p0.x;
            p1.z = p0.z;
            vh = Vec3::ZERO;
            flight.collisions += 1;
            flight.last_hit = Some(hit);
            self.flight_collisions += 1;
        }
        flight.steps += 1;
        flight.seconds += h;
        flight.position = p1;
        flight.velocity = Vec3::new(vh.x, vy, vh.z);
        if vy > 0.0 {
            return FlightStep::Flying;
        }
        // Coming down: the highest polygon top the body passed through this step. On the step that
        // crosses the apex (`v0.y > 0` and `vy <= 0`), include a surface reached at the apex (a
        // speed-limited upward jump whose apex equals the landing height). Purely descending steps
        // (`v0.y <= 0`) keep the strict `top < p0.y` test so a drop does not re-land on its
        // take-off polygon.
        let apex_step = v0.y > 0.0 && g > 0.0;
        let y_hi = if apex_step {
            p0.y + (v0.y * v0.y) / (2.0 * g)
        } else {
            p0.y
        };
        candidates.clear();
        mesh.candidate_polys(p1.x, p1.z, 0.0, 0.0, &mut candidates);
        let mut best: Option<(u32, f32)> = None;
        for &p in &candidates {
            let Some(poly) = mesh.polys.get(p as usize) else {
                continue;
            };
            let top = poly.height();
            let crossed = if apex_step {
                top <= y_hi + APEX_LANDING_TOLERANCE && top >= p1.y
            } else {
                top < p0.y && top >= p1.y
            };
            if poly.contains_xz(p1.x, p1.z) && crossed && best.is_none_or(|(_, b)| top > b) {
                best = Some((p, top));
            }
        }
        if let Some((poly, top)) = best {
            // Where the step crossed the top, along the step.
            let s = if apex_step {
                let t_peak = (v0.y / g).clamp(0.0, h);
                let t_cross = (t_peak + (2.0 * (y_hi - top).max(0.0) / g).sqrt()).clamp(0.0, h);
                if h > 0.0 { t_cross / h } else { 1.0 }
            } else {
                let fall = p0.y - p1.y;
                if fall > 0.0 { (p0.y - top) / fall } else { 1.0 }
            };
            let point = Vec3::new(p0.x + (p1.x - p0.x) * s, top, p0.z + (p1.z - p0.z) * s);
            return FlightStep::Landed {
                poly: Some(poly),
                point,
            };
        }
        if p1.y < flight.floor || flight.steps >= super::MAX_LINK_TRAVERSAL_STEPS {
            // Fell past every surface: back on the nearest polygon.
            let extents = Vec3::new(air.max_fall, air.max_fall * 2.0, air.max_fall);
            return match find_nearest_on(mesh, p1, extents) {
                Some((poly, point)) => FlightStep::Landed {
                    poly: Some(poly),
                    point,
                },
                None => FlightStep::Landed {
                    poly: None,
                    point: p1,
                },
            };
        }
        FlightStep::Flying
    }
}
