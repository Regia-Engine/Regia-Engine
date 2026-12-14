// SPDX-License-Identifier: MPL-2.0
//! A seeded mixed crowd: the whole Strict step the broadphase is measured on (ADR-14209).
//!
//! [`MixedCrowd`] is a lockstep-style load of [`CrowdConfig::entities`] bodies (900 by default), of
//! which [`CrowdConfig::players`] (40) are driven seats, mixed the way a battlefield is:
//!
//! - players and infantry: small discs (0.4 m to 0.6 m) on the ground floor;
//! - vehicles: wide discs (1.5 m to 2.5 m), faster and heavier;
//! - deck traffic: vehicles on a bridge deck 6 m up, over the ground traffic (the [`FloorRule::Bands`]
//!   rule keeps the two floors apart);
//! - tunnel traffic: underground bodies under the ground floor;
//! - structures: static discs of 10 m to 16 m, above the grid's large threshold, so they live in the
//!   broadphase's large list;
//! - pooled bodies: parked far outside the world bounds (the broadphase's outlier list), swapped with a
//!   live infantry body every [`CrowdConfig::recycle_interval`] ticks.
//!
//! One [`MixedCrowd::step`] steers, integrates, recycles and resolves every contact (a mass-weighted
//! push apart and an inelastic normal impulse) in the broadphase's ascending `(a, b)` order. Every
//! operation is f32 `+ - * /`, comparisons and the pinned [`crate::math`] square root, sine and cosine,
//! on one thread in body order, so the bits are the same on every Strict target.
//!
//! The crowd's state (config, tick, generator, bodies, rows and the contact count) is a
//! [`crate::Snapshot`] and a [`StateHash`]. The broadphase grid is not: [`MixedCrowd::load`] starts a
//! fresh grid, and the next step visits the same contacts in the same order.
//!
//! ```
//! use regia_phys_core::crowd::{CrowdConfig, MixedCrowd};
//! use regia_phys_core::StateHash;
//!
//! let config = CrowdConfig { entities: 120, players: 8, ..CrowdConfig::default() };
//! let mut grid = MixedCrowd::new(config).unwrap();
//! let mut oracle = MixedCrowd::new(config).unwrap();
//! for _ in 0..30 {
//!     grid.step();
//!     oracle.step_reference();
//! }
//! assert_eq!(grid.state_hash(), oracle.state_hash());
//! ```

use crate::broadphase::{
    AllPairs, BroadBody, Broadphase, BroadphaseConfig, BroadphaseStats, DetBroadphase, DiscContact, FloorRule,
};
use crate::det_math::{DetMath, PinnedLibm};
use crate::float::det_clamp;
use crate::hash::{Mix, StateHash};
use crate::linalg::sqrt;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// The seconds one step advances: the 60 Hz lockstep tick.
pub const CROWD_DT: f32 = 1.0 / 60.0;

/// Where pooled bodies park: far outside every world bound, on one row 8 m apart.
const POOL_ORIGIN: f32 = 4096.0;
/// Height of the bridge deck's floor (metres).
const DECK_Y: f32 = 6.0;
/// Height of the tunnel floor (metres).
const TUNNEL_Y: f32 = -6.0;
/// Half-width of the bridge deck (along z) and of the tunnel (along x).
const LANE_HALF_WIDTH: f32 = 8.0;

/// Settings for a [`MixedCrowd`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CrowdConfig {
    /// Driven seats, the first bodies of the crowd. At most `entities`.
    pub players: u16,
    /// Every body: players, infantry, vehicles, deck and tunnel traffic, structures and pool.
    /// `24..=8192`.
    pub entities: u16,
    /// The play area is `[-half_extent, half_extent]` on x and z (metres), `16..=4096`.
    pub half_extent: f32,
    /// Ticks between pool swaps, at least 1.
    pub recycle_interval: u32,
    /// The generator seed: positions, sizes, headings and pool swaps.
    pub seed: u64,
}

impl Default for CrowdConfig {
    /// The 900-body target: 40 players among the 900 bodies on a 192 m square, a pool swap every 30
    /// ticks.
    fn default() -> Self {
        Self {
            players: 40,
            entities: 900,
            half_extent: 96.0,
            recycle_interval: 30,
            seed: 0x5eed_0900_0040_00d9,
        }
    }
}

/// A [`CrowdConfig`] outside its documented ranges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrowdConfigError;

impl std::fmt::Display for CrowdConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("crowd config out of range")
    }
}

impl std::error::Error for CrowdConfigError {}

impl CrowdConfig {
    /// `Ok` when every field is inside its documented range.
    pub fn validate(&self) -> Result<(), CrowdConfigError> {
        let extent_ok = self.half_extent >= 16.0 && self.half_extent <= 4096.0;
        if self.entities < 24 || self.entities > 8192 || self.players > self.entities || !extent_ok {
            return Err(CrowdConfigError);
        }
        if self.recycle_interval == 0 {
            return Err(CrowdConfigError);
        }
        Ok(())
    }

    /// The broadphase settings the crowd runs with: 4 m cells, world bounds 8 m outside the play area
    /// (so pooled bodies are outliers) and the default large threshold (8 m, so structures are large).
    pub fn broadphase(&self) -> BroadphaseConfig {
        let edge = self.half_extent + 8.0;
        BroadphaseConfig {
            world_bounds: Some([-edge, -edge, edge, edge]),
            floor_rule: FloorRule::Bands,
            ..BroadphaseConfig::default()
        }
    }
}

/// What a crowd body is; it decides the size, speed, floor and mass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyKind {
    /// A driven seat.
    Player,
    /// A small ground body.
    Infantry,
    /// A wide, heavy ground body.
    Vehicle,
    /// A vehicle on the bridge deck.
    Deck,
    /// An underground body in the tunnel.
    Tunnel,
    /// A static body above the large threshold.
    Structure,
    /// A parked body outside the world bounds.
    Pooled,
}

impl BodyKind {
    fn code(self) -> u8 {
        match self {
            BodyKind::Player => 0,
            BodyKind::Infantry => 1,
            BodyKind::Vehicle => 2,
            BodyKind::Deck => 3,
            BodyKind::Tunnel => 4,
            BodyKind::Structure => 5,
            BodyKind::Pooled => 6,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => BodyKind::Player,
            1 => BodyKind::Infantry,
            2 => BodyKind::Vehicle,
            3 => BodyKind::Deck,
            4 => BodyKind::Tunnel,
            5 => BodyKind::Structure,
            6 => BodyKind::Pooled,
            _ => return None,
        })
    }
}

/// The per-body state beside its [`BroadBody`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CrowdRow {
    /// What the body is.
    pub kind: BodyKind,
    /// XZ velocity (metres per second).
    pub vel: [f32; 2],
    /// The unit heading the body steers along (players steer by the tick instead).
    pub heading: [f32; 2],
    /// Cruise speed (metres per second).
    pub speed: f32,
    /// `1 / mass`; zero for static bodies (structures and the pool).
    pub inv_mass: f32,
}

impl StateHash for CrowdRow {
    fn hash_into(&self, mix: &mut Mix) {
        self.kind.code().hash_into(mix);
        self.vel.hash_into(mix);
        self.heading.hash_into(mix);
        self.speed.hash_into(mix);
        self.inv_mass.hash_into(mix);
    }
}

/// The seeded 900-body mixed crowd (see the module docs).
#[derive(Debug, Clone)]
pub struct MixedCrowd {
    config: CrowdConfig,
    tick: u32,
    rng: u64,
    bodies: Vec<BroadBody>,
    rows: Vec<CrowdRow>,
    contacts: u64,
    /// A cache rebuilt from the bodies every pass: never saved, never hashed.
    grid: DetBroadphase,
}

/// splitmix64: one 64-bit step of the crowd's generator.
fn next_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// A uniform f32 in `[0, 1)` from the top 24 bits (exact: every value is a multiple of `2^-24`).
fn unit(state: &mut u64) -> f32 {
    (next_u64(state) >> 40) as f32 * (1.0 / 16_777_216.0)
}

fn uniform(state: &mut u64, lo: f32, hi: f32) -> f32 {
    lo + (hi - lo) * unit(state)
}

/// A unit heading from a uniform angle through the pinned sine and cosine.
fn heading(state: &mut u64) -> [f32; 2] {
    let angle = uniform(state, 0.0, 6.283_185_5);
    [DetMath::cos(&PinnedLibm, angle), DetMath::sin(&PinnedLibm, angle)]
}

fn abs_f(v: f32) -> f32 {
    if v < 0.0 { -v } else { v }
}

impl MixedCrowd {
    /// A crowd with these settings, laid out from the seed.
    pub fn new(config: CrowdConfig) -> Result<Self, CrowdConfigError> {
        config.validate()?;
        let mut rng = config.seed;
        let n = usize::from(config.entities);
        let players = usize::from(config.players);
        let others = n - players;
        // The mix of the non-player bodies, by share of `others`.
        let structures = others / 72;
        let pooled = others / 36;
        let deck = others / 14;
        let tunnel = others / 14;
        let vehicles = others / 7;
        let h = config.half_extent;
        let mut bodies = Vec::with_capacity(n);
        let mut rows = Vec::with_capacity(n);
        for i in 0..n {
            let j = i.wrapping_sub(players);
            let kind = if i < players {
                BodyKind::Player
            } else if j < structures {
                BodyKind::Structure
            } else if j < structures + pooled {
                BodyKind::Pooled
            } else if j < structures + pooled + deck {
                BodyKind::Deck
            } else if j < structures + pooled + deck + tunnel {
                BodyKind::Tunnel
            } else if j < structures + pooled + deck + tunnel + vehicles {
                BodyKind::Vehicle
            } else {
                BodyKind::Infantry
            };
            let (body, row) = Self::spawn(kind, i, h, &mut rng);
            bodies.push(body);
            rows.push(row);
        }
        Ok(Self {
            config,
            tick: 0,
            rng,
            bodies,
            rows,
            contacts: 0,
            grid: DetBroadphase::new(config.broadphase()),
        })
    }

    /// One body of `kind` at a seeded place. `slot` picks the pool's parking spot.
    fn spawn(kind: BodyKind, slot: usize, h: f32, rng: &mut u64) -> (BroadBody, CrowdRow) {
        let (radius, speed, mass) = match kind {
            BodyKind::Player => (0.45, 6.0, 1.0),
            BodyKind::Infantry => (uniform(rng, 0.4, 0.6), uniform(rng, 2.0, 4.0), 1.0),
            BodyKind::Vehicle | BodyKind::Deck | BodyKind::Tunnel => {
                (uniform(rng, 1.5, 2.5), uniform(rng, 6.0, 10.0), 8.0)
            }
            BodyKind::Structure => (uniform(rng, 10.0, 16.0), 0.0, 0.0),
            BodyKind::Pooled => (0.5, 0.0, 0.0),
        };
        let mut x = uniform(rng, -h, h);
        let mut z = uniform(rng, -h, h);
        let (y, band, underground) = match kind {
            BodyKind::Deck => {
                z = det_clamp(z, -LANE_HALF_WIDTH, LANE_HALF_WIDTH);
                (DECK_Y, [DECK_Y, DECK_Y + 2.5], false)
            }
            BodyKind::Tunnel => {
                x = det_clamp(x, -LANE_HALF_WIDTH, LANE_HALF_WIDTH);
                (TUNNEL_Y, [TUNNEL_Y, TUNNEL_Y + 2.5], true)
            }
            BodyKind::Structure => (0.0, [0.0, 20.0], false),
            _ => (0.0, [0.0, 2.0], false),
        };
        if kind == BodyKind::Pooled {
            x = POOL_ORIGIN + slot as f32 * 8.0;
            z = POOL_ORIGIN;
        }
        let dir = heading(rng);
        let row = CrowdRow {
            kind,
            vel: [dir[0] * speed, dir[1] * speed],
            heading: dir,
            speed,
            inv_mass: if mass > 0.0 { 1.0 / mass } else { 0.0 },
        };
        let body = BroadBody {
            pos: [x, y, z],
            radius,
            band,
            underground,
        };
        (body, row)
    }

    /// The settings.
    pub fn config(&self) -> CrowdConfig {
        self.config
    }

    /// Ticks stepped so far.
    pub fn tick(&self) -> u32 {
        self.tick
    }

    /// The bodies as the broadphase sees them.
    pub fn bodies(&self) -> &[BroadBody] {
        &self.bodies
    }

    /// The per-body rows, in body order.
    pub fn rows(&self) -> &[CrowdRow] {
        &self.rows
    }

    /// Contacts resolved since the start (state: saved and hashed).
    pub fn contacts(&self) -> u64 {
        self.contacts
    }

    /// The grid's counters from the last [`Self::step`] (not state; zero after [`Self::load`] and after
    /// [`Self::step_reference`]).
    pub fn grid_stats(&self) -> BroadphaseStats {
        self.grid.stats()
    }

    /// One tick with the grid broadphase.
    pub fn step(&mut self) {
        let mut grid = std::mem::take(&mut self.grid);
        self.step_with(&mut grid);
        self.grid = grid;
    }

    /// One tick with the all-pairs reference loop: the same bits as [`Self::step`].
    pub fn step_reference(&mut self) {
        let mut oracle = AllPairs::new(self.config.broadphase().floor_rule);
        self.step_with(&mut oracle);
    }

    /// One tick with any [`Broadphase`]: steer, recycle, integrate, then resolve every contact in the
    /// broadphase's ascending `(a, b)` order.
    pub fn step_with<B: Broadphase>(&mut self, broadphase: &mut B) {
        let _span = tracing::enabled!(tracing::Level::INFO)
            .then(|| tracing::info_span!("phys_crowd_step", bodies = self.bodies.len()).entered());
        self.steer();
        if self.tick.is_multiple_of(self.config.recycle_interval) {
            self.recycle();
        }
        self.integrate();
        let rows = &mut self.rows;
        let mut contacts = 0_u64;
        broadphase.for_each_contact(&mut self.bodies, |bodies, c| {
            contacts += 1;
            resolve(bodies, rows, c);
        });
        self.contacts = self.contacts.wrapping_add(contacts);
        self.tick = self.tick.wrapping_add(1);
    }

    /// Players steer by the tick; moving bodies ease toward their heading with a pull to the center
    /// that keeps the crowd dense instead of settling against the walls.
    fn steer(&mut self) {
        let t = self.tick as f32 * CROWD_DT;
        let ease = 2.0 * CROWD_DT;
        for (i, (row, body)) in self.rows.iter_mut().zip(&self.bodies).enumerate() {
            if row.inv_mass == 0.0 {
                continue;
            }
            if row.kind == BodyKind::Player {
                let angle = t * (0.3 + i as f32 * 0.01) + i as f32 * 0.157;
                row.heading = [DetMath::cos(&PinnedLibm, angle), DetMath::sin(&PinnedLibm, angle)];
            }
            let tx = row.heading[0] * row.speed - body.pos[0] * 0.05;
            let tz = row.heading[1] * row.speed - body.pos[2] * 0.05;
            row.vel[0] += (tx - row.vel[0]) * ease;
            row.vel[1] += (tz - row.vel[1]) * ease;
        }
    }

    /// Swap one pooled body with one live infantry body (both chosen from the generator): the infantry
    /// parks in the pool's spot, the pooled body respawns as infantry at a seeded place. Moves bodies
    /// across the broadphase's outlier and cell lists.
    fn recycle(&mut self) {
        let n = self.bodies.len() as u64;
        let pick_pool = next_u64(&mut self.rng) % n;
        let pick_live = next_u64(&mut self.rng) % n;
        let find = |rows: &[CrowdRow], start: u64, kind: BodyKind| {
            (0..rows.len())
                .map(|k| (start as usize + k) % rows.len())
                .find(|&i| rows[i].kind == kind)
        };
        let (Some(pool), Some(live)) = (
            find(&self.rows, pick_pool, BodyKind::Pooled),
            find(&self.rows, pick_live, BodyKind::Infantry),
        ) else {
            return;
        };
        let parked = self.bodies[pool].pos;
        let h = self.config.half_extent;
        let (body, row) = Self::spawn(BodyKind::Infantry, pool, h, &mut self.rng);
        self.bodies[pool] = body;
        self.rows[pool] = row;
        let (body, row) = Self::spawn(BodyKind::Pooled, live, h, &mut self.rng);
        self.bodies[live] = BroadBody { pos: parked, ..body };
        self.rows[live] = row;
    }

    /// Move every body by its velocity; bounce off the walls, the deck's and the tunnel's sides.
    fn integrate(&mut self) {
        let h = self.config.half_extent;
        for (row, body) in self.rows.iter_mut().zip(&mut self.bodies) {
            if row.inv_mass == 0.0 {
                continue;
            }
            let (lim_x, lim_z) = match row.kind {
                BodyKind::Deck => (h, LANE_HALF_WIDTH),
                BodyKind::Tunnel => (LANE_HALF_WIDTH, h),
                _ => (h, h),
            };
            for (axis, lim) in [(0_usize, lim_x), (1, lim_z)] {
                let component = axis * 2;
                let edge = lim - body.radius;
                body.pos[component] += row.vel[axis] * CROWD_DT;
                if abs_f(body.pos[component]) > edge {
                    body.pos[component] = det_clamp(body.pos[component], -edge, edge);
                    row.vel[axis] = -row.vel[axis];
                    row.heading[axis] = -row.heading[axis];
                }
            }
        }
    }
}

/// Mass-weighted push apart along the contact normal, then an inelastic impulse that removes the
/// closing normal speed. Two static bodies are left alone.
fn resolve(bodies: &mut [BroadBody], rows: &mut [CrowdRow], c: DiscContact) {
    let (wa, wb) = (rows[c.a].inv_mass, rows[c.b].inv_mass);
    let w = wa + wb;
    if w <= 0.0 {
        return;
    }
    let distance = sqrt(c.dist_sq);
    let (nx, nz) = if distance > 0.0001 {
        (c.dx / distance, c.dz / distance)
    } else {
        (1.0, 0.0)
    };
    let push = (c.min_dist - distance) / w;
    bodies[c.a].pos[0] -= nx * push * wa;
    bodies[c.a].pos[2] -= nz * push * wa;
    bodies[c.b].pos[0] += nx * push * wb;
    bodies[c.b].pos[2] += nz * push * wb;
    let rel = (rows[c.b].vel[0] - rows[c.a].vel[0]) * nx + (rows[c.b].vel[1] - rows[c.a].vel[1]) * nz;
    if rel < 0.0 {
        let j = -rel / w;
        rows[c.a].vel[0] -= nx * j * wa;
        rows[c.a].vel[1] -= nz * j * wa;
        rows[c.b].vel[0] += nx * j * wb;
        rows[c.b].vel[1] += nz * j * wb;
    }
}

/// Folds the config, tick, generator, contact count, bodies and rows. The grid is not folded.
impl StateHash for MixedCrowd {
    fn hash_into(&self, mix: &mut Mix) {
        self.config.players.hash_into(mix);
        self.config.entities.hash_into(mix);
        self.config.half_extent.hash_into(mix);
        self.config.recycle_interval.hash_into(mix);
        self.config.seed.hash_into(mix);
        self.tick.hash_into(mix);
        self.rng.hash_into(mix);
        self.contacts.hash_into(mix);
        self.bodies.hash_into(mix);
        self.rows.hash_into(mix);
    }
}

/// Saves the config, tick, generator, contact count, bodies and rows; `load` starts a fresh grid. A
/// body or row count other than `entities`, an unknown body kind or an invalid config is `bad_value`.
impl DetState for MixedCrowd {
    const STATE_TAG: [u8; 8] = *b"mixcrowd";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u16(self.config.players);
        w.u16(self.config.entities);
        w.f32(self.config.half_extent);
        w.u32(self.config.recycle_interval);
        w.u64(self.config.seed);
        w.u32(self.tick);
        w.u64(self.rng);
        w.u64(self.contacts);
        w.seq(&self.bodies, |w, b| w.state(b));
        w.seq(&self.rows, |w, r| {
            w.u8(r.kind.code());
            for v in [
                r.vel[0],
                r.vel[1],
                r.heading[0],
                r.heading[1],
                r.speed,
                r.inv_mass,
            ] {
                w.f32(v);
            }
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let config = CrowdConfig {
            players: r.u16()?,
            entities: r.u16()?,
            half_extent: r.f32()?,
            recycle_interval: r.u32()?,
            seed: r.u64()?,
        };
        config
            .validate()
            .map_err(|_| DetStateError::bad_value("crowd config"))?;
        let tick = r.u32()?;
        let rng = r.u64()?;
        let contacts = r.u64()?;
        let bodies = r.seq(|r| r.state::<BroadBody>())?;
        let rows = r.seq(|r| {
            let code = r.u8()?;
            let kind = BodyKind::from_code(code)
                .ok_or_else(|| DetStateError::bad_value(format_args!("body kind {code}")))?;
            Ok(CrowdRow {
                kind,
                vel: [r.f32()?, r.f32()?],
                heading: [r.f32()?, r.f32()?],
                speed: r.f32()?,
                inv_mass: r.f32()?,
            })
        })?;
        let n = usize::from(config.entities);
        if bodies.len() != n || rows.len() != n {
            return Err(DetStateError::bad_value(format_args!(
                "{} bodies and {} rows for {n} entities",
                bodies.len(),
                rows.len()
            )));
        }
        Ok(Self {
            config,
            tick,
            rng,
            bodies,
            rows,
            contacts,
            grid: DetBroadphase::new(config.broadphase()),
        })
    }
}
