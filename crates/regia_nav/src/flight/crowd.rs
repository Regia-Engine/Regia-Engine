// SPDX-License-Identifier: MPL-2.0
//! 3D flying-agent crowd steering, 3D ORCA local avoidance, flat zero-allocation spatial grid,
//! and hover/landing hand-off with [`NavCrowd`] (ADR-17305).

use regia_app::prelude::*;
use regia_core::math::Vec3;
use thiserror::Error;

use super::handoff::{
    FlightHandoffLink, MAX_FLIGHT_HANDOFF_LINKS, ResolvedHandoffLink, resolve_handoff_links,
};
use super::orca3d::{Orca3dPlane, Orca3dScratch, orca_velocity_3d_with_scratch};
use super::{FlightQueryConstraints, FlightRoute, FlightTileCache};
use crate::crowd::{CrowdAgentId, CrowdAgentParams, NavCrowd, NavCrowdStep};
use crate::det::flight::FlightScratch;
use crate::det::layers::mm;
use crate::mesh::NavMesh;
use crate::query::find_nearest_on;

/// Maximum flying agents in one [`FlightCrowd`].
pub const MAX_FLIGHT_CROWD_AGENTS: usize = 65_536;

/// Maximum 3D neighbors considered per flyer for 3D ORCA avoidance.
pub const MAX_FLIGHT_NEIGHBOURS: usize = 8;

/// Hash table buckets for the flat zero-allocation 3D spatial grid (power of two).
const SPATIAL_BUCKETS: usize = 4096;
const SPATIAL_MASK: usize = SPATIAL_BUCKETS - 1;

/// Cells to each side a neighbor query always walks. A range over more cells walks them only while that is
/// less work than looking at every flyer.
const NEAR_CELL_REACH: f32 = 4.0;

/// Identifier of one agent in a [`FlightCrowd`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FlightAgentId(pub u64);

impl std::fmt::Display for FlightAgentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Movement and 3D avoidance parameters for one flying agent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlightAgentParams {
    /// 3D collision sphere radius (metres, `> 0`; default 0.5).
    pub radius: f32,
    /// Maximum 3D flight speed (m/s, `>= 0`; default 12.0).
    pub max_speed: f32,
    /// Maximum 3D acceleration (m/s², `>= 0`; default 20.0).
    pub max_acceleration: f32,
    /// Distance within which neighboring flyers are considered for 3D ORCA (metres, `> 0`;
    /// default 12.0).
    pub neighbor_range: f32,
    /// ORCA lookahead time horizon (seconds, `> 0`; default 2.0).
    pub time_horizon: f32,
    /// Enable 3D ORCA avoidance against neighboring flyers.
    pub avoidance: bool,
    /// Enable voxel wall repulsion planes from the octree when near obstacles.
    pub avoid_walls: bool,
    /// Vertical climb/descent speed during take-off and landing transitions (m/s, `> 0`;
    /// default 4.0).
    pub handoff_speed: f32,
    /// Ground agent parameters used when handing this flyer off to a [`NavCrowd`] upon landing.
    pub ground_params: CrowdAgentParams,
}

impl Default for FlightAgentParams {
    fn default() -> Self {
        Self {
            radius: 0.5,
            max_speed: 12.0,
            max_acceleration: 20.0,
            neighbor_range: 12.0,
            time_horizon: 2.0,
            avoidance: true,
            avoid_walls: true,
            handoff_speed: 4.0,
            ground_params: CrowdAgentParams::default(),
        }
    }
}

impl FlightAgentParams {
    /// Validates every movement parameter.
    pub fn validate(&self) -> Result<(), FlightCrowdError> {
        let vals = [
            self.radius,
            self.max_speed,
            self.max_acceleration,
            self.neighbor_range,
            self.time_horizon,
            self.handoff_speed,
        ];
        if !vals.iter().all(|v| v.is_finite()) {
            return Err(FlightCrowdError::InvalidParams(
                "all flight agent parameters must be finite",
            ));
        }
        if self.radius <= 0.0 || self.neighbor_range <= 0.0 || self.time_horizon <= 0.0 {
            return Err(FlightCrowdError::InvalidParams(
                "radius, neighbor_range, and time_horizon must be positive",
            ));
        }
        if self.max_speed < 0.0 || self.max_acceleration < 0.0 || self.handoff_speed <= 0.0 {
            return Err(FlightCrowdError::InvalidParams(
                "max_speed and max_acceleration must be non-negative and handoff_speed positive",
            ));
        }
        // Landing hands these to the ground crowd, which would refuse them for good.
        if self.ground_params.validate().is_err() {
            return Err(FlightCrowdError::InvalidParams(
                "ground_params must be valid ground crowd agent parameters",
            ));
        }
        Ok(())
    }
}

/// Configuration of a [`FlightCrowd`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlightCrowdConfig {
    /// Fixed simulation step in seconds (`0 < dt <= 1`; default `1 / 60`).
    pub step_seconds: f32,
    /// Maximum flying agents (`1..=MAX_FLIGHT_CROWD_AGENTS`; default 1024).
    pub max_agents: usize,
    /// Spatial grid cell size in metres (default 6.0).
    pub grid_cell_size: f32,
    /// Distance within which a waypoint is considered reached (metres, `> 0`; default 1.0).
    pub waypoint_tolerance: f32,
    /// Arrival distance to final 3D goal (metres, `> 0`; default 0.75).
    pub arrival_tolerance: f32,
    /// Optional global altitude floor (metres) enforced by 3D ORCA planes.
    pub min_altitude: Option<f32>,
    /// Optional global altitude ceiling (metres) enforced by 3D ORCA planes.
    pub max_altitude: Option<f32>,
}

impl Default for FlightCrowdConfig {
    fn default() -> Self {
        Self {
            step_seconds: 1.0 / 60.0,
            max_agents: 1024,
            grid_cell_size: 6.0,
            waypoint_tolerance: 1.0,
            arrival_tolerance: 0.75,
            min_altitude: None,
            max_altitude: None,
        }
    }
}

impl FlightCrowdConfig {
    /// Validates crowd configuration.
    pub fn validate(&self) -> Result<(), FlightCrowdError> {
        if !(self.step_seconds.is_finite() && self.step_seconds > 0.0 && self.step_seconds <= 1.0) {
            return Err(FlightCrowdError::InvalidConfig(
                "step_seconds must be within (0, 1]",
            ));
        }
        if self.max_agents == 0 || self.max_agents > MAX_FLIGHT_CROWD_AGENTS {
            return Err(FlightCrowdError::InvalidConfig(
                "max_agents must be within 1..=65536",
            ));
        }
        if !(self.grid_cell_size.is_finite() && self.grid_cell_size > 0.0) {
            return Err(FlightCrowdError::InvalidConfig(
                "grid_cell_size must be finite and positive",
            ));
        }
        if !(self.waypoint_tolerance.is_finite()
            && self.waypoint_tolerance > 0.0
            && self.arrival_tolerance.is_finite()
            && self.arrival_tolerance > 0.0)
        {
            return Err(FlightCrowdError::InvalidConfig(
                "waypoint_tolerance and arrival_tolerance must be finite and positive",
            ));
        }
        if let (Some(lo), Some(hi)) = (self.min_altitude, self.max_altitude)
            && (!(lo.is_finite() && hi.is_finite()) || lo > hi)
        {
            return Err(FlightCrowdError::InvalidConfig(
                "min_altitude and max_altitude must be finite with min <= max",
            ));
        }
        Ok(())
    }
}

/// Errors returned by [`FlightCrowd`] operations.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum FlightCrowdError {
    /// Invalid crowd configuration.
    #[error("invalid flight crowd config: {0}")]
    InvalidConfig(&'static str),
    /// Invalid agent parameters.
    #[error("invalid flight agent params: {0}")]
    InvalidParams(&'static str),
    /// Non-finite position or target.
    #[error("invalid flight position: {0}")]
    InvalidPosition(&'static str),
    /// Crowd is at `max_agents`.
    #[error("flight crowd reached its max_agents capacity")]
    CrowdFull,
    /// No flyer has this id.
    #[error("unknown flight agent {0}")]
    UnknownAgent(FlightAgentId),
    /// Take-off or landing hand-off could not find a clear corridor or ground surface.
    #[error("flight hand-off failed: {0}")]
    HandoffFailed(&'static str),
}

impl FlightCrowdError {
    /// Stable lowercase reason code for the agent protocol.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidConfig(_) => "nav_flight_invalid_crowd_config",
            Self::InvalidParams(_) => "nav_flight_invalid_agent_params",
            Self::InvalidPosition(_) => "nav_flight_invalid_position",
            Self::CrowdFull => "nav_flight_crowd_full",
            Self::UnknownAgent(_) => "nav_flight_unknown_agent",
            Self::HandoffFailed(_) => "nav_flight_handoff_failed",
        }
    }
}

/// Current flight state of one agent in a [`FlightCrowd`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlightAgentState {
    /// Hovering in place with no active destination.
    Idle,
    /// Following 3D waypoints with 3D ORCA avoidance.
    Flying,
    /// Reached its 3D target and hovering.
    Arrived,
    /// No valid 3D route was found.
    NoPath,
    /// Ascending vertically from a ground navmesh surface to a volumetric hover point.
    TakingOff,
    /// Descending from a volumetric hover point onto a ground navmesh surface, or waiting on that surface
    /// while the ground [`NavCrowd`] cannot take the agent. Each step tries the hand-off again.
    Landing,
    /// Completed landing and handed off to a ground [`NavCrowd`], or landed in a crowd stepped without one.
    Landed,
}

impl FlightAgentState {
    /// Stable lowercase protocol name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Flying => "flying",
            Self::Arrived => "arrived",
            Self::NoPath => "no_path",
            Self::TakingOff => "taking_off",
            Self::Landing => "landing",
            Self::Landed => "landed",
        }
    }
}

/// Lifecycle phase of a surface↔volume hand-off event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlightHandoffPhase {
    /// Ground agent left `NavCrowd` and began ascending to its hover point.
    TakeoffStarted,
    /// Flyer reached its hover point and entered volumetric flight.
    TakeoffCompleted,
    /// Flyer reached the hover point above a landing pad and began descending.
    LandingStarted,
    /// Flyer touched down on the navmesh and was handed off to `NavCrowd`.
    Landed,
}

impl FlightHandoffPhase {
    /// Stable lowercase protocol name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::TakeoffStarted => "takeoff_started",
            Self::TakeoffCompleted => "takeoff_completed",
            Self::LandingStarted => "landing_started",
            Self::Landed => "landed",
        }
    }
}

/// Event emitted when a flyer takes off from or lands onto a ground [`NavMesh`] / [`NavCrowd`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlightHandoffEvent {
    /// Flying agent id.
    pub flight_agent: FlightAgentId,
    /// Associated ground crowd agent id (if taken off from or handed to [`NavCrowd`]).
    pub ground_agent: Option<CrowdAgentId>,
    /// Transition phase.
    pub phase: FlightHandoffPhase,
    /// World position at the transition.
    pub position: Vec3,
}

/// Pending landing request attached to a flyer.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PendingLanding {
    hover_pos: Vec3,
    surface_pos: Vec3,
    /// The straight way down from where the flyer arrived is blocked: line up on `hover_pos` first.
    via_hover: bool,
}

/// Whether the straight move `from..to` of a hand-off at the ground point `surface` enters a solid.
///
/// The ground buries `surface` in its own inflated voxels, so occupied voxels that reach the surface without
/// a gap are contact and stay passable, as does everything within the flight radius plus one voxel of it.
/// Any occupied voxel past a free one is an obstacle. `from`, `to` and `surface` lie on one line.
fn handoff_blocked(cache: &FlightTileCache, from: Vec3, to: Vec3, surface: Vec3) -> bool {
    if cache.tile_count() == 0 {
        return false;
    }
    let voxel = cache.params().voxel_size_mm as f32 * 0.001;
    let contact = cache.params().agent_radius_mm as f32 * 0.001 + voxel;
    let samples = |a: Vec3, b: Vec3| {
        let n = ((b - a).length() / (voxel * 0.25)).ceil().clamp(1.0, 65_536.0) as u32;
        (1..=n).map(move |k| a + (b - a) * (k as f32 / n as f32))
    };
    let solid = |p: Vec3| (p - surface).length() > contact && !cache.is_point_free(p);
    // Nearly every step of a hand-off crosses free voxels only.
    if !samples(from, to).any(solid) {
        return false;
    }
    let (near, far) = if (from - surface).length_squared() <= (to - surface).length_squared() {
        (from, to)
    } else {
        (to, from)
    };
    let near = (near - surface).length();
    let mut left_the_ground = false;
    for p in samples(surface, far) {
        let height = (p - surface).length();
        if height <= contact {
            continue;
        }
        if cache.is_point_free(p) {
            left_the_ground = true;
        } else if left_the_ground && height >= near {
            return true;
        }
    }
    false
}

/// Where a step hands finished landings.
enum LandingGround<'a> {
    /// The caller runs no ground crowd: a landing ends as [`FlightAgentState::Landed`] with no ground agent.
    Unused,
    /// A ground crowd exists but has no navmesh this step, so finished landings wait.
    NotReady,
    /// Finished landings join this crowd on this mesh.
    Ready(&'a mut NavCrowd, &'a NavMesh),
}

/// One flying agent inside [`FlightCrowd`].
#[derive(Debug, Clone)]
pub struct FlightAgent {
    id: FlightAgentId,
    position: Vec3,
    velocity: Vec3,
    params: FlightAgentParams,
    state: FlightAgentState,
    waypoints: Vec<Vec3>,
    waypoint_index: usize,
    target: Option<Vec3>,
    takeoff_hover: Option<Vec3>,
    /// Ground point the running take-off left from.
    takeoff_surface: Option<Vec3>,
    pending_landing: Option<PendingLanding>,
    /// When `true`, reaching the end of the path automatically initiates landing descent.
    land_on_arrival: bool,
    handed_ground_id: Option<CrowdAgentId>,
}

impl FlightAgent {
    /// Agent identifier.
    #[inline]
    pub const fn id(&self) -> FlightAgentId {
        self.id
    }

    /// Current 3D world position.
    #[inline]
    pub const fn position(&self) -> Vec3 {
        self.position
    }

    /// Current 3D velocity (m/s).
    #[inline]
    pub const fn velocity(&self) -> Vec3 {
        self.velocity
    }

    /// Movement parameters.
    #[inline]
    pub const fn params(&self) -> &FlightAgentParams {
        &self.params
    }

    /// Current state.
    #[inline]
    pub const fn state(&self) -> FlightAgentState {
        self.state
    }

    /// Active 3D waypoints.
    #[inline]
    pub fn waypoints(&self) -> &[Vec3] {
        &self.waypoints
    }

    /// Active target position, if any.
    #[inline]
    pub const fn target(&self) -> Option<Vec3> {
        self.target
    }

    /// Ground crowd agent id produced when this flyer landed, if any.
    #[inline]
    pub const fn ground_agent(&self) -> Option<CrowdAgentId> {
        self.handed_ground_id
    }
}

/// Cumulative runtime counters for [`FlightCrowd`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FlightCrowdStats {
    /// Fixed steps executed.
    pub steps: u64,
    /// Total 3D ORCA solves executed.
    pub orca_solves: u64,
    /// Total take-off transitions completed.
    pub takeoffs: u64,
    /// Total landing hand-offs completed.
    pub landings: u64,
}

/// Flat zero-allocation 3D spatial hash grid for O(1) neighbor lookup among flyers.
#[derive(Debug, Clone)]
struct SpatialGrid3d {
    inv_cell: f32,
    stamp: u32,
    heads: Vec<u32>,
    stamps: Vec<u32>,
    next: Vec<u32>,
    cells: Vec<[i32; 3]>,
}

impl SpatialGrid3d {
    fn new(cell_size: f32, capacity: usize) -> Self {
        Self {
            inv_cell: 1.0 / cell_size.max(0.1),
            stamp: 1,
            heads: vec![u32::MAX; SPATIAL_BUCKETS],
            stamps: vec![0; SPATIAL_BUCKETS],
            next: Vec::with_capacity(capacity),
            cells: Vec::with_capacity(capacity),
        }
    }

    #[inline]
    fn cell_of(&self, p: Vec3) -> [i32; 3] {
        [
            (p.x * self.inv_cell).floor() as i32,
            (p.y * self.inv_cell).floor() as i32,
            (p.z * self.inv_cell).floor() as i32,
        ]
    }

    #[inline]
    fn hash_cell(c: [i32; 3]) -> usize {
        let h = (c[0] as u32).wrapping_mul(73_856_093)
            ^ (c[1] as u32).wrapping_mul(19_349_663)
            ^ (c[2] as u32).wrapping_mul(83_492_791);
        (h as usize) & SPATIAL_MASK
    }

    fn rebuild(&mut self, agents: &[FlightAgent]) {
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            self.stamps.fill(0);
            self.stamp = 1;
        }
        self.next.clear();
        self.cells.clear();
        for (idx, agent) in agents.iter().enumerate() {
            let c = self.cell_of(agent.position);
            self.cells.push(c);
            if agent.state == FlightAgentState::Landed {
                self.next.push(u32::MAX);
                continue;
            }
            let b = Self::hash_cell(c);
            let prev = if self.stamps[b] == self.stamp {
                self.heads[b]
            } else {
                self.stamps[b] = self.stamp;
                u32::MAX
            };
            self.next.push(prev);
            self.heads[b] = idx as u32;
        }
    }

    /// Collects up to `MAX_FLIGHT_NEIGHBOURS` closest active neighbors within `range` of `self_idx`
    /// into `out`, sorted deterministically by `(dist_sq, agent_id)`. Zero heap allocations.
    fn collect_neighbors(
        &self,
        agents: &[FlightAgent],
        self_idx: usize,
        range: f32,
        out: &mut Vec<(Vec3, Vec3, f32)>,
    ) {
        out.clear();
        let pos = agents[self_idx].position;
        let range_sq = range * range;
        let reach = (range * self.inv_cell).ceil().max(1.0);
        let center = self.cells[self_idx];

        // Fixed stack insertion buffer: zero allocations.
        let mut best: [(f32, u64, usize); MAX_FLIGHT_NEIGHBOURS] =
            [(f32::INFINITY, u64::MAX, usize::MAX); MAX_FLIGHT_NEIGHBOURS];
        let mut count = 0usize;
        // Keeps the closest flyers sorted ascending by (d2, id), so the visiting order does not matter.
        let mut consider = |j: usize| {
            let other = &agents[j];
            let d2 = (other.position - pos).length_squared();
            if d2 > range_sq {
                return;
            }
            let key = (d2, other.id.0, j);
            if count < MAX_FLIGHT_NEIGHBOURS {
                best[count] = key;
                count += 1;
            } else if cmp_neighbor(key, best[MAX_FLIGHT_NEIGHBOURS - 1]) {
                best[MAX_FLIGHT_NEIGHBOURS - 1] = key;
            } else {
                return;
            }
            let mut k = count - 1;
            while k > 0 && cmp_neighbor(best[k], best[k - 1]) {
                best.swap(k, k - 1);
                k -= 1;
            }
        };

        if reach > NEAR_CELL_REACH && (2.0 * reach + 1.0).powi(3) > agents.len() as f32 {
            for (j, other) in agents.iter().enumerate() {
                if j != self_idx && other.state != FlightAgentState::Landed {
                    consider(j);
                }
            }
        } else {
            let cell_reach = reach as i32;
            for dz in -cell_reach..=cell_reach {
                for dy in -cell_reach..=cell_reach {
                    for dx in -cell_reach..=cell_reach {
                        // Positions past the index range share the outermost cell. Nothing lies beyond it.
                        let (Some(cx), Some(cy), Some(cz)) = (
                            center[0].checked_add(dx),
                            center[1].checked_add(dy),
                            center[2].checked_add(dz),
                        ) else {
                            continue;
                        };
                        let c = [cx, cy, cz];
                        let b = Self::hash_cell(c);
                        if self.stamps[b] != self.stamp {
                            continue;
                        }
                        let mut cur = self.heads[b];
                        while cur != u32::MAX {
                            let j = cur as usize;
                            cur = self.next[j];
                            if j != self_idx && self.cells[j] == c {
                                consider(j);
                            }
                        }
                    }
                }
            }
        }

        for &(_, _, j) in &best[..count] {
            let other = &agents[j];
            out.push((other.position, other.velocity, other.params.radius));
        }
    }
}

#[inline]
fn cmp_neighbor(a: (f32, u64, usize), b: (f32, u64, usize)) -> bool {
    a.0 < b.0 || (a.0 == b.0 && a.1 < b.1)
}

/// Deterministic 3D flying-agent crowd with follow-path steering, 3D ORCA local avoidance, and
/// take-off/landing hand-off to [`NavCrowd`] (ADR-17305).
#[derive(Resource, Debug, Clone)]
pub struct FlightCrowd {
    config: FlightCrowdConfig,
    next_id: u64,
    agents: Vec<FlightAgent>,
    handoff_links: Vec<FlightHandoffLink>,
    handoff_events: Vec<FlightHandoffEvent>,
    stats: FlightCrowdStats,
    // Reusable per-step buffers (zero steady-state allocations).
    grid: SpatialGrid3d,
    orca_scratch: Orca3dScratch,
    neighbors_buf: Vec<(Vec3, Vec3, f32)>,
    wall_planes_buf: Vec<Orca3dPlane>,
    planned_velocities: Vec<Vec3>,
    query_scratch: FlightScratch,
}

impl Default for FlightCrowd {
    fn default() -> Self {
        let config = FlightCrowdConfig::default();
        let cap = config.max_agents.min(1024);
        Self {
            config,
            next_id: 1,
            agents: Vec::with_capacity(cap),
            handoff_links: Vec::new(),
            handoff_events: Vec::with_capacity(32),
            stats: FlightCrowdStats::default(),
            grid: SpatialGrid3d::new(config.grid_cell_size, cap),
            orca_scratch: Orca3dScratch::with_capacity(MAX_FLIGHT_NEIGHBOURS + 12),
            neighbors_buf: Vec::with_capacity(MAX_FLIGHT_NEIGHBOURS),
            wall_planes_buf: Vec::with_capacity(12),
            planned_velocities: Vec::with_capacity(cap),
            query_scratch: FlightScratch::with_capacity(512),
        }
    }
}

impl FlightCrowd {
    /// Creates a new flying crowd with validated `config`.
    pub fn new(config: FlightCrowdConfig) -> Result<Self, FlightCrowdError> {
        config.validate()?;
        let cap = config.max_agents.min(1024);
        Ok(Self {
            config,
            next_id: 1,
            agents: Vec::with_capacity(cap),
            handoff_links: Vec::new(),
            handoff_events: Vec::with_capacity(32),
            stats: FlightCrowdStats::default(),
            grid: SpatialGrid3d::new(config.grid_cell_size, cap),
            orca_scratch: Orca3dScratch::with_capacity(MAX_FLIGHT_NEIGHBOURS + 12),
            neighbors_buf: Vec::with_capacity(MAX_FLIGHT_NEIGHBOURS),
            wall_planes_buf: Vec::with_capacity(12),
            planned_velocities: Vec::with_capacity(cap),
            query_scratch: FlightScratch::with_capacity(512),
        })
    }

    /// Crowd configuration.
    #[inline]
    pub const fn config(&self) -> &FlightCrowdConfig {
        &self.config
    }

    /// Number of agents currently registered.
    #[inline]
    pub fn len(&self) -> usize {
        self.agents.len()
    }

    /// Whether the crowd has no agents.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.agents.is_empty()
    }

    /// All flying agents in canonical id order.
    #[inline]
    pub fn agents(&self) -> &[FlightAgent] {
        &self.agents
    }

    /// Looks up one flying agent by id.
    pub fn agent(&self, id: FlightAgentId) -> Option<&FlightAgent> {
        self.agents
            .binary_search_by_key(&id, |a| a.id)
            .ok()
            .map(|i| &self.agents[i])
    }

    /// Cumulative statistics.
    #[inline]
    pub const fn stats(&self) -> FlightCrowdStats {
        self.stats
    }

    /// Hand-off links registered on this crowd.
    #[inline]
    pub fn handoff_links(&self) -> &[FlightHandoffLink] {
        &self.handoff_links
    }

    /// Replaces the hand-off links on this crowd. Only the first [`MAX_FLIGHT_HANDOFF_LINKS`] are kept,
    /// because every take-off and landing request resolves the whole list.
    pub fn set_handoff_links(&mut self, mut links: Vec<FlightHandoffLink>) {
        if links.len() > MAX_FLIGHT_HANDOFF_LINKS {
            tracing::warn!(
                given = links.len(),
                kept = MAX_FLIGHT_HANDOFF_LINKS,
                "flight crowd hand-off links over the limit were dropped"
            );
            links.truncate(MAX_FLIGHT_HANDOFF_LINKS);
        }
        self.handoff_links = links;
    }

    /// Hand-off events emitted during the most recent step.
    #[inline]
    pub fn handoff_events(&self) -> &[FlightHandoffEvent] {
        &self.handoff_events
    }

    /// Spawns a flying agent at `position` (hovering `Idle` until assigned a route or target).
    pub fn add_agent(
        &mut self,
        position: Vec3,
        params: FlightAgentParams,
    ) -> Result<FlightAgentId, FlightCrowdError> {
        params.validate()?;
        if !position.is_finite() {
            return Err(FlightCrowdError::InvalidPosition("position must be finite"));
        }
        if self.agents.len() >= self.config.max_agents {
            return Err(FlightCrowdError::CrowdFull);
        }
        let id = FlightAgentId(self.next_id);
        self.next_id += 1;
        self.agents.push(FlightAgent {
            id,
            position,
            velocity: Vec3::ZERO,
            params,
            state: FlightAgentState::Idle,
            waypoints: Vec::with_capacity(32),
            waypoint_index: 0,
            target: None,
            takeoff_hover: None,
            takeoff_surface: None,
            pending_landing: None,
            land_on_arrival: false,
            handed_ground_id: None,
        });
        Ok(id)
    }

    /// Removes a flying agent by id.
    pub fn remove_agent(&mut self, id: FlightAgentId) -> bool {
        let Ok(i) = self.agents.binary_search_by_key(&id, |a| a.id) else {
            return false;
        };
        self.agents.remove(i);
        true
    }

    /// Installs a precomputed 3D route (for example from a time-sliced [`super::FlightQueryQueue`])
    /// onto agent `id`.
    pub fn set_route(&mut self, id: FlightAgentId, route: &FlightRoute) -> Result<(), FlightCrowdError> {
        let Ok(i) = self.agents.binary_search_by_key(&id, |a| a.id) else {
            return Err(FlightCrowdError::UnknownAgent(id));
        };
        let agent = &mut self.agents[i];
        agent.waypoints.clear();
        agent.waypoints.extend_from_slice(&route.waypoints);
        agent.waypoint_index = if agent.waypoints.len() > 1 { 1 } else { 0 };
        agent.target = agent.waypoints.last().copied();
        agent.land_on_arrival = false;
        agent.state = if agent.waypoints.is_empty() {
            FlightAgentState::Idle
        } else {
            FlightAgentState::Flying
        };
        Ok(())
    }

    /// Plans a 3D flight path immediately against `cache` and installs it on agent `id`.
    pub fn set_target(
        &mut self,
        cache: &FlightTileCache,
        id: FlightAgentId,
        target: Vec3,
        constraints: &FlightQueryConstraints,
    ) -> Result<(), FlightCrowdError> {
        if !target.is_finite() {
            return Err(FlightCrowdError::InvalidPosition("target must be finite"));
        }
        let Ok(i) = self.agents.binary_search_by_key(&id, |a| a.id) else {
            return Err(FlightCrowdError::UnknownAgent(id));
        };
        let start = self.agents[i].position;
        match cache.find_path_with_scratch(start, target, constraints, &mut self.query_scratch) {
            Ok(route) => {
                let agent = &mut self.agents[i];
                agent.waypoints.clear();
                agent.waypoints.extend_from_slice(&route.waypoints);
                agent.waypoint_index = if agent.waypoints.len() > 1 { 1 } else { 0 };
                agent.target = route.waypoints.last().copied();
                agent.land_on_arrival = false;
                if agent.state != FlightAgentState::TakingOff {
                    agent.state = FlightAgentState::Flying;
                }
                Ok(())
            }
            Err(_) => {
                let agent = &mut self.agents[i];
                agent.waypoints.clear();
                agent.waypoint_index = 0;
                agent.target = Some(target);
                agent.state = FlightAgentState::NoPath;
                Ok(())
            }
        }
    }

    /// Hands off a ground [`NavCrowd`] agent into this [`FlightCrowd`]: validates a free hover
    /// point (either from a matching take-off [`FlightHandoffLink`] or directly `hover_clearance`
    /// above the agent) with no solid on the way up, removes the agent from `ground`, and spawns a flyer in
    /// [`FlightAgentState::TakingOff`].
    pub fn takeoff_from_crowd(
        &mut self,
        ground: &mut NavCrowd,
        ground_id: CrowdAgentId,
        ground_mesh: &NavMesh,
        cache: &FlightTileCache,
        flight_params: FlightAgentParams,
        hover_clearance: f32,
    ) -> Result<FlightAgentId, FlightCrowdError> {
        flight_params.validate()?;
        if !(hover_clearance.is_finite() && hover_clearance > 0.0) {
            return Err(FlightCrowdError::HandoffFailed(
                "hover_clearance must be finite and positive",
            ));
        }
        if self.agents.len() >= self.config.max_agents {
            return Err(FlightCrowdError::CrowdFull);
        }
        let Some(g_agent) = ground.agent(ground_id) else {
            return Err(FlightCrowdError::HandoffFailed("unknown ground crowd agent"));
        };
        let surface_pos = g_agent.position();

        // Check whether a registered take-off hand-off link covers `surface_pos`; otherwise probe
        // directly above the ground agent.
        let resolved = resolve_handoff_links(&self.handoff_links, ground_mesh, cache);
        let hover_pos = resolved
            .iter()
            .filter(|l| l.kind.allows_takeoff())
            .filter(|l| (l.surface_pos - surface_pos).length() <= 4.0)
            .min_by(|a, b| {
                let da = (a.surface_pos - surface_pos).length_squared();
                let db = (b.surface_pos - surface_pos).length_squared();
                da.total_cmp(&db).then_with(|| a.index.cmp(&b.index))
            })
            .map(|l| l.hover_pos)
            .unwrap_or_else(|| Vec3::new(surface_pos.x, surface_pos.y + hover_clearance, surface_pos.z));

        if !cache.is_point_free(hover_pos) {
            return Err(FlightCrowdError::HandoffFailed(
                "hover point above take-off position is occupied",
            ));
        }
        if handoff_blocked(cache, surface_pos, hover_pos, surface_pos) {
            return Err(FlightCrowdError::HandoffFailed(
                "a solid lies between the take-off position and its hover point",
            ));
        }

        let _ = ground.remove_agent(ground_id);
        let id = FlightAgentId(self.next_id);
        self.next_id += 1;
        self.agents.push(FlightAgent {
            id,
            position: surface_pos,
            velocity: Vec3::ZERO,
            params: flight_params,
            state: FlightAgentState::TakingOff,
            waypoints: Vec::with_capacity(32),
            waypoint_index: 0,
            target: Some(hover_pos),
            takeoff_hover: Some(hover_pos),
            takeoff_surface: Some(surface_pos),
            pending_landing: None,
            land_on_arrival: false,
            handed_ground_id: Some(ground_id),
        });
        self.handoff_events.push(FlightHandoffEvent {
            flight_agent: id,
            ground_agent: Some(ground_id),
            phase: FlightHandoffPhase::TakeoffStarted,
            position: surface_pos,
        });
        Ok(id)
    }

    /// Requests that flying agent `id` fly to a landing pad (either the nearest valid
    /// [`FlightHandoffLink`] when `preferred_surface` is `None`, or a navmesh surface point near
    /// `preferred_surface` with a clear hover point above it), descend, and hand off to
    /// [`NavCrowd`]. Returns the chosen surface landing position.
    pub fn request_landing(
        &mut self,
        id: FlightAgentId,
        ground_mesh: &NavMesh,
        cache: &FlightTileCache,
        preferred_surface: Option<Vec3>,
        hover_clearance: f32,
        constraints: &FlightQueryConstraints,
    ) -> Result<Vec3, FlightCrowdError> {
        let Ok(i) = self.agents.binary_search_by_key(&id, |a| a.id) else {
            return Err(FlightCrowdError::UnknownAgent(id));
        };
        let agent_pos = self.agents[i].position;

        let chosen: Option<(Vec3, Vec3)> = if let Some(pref) = preferred_surface {
            if !pref.is_finite() {
                return Err(FlightCrowdError::InvalidPosition(
                    "preferred landing surface must be finite",
                ));
            }
            // Prefer a registered landing link near `pref`; else snap directly onto `ground_mesh`.
            let resolved = resolve_handoff_links(&self.handoff_links, ground_mesh, cache);
            if let Some(link) = resolved
                .iter()
                .filter(|l| l.kind.allows_landing() && (l.surface_pos - pref).length() <= 4.0)
                .min_by(|a, b| {
                    (a.surface_pos - pref)
                        .length_squared()
                        .total_cmp(&(b.surface_pos - pref).length_squared())
                        .then_with(|| a.index.cmp(&b.index))
                })
            {
                Some((link.hover_pos, link.surface_pos))
            } else if let Some((_, surf)) = find_nearest_on(ground_mesh, pref, Vec3::splat(4.0)) {
                let hover = Vec3::new(surf.x, surf.y + hover_clearance.max(1.5), surf.z);
                cache.is_point_free(hover).then_some((hover, surf))
            } else {
                None
            }
        } else {
            // Choose the nearest valid landing hand-off link to the flyer's current position.
            let resolved: Vec<ResolvedHandoffLink> =
                resolve_handoff_links(&self.handoff_links, ground_mesh, cache);
            resolved
                .into_iter()
                .filter(|l| l.kind.allows_landing())
                .min_by(|a, b| {
                    (a.hover_pos - agent_pos)
                        .length_squared()
                        .total_cmp(&(b.hover_pos - agent_pos).length_squared())
                        .then_with(|| a.index.cmp(&b.index))
                })
                .map(|l| (l.hover_pos, l.surface_pos))
        };

        let Some((hover_pos, surface_pos)) = chosen else {
            return Err(FlightCrowdError::HandoffFailed(
                "no valid landing surface with a free hover point found",
            ));
        };
        if handoff_blocked(cache, hover_pos, surface_pos, surface_pos) {
            return Err(FlightCrowdError::HandoffFailed(
                "a solid lies between the landing surface and its hover point",
            ));
        }

        let route = cache
            .find_path_with_scratch(agent_pos, hover_pos, constraints, &mut self.query_scratch)
            .map_err(|_| FlightCrowdError::HandoffFailed("no 3D flight path to landing hover point"))?;

        let agent = &mut self.agents[i];
        agent.waypoints.clear();
        agent.waypoints.extend_from_slice(&route.waypoints);
        agent.waypoint_index = if agent.waypoints.len() > 1 { 1 } else { 0 };
        agent.target = Some(hover_pos);
        agent.pending_landing = Some(PendingLanding {
            hover_pos,
            surface_pos,
            via_hover: false,
        });
        agent.land_on_arrival = true;
        agent.state = FlightAgentState::Flying;
        Ok(surface_pos)
    }

    /// Advances every flying agent by one deterministic fixed step (`config.step_seconds`):
    /// spatial grid rebuild → follow-path desired velocity → 3D ORCA local avoidance with
    /// optional octree wall/altitude planes → acceleration-clamped integration → soft overlap
    /// separation. Zero steady-state heap allocations once warm. A take-off or landing whose way is closed
    /// after it began holds its position until the way is free again.
    pub fn step(&mut self, cache: &FlightTileCache) {
        self.step_inner(cache, LandingGround::Unused);
    }

    /// Advances both the flying crowd and the ground [`NavCrowd`] by one fixed step, completing
    /// any landing hand-offs directly onto `ground_mesh`. A flyer the ground crowd refuses (it is full, or the
    /// surface left the mesh) stays [`FlightAgentState::Landing`] on the surface and is offered again every step.
    pub fn step_with_ground(
        &mut self,
        cache: &FlightTileCache,
        ground: &mut NavCrowd,
        ground_mesh: &NavMesh,
    ) {
        let _span = tracing::info_span!(
            "nav_flight_crowd_step_with_ground",
            flyers = self.agents.len(),
            ground_agents = ground.len()
        )
        .entered();
        self.step_inner(cache, LandingGround::Ready(&mut *ground, ground_mesh));
        ground.step(ground_mesh);
    }

    fn step_inner(&mut self, cache: &FlightTileCache, mut landing_ground: LandingGround<'_>) {
        let _span = tracing::info_span!("nav_flight_crowd_step", agents = self.agents.len()).entered();

        let dt = self.config.step_seconds;
        let wp_tol_sq = self.config.waypoint_tolerance * self.config.waypoint_tolerance;
        let arr_tol_sq = self.config.arrival_tolerance * self.config.arrival_tolerance;
        let voxel_m = cache.params().voxel_size_mm as f32 / 1000.0;

        self.handoff_events.clear();
        self.grid.rebuild(&self.agents);
        self.planned_velocities.clear();
        self.planned_velocities.resize(self.agents.len(), Vec3::ZERO);

        // Phase 1: Desired velocity + 3D ORCA solve for every agent in canonical id order.
        for i in 0..self.agents.len() {
            let state = self.agents[i].state;
            let pos = self.agents[i].position;
            let vel = self.agents[i].velocity;
            let params = self.agents[i].params;

            match state {
                FlightAgentState::Landed | FlightAgentState::NoPath => {
                    self.planned_velocities[i] = Vec3::ZERO;
                    continue;
                }
                FlightAgentState::TakingOff => {
                    let target = self.agents[i].takeoff_hover.unwrap_or(pos);
                    let to = target - pos;
                    let dist = to.length();
                    if dist <= params.handoff_speed * dt {
                        self.planned_velocities[i] = to / dt;
                    } else {
                        self.planned_velocities[i] = (to / dist) * params.handoff_speed;
                    }
                    continue;
                }
                FlightAgentState::Landing => {
                    let target = self.agents[i]
                        .pending_landing
                        .map_or(pos, |l| if l.via_hover { l.hover_pos } else { l.surface_pos });
                    let to = target - pos;
                    let dist = to.length();
                    if dist <= params.handoff_speed * dt {
                        self.planned_velocities[i] = to / dt;
                    } else {
                        self.planned_velocities[i] = (to / dist) * params.handoff_speed;
                    }
                    continue;
                }
                FlightAgentState::Idle | FlightAgentState::Arrived | FlightAgentState::Flying => {}
            }

            // Advance waypoints if already close enough.
            if self.agents[i].state == FlightAgentState::Flying {
                while self.agents[i].waypoint_index + 1 < self.agents[i].waypoints.len() {
                    let wp = self.agents[i].waypoints[self.agents[i].waypoint_index];
                    if (wp - pos).length_squared() <= wp_tol_sq {
                        self.agents[i].waypoint_index += 1;
                    } else {
                        break;
                    }
                }
            }

            // Compute desired velocity toward active waypoint (with smooth deceleration at goal).
            let desired = if self.agents[i].state == FlightAgentState::Flying {
                if let Some(&wp) = self.agents[i].waypoints.get(self.agents[i].waypoint_index) {
                    let to = wp - pos;
                    let dist_sq = to.length_squared();
                    let is_last = self.agents[i].waypoint_index + 1 >= self.agents[i].waypoints.len();
                    if is_last && dist_sq <= arr_tol_sq {
                        Vec3::ZERO
                    } else if dist_sq > 1e-8 {
                        let dist = dist_sq.sqrt();
                        let speed = if is_last {
                            let slow_dist = (params.max_speed * 0.5).max(self.config.arrival_tolerance * 2.0);
                            params.max_speed * (dist / slow_dist).min(1.0)
                        } else {
                            params.max_speed
                        };
                        (to / dist) * speed
                    } else {
                        Vec3::ZERO
                    }
                } else {
                    Vec3::ZERO
                }
            } else {
                Vec3::ZERO
            };

            if !params.avoidance {
                self.planned_velocities[i] = desired;
                continue;
            }

            self.grid
                .collect_neighbors(&self.agents, i, params.neighbor_range, &mut self.neighbors_buf);
            self.wall_planes_buf.clear();

            // Altitude band static planes.
            let inv_tau = 1.0 / params.time_horizon.max(0.1);
            if let Some(min_alt) = self.config.min_altitude {
                let margin = pos.y - min_alt;
                if margin < params.max_speed * params.time_horizon {
                    self.wall_planes_buf.push(Orca3dPlane {
                        point: Vec3::new(0.0, (-margin * inv_tau).max(0.0), 0.0),
                        normal: Vec3::Y,
                    });
                }
            }
            if let Some(max_alt) = self.config.max_altitude {
                let margin = max_alt - pos.y;
                if margin < params.max_speed * params.time_horizon {
                    self.wall_planes_buf.push(Orca3dPlane {
                        point: Vec3::new(0.0, (margin * inv_tau).min(0.0), 0.0),
                        normal: Vec3::NEG_Y,
                    });
                }
            }

            // Local 6-axis octree voxel wall planes keep ORCA deflections from pushing flyers into
            // occupied voxels.
            if params.avoid_walls && cache.tile_count() > 0 {
                let probe = (params.radius + voxel_m).max(voxel_m);
                let vpos = cache.octree().world_to_voxel([mm(pos.x), mm(pos.y), mm(pos.z)]);
                const DIRS: [([i32; 3], Vec3); 6] = [
                    ([-1, 0, 0], Vec3::X),
                    ([1, 0, 0], Vec3::NEG_X),
                    ([0, -1, 0], Vec3::Y),
                    ([0, 1, 0], Vec3::NEG_Y),
                    ([0, 0, -1], Vec3::Z),
                    ([0, 0, 1], Vec3::NEG_Z),
                ];
                for (delta, inward_normal) in DIRS {
                    if cache.octree().is_voxel_occupied(
                        vpos[0] + delta[0],
                        vpos[1] + delta[1],
                        vpos[2] + delta[2],
                    ) {
                        // Prevent velocity toward the adjacent occupied voxel.
                        self.wall_planes_buf.push(Orca3dPlane {
                            point: inward_normal * (0.1 * probe * inv_tau),
                            normal: inward_normal,
                        });
                    }
                }
            }

            let planned = if self.neighbors_buf.is_empty() && self.wall_planes_buf.is_empty() {
                desired
            } else {
                self.stats.orca_solves += 1;
                orca_velocity_3d_with_scratch(
                    &mut self.orca_scratch,
                    pos,
                    vel,
                    desired,
                    params.radius,
                    params.max_speed,
                    params.time_horizon,
                    dt,
                    &self.neighbors_buf,
                    &self.wall_planes_buf,
                )
            };
            self.planned_velocities[i] = planned;
        }

        // Phase 2: Acceleration-clamped velocity update, position integration, and state transitions.
        for i in 0..self.agents.len() {
            let state = self.agents[i].state;
            if state == FlightAgentState::Landed {
                continue;
            }
            let planned = self.planned_velocities[i];
            let params = self.agents[i].params;

            match state {
                FlightAgentState::TakingOff => {
                    let target = self.agents[i].takeoff_hover.unwrap_or(self.agents[i].position);
                    let next_pos = self.agents[i].position + planned * dt;
                    let surface = self.agents[i].takeoff_surface.unwrap_or(self.agents[i].position);
                    if handoff_blocked(cache, self.agents[i].position, next_pos, surface) {
                        self.agents[i].velocity = Vec3::ZERO;
                        continue;
                    }
                    if (target - next_pos).length_squared() <= 1e-4 {
                        self.agents[i].position = target;
                        self.agents[i].velocity = Vec3::ZERO;
                        self.agents[i].takeoff_hover = None;
                        self.agents[i].takeoff_surface = None;
                        self.agents[i].state = if self.agents[i].waypoints.is_empty() {
                            FlightAgentState::Idle
                        } else {
                            FlightAgentState::Flying
                        };
                        self.stats.takeoffs += 1;
                        self.handoff_events.push(FlightHandoffEvent {
                            flight_agent: self.agents[i].id,
                            ground_agent: self.agents[i].handed_ground_id,
                            phase: FlightHandoffPhase::TakeoffCompleted,
                            position: target,
                        });
                    } else {
                        self.agents[i].position = next_pos;
                        self.agents[i].velocity = planned;
                    }
                }
                FlightAgentState::Landing => {
                    let landing = self.agents[i].pending_landing;
                    let surface = landing.map_or(self.agents[i].position, |l| l.surface_pos);
                    let next_pos = self.agents[i].position + planned * dt;
                    if let Some(landing) = landing.filter(|l| l.via_hover) {
                        if cache.tile_count() > 0 && !cache.is_point_free(next_pos) {
                            self.agents[i].velocity = Vec3::ZERO;
                        } else if (landing.hover_pos - next_pos).length_squared() <= 1e-4 {
                            self.agents[i].position = landing.hover_pos;
                            self.agents[i].velocity = Vec3::ZERO;
                            self.agents[i].pending_landing = Some(PendingLanding {
                                via_hover: false,
                                ..landing
                            });
                        } else {
                            self.agents[i].position = next_pos;
                            self.agents[i].velocity = planned;
                        }
                        continue;
                    }
                    if handoff_blocked(cache, self.agents[i].position, next_pos, surface) {
                        self.agents[i].velocity = Vec3::ZERO;
                        continue;
                    }
                    if (surface - next_pos).length_squared() <= 1e-4 {
                        self.agents[i].position = surface;
                        self.agents[i].velocity = Vec3::ZERO;
                        let ground_id = match &mut landing_ground {
                            LandingGround::Unused => None,
                            LandingGround::NotReady => continue,
                            LandingGround::Ready(ground, mesh) => {
                                match ground.add_agent(mesh, surface, params.ground_params) {
                                    Ok(id) => Some(id),
                                    // Still landing: the next step offers the agent again.
                                    Err(_) => continue,
                                }
                            }
                        };
                        self.agents[i].pending_landing = None;
                        self.agents[i].land_on_arrival = false;
                        self.agents[i].waypoints.clear();
                        self.agents[i].state = FlightAgentState::Landed;
                        self.stats.landings += 1;
                        self.agents[i].handed_ground_id = ground_id;
                        self.handoff_events.push(FlightHandoffEvent {
                            flight_agent: self.agents[i].id,
                            ground_agent: ground_id,
                            phase: FlightHandoffPhase::Landed,
                            position: surface,
                        });
                    } else {
                        self.agents[i].position = next_pos;
                        self.agents[i].velocity = planned;
                    }
                }
                FlightAgentState::Flying | FlightAgentState::Idle | FlightAgentState::Arrived => {
                    let dv = planned - self.agents[i].velocity;
                    let max_dv = params.max_acceleration * dt;
                    let dv_sq = dv.length_squared();
                    let new_vel = if dv_sq > max_dv * max_dv && dv_sq > 1e-12 {
                        self.agents[i].velocity + dv * (max_dv / dv_sq.sqrt())
                    } else {
                        planned
                    };
                    let mut next_pos = self.agents[i].position + new_vel * dt;
                    if let Some(lo) = self.config.min_altitude
                        && next_pos.y < lo
                    {
                        next_pos.y = lo;
                    }
                    if let Some(hi) = self.config.max_altitude
                        && next_pos.y > hi
                    {
                        next_pos.y = hi;
                    }
                    // Keep agent out of occupied voxels when octree is loaded.
                    if cache.tile_count() > 0 && !cache.is_point_free(next_pos) {
                        next_pos = self.agents[i].position;
                    }
                    self.agents[i].velocity = new_vel;
                    self.agents[i].position = next_pos;

                    if state == FlightAgentState::Flying
                        && let Some(target) = self.agents[i].target
                        && (target - next_pos).length_squared() <= arr_tol_sq
                    {
                        if self.agents[i].land_on_arrival
                            && let Some(landing) = self.agents[i].pending_landing
                        {
                            self.agents[i].pending_landing = Some(PendingLanding {
                                via_hover: handoff_blocked(
                                    cache,
                                    next_pos,
                                    landing.surface_pos,
                                    landing.surface_pos,
                                ),
                                ..landing
                            });
                            self.agents[i].state = FlightAgentState::Landing;
                            self.agents[i].velocity = Vec3::ZERO;
                            self.handoff_events.push(FlightHandoffEvent {
                                flight_agent: self.agents[i].id,
                                ground_agent: None,
                                phase: FlightHandoffPhase::LandingStarted,
                                position: landing.hover_pos,
                            });
                        } else {
                            self.agents[i].state = FlightAgentState::Arrived;
                            self.agents[i].velocity = Vec3::ZERO;
                        }
                    }
                }
                FlightAgentState::NoPath | FlightAgentState::Landed => {}
            }
        }

        self.stats.steps += 1;
    }

    /// Canonical 64-bit FNV-1a digest of every flying agent's state (quantized to integer
    /// millimeters so cross-run checks are deterministic).
    pub fn state_digest(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |h: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *h ^= u64::from(b);
                *h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        mix(&mut h, &self.stats.steps.to_le_bytes());
        mix(&mut h, &(self.agents.len() as u64).to_le_bytes());
        for a in &self.agents {
            mix(&mut h, &a.id.0.to_le_bytes());
            mix(&mut h, &[a.state as u8]);
            mix(&mut h, &mm(a.position.x).to_le_bytes());
            mix(&mut h, &mm(a.position.y).to_le_bytes());
            mix(&mut h, &mm(a.position.z).to_le_bytes());
            mix(&mut h, &mm(a.velocity.x).to_le_bytes());
            mix(&mut h, &mm(a.velocity.y).to_le_bytes());
            mix(&mut h, &mm(a.velocity.z).to_le_bytes());
        }
        h
    }
}

/// System set for [`FlightNavPlugin`] in `FixedUpdate` (runs immediately after [`NavCrowdStep`]).
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FlightNavStep;

/// ECS plugin that steps [`FlightCrowd`] against [`FlightTileCache`] (and hands off landings into
/// [`NavCrowd`] + [`NavMesh`] when present) every `FixedUpdate` tick.
#[derive(Default)]
pub struct FlightNavPlugin;

impl Plugin for FlightNavPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            FixedUpdate,
            step_flight_crowd_system.in_set(FlightNavStep).after(NavCrowdStep),
        );
    }
}

pub(super) fn step_flight_crowd_system(
    cache: Option<Res<FlightTileCache>>,
    flight_crowd: Option<ResMut<FlightCrowd>>,
    ground_crowd: Option<ResMut<NavCrowd>>,
    ground_mesh: Option<Res<NavMesh>>,
    tile_cache: Option<Res<crate::NavTileCache>>,
) {
    let (Some(cache), Some(mut flight)) = (cache, flight_crowd) else {
        return;
    };
    let mesh = ground_mesh
        .as_deref()
        .or_else(|| tile_cache.as_deref().map(crate::NavTileCache::mesh));
    match (ground_crowd, mesh) {
        (Some(mut ground), Some(mesh)) => {
            flight.step_inner(&cache, LandingGround::Ready(&mut ground, mesh));
        }
        (Some(_), None) => flight.step_inner(&cache, LandingGround::NotReady),
        (None, _) => flight.step(&cache),
    }
}
