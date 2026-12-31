// SPDX-License-Identifier: MPL-2.0
//! The ECS-free client-server soak at a 40-player match's scale: one [`NetServer`], 40 headless
//! [`NetClient`]s and about 900 replicated entities on the impaired in-process network, with no
//! `bevy_ecs` anywhere on the simulation path.
//!
//! The server owns its world in plain vectors. Each tick it steps 40 input-driven crafts, 860
//! drones on fixed orbits and the short-lived items of a burst (64 items every 4 s, each living
//! 0.5 to 2.5 s). It runs an all-pairs overlap pass over every entity
//! ([`UnifiedQueryWorld::overlap_into`] on a [`SliceBodyBackend`]). It then replicates through
//! [`ExternalReplication`] with a per-client budget (the transport's allowance), 30/10/2 Hz
//! distance tiers and a quantized transform record (a 3 x 18-bit position and a smallest-three
//! rotation). Each client predicts its own craft with the ECS-free [`PredictionDriver`] from the
//! server's own-state header and interpolates everything else with an [`ExternalInterpolator`].
//!
//! Rows are NETSOAK40's links: `clean`, `rtt60` (1 % loss), `rtt150` (3 % loss, 20 ms jitter,
//! 1 % reorder, 1 % duplicates) and `thin` (`rtt60` plus a 64 kbit/s uplink with a 2,000 B queue
//! for five clients). Time is virtual (1 ms steps of [`ImpairedNet`]); the stage timings are
//! wall-clock measurements of that virtual run.
//!
//! - The light tests run in CI (debug): 40 clients for a few simulated seconds, and two negative
//!   controls that plant a stale server record and a client sim drift and must be caught.
//! - `soak_900_rows` (ignored) is the full run:
//!   `REGIA_900_ROW=clean|rtt60|rtt150|thin|all REGIA_900_SECS=600 cargo test --release
//!   -p regia_net_soak --no-default-features --test nine_hundred_ecs_free -- --ignored
//!   --nocapture soak_900_rows`. `REGIA_900_OUT=<file>` writes the numbers as JSON lines.
//!   The wall-clock targets (server tick p95, client sim per frame) are reported and only judged
//!   with `REGIA_900_ENFORCE_TIME=1`. `REGIA_900_SEND_EVERY=1` sends replication every tick
//!   (60 Hz) instead of every second tick. `REGIA_900_MULTI=1` lets each client take several
//!   datagrams per send, up to its byte budget. `REGIA_900_ENCODE_THREADS=<n>` sets the
//!   replication's send workers (`1` sends with `send_tick`, the clients one after another; any
//!   other count sends with `send_tick_parallel` on that many workers; unset or `0` uses one per
//!   compute-pool thread).
//!
//! Its own test binary: it installs a counting global allocator for the live-heap window.

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeMap, BTreeSet};
use std::f32::consts::{PI, TAU};
use std::io::Write as _;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Instant;

use glam::{Quat, Vec3};
use regia_net::external_replication::{
    ExternalAck, ExternalClass, ExternalConfig, ExternalInterpolator, ExternalPacket, ExternalReplication,
    ExternalSource, InterpolatorConfig,
};
use regia_net::interest::{RateTiers, RelevanceShape};
use regia_net::{
    Channel, ClientConfig, ClientEvent, DriverReconcile, DriverSettings, FieldDef, FieldKind, FieldValue,
    NetClient, NetGame, NetServer, NetTick, PeerId, PredictedSim, PredictionDriver, ServerConfig,
    ServerEvent, SnapshotSchema,
};
use regia_net_soak::impair::{Direction, EndpointId, ImpairedNet, ImpairedSocket, LinkSpec};
use regia_phys_core::linalg::{Transform as PhysTransform, Vec3 as PhysVec3};
use regia_phys_core::query::unified::{
    BodyEntry, EmptyStaticBackend, OverlapQuery, QueryFilter, QueryHit, SliceBodyBackend, UnifiedQueryWorld,
};
use regia_phys_core::{BodyType, Mode, Shape};

/// Built with `--no-default-features`, `regia_net` has no ECS half. Referencing this fails the
/// build when that feature is off and `regia_net` still compiled its ECS half.
#[cfg(not(feature = "ecs"))]
const NO_ECS_IN_THIS_BUILD: () = assert!(!regia_net::ECS_FEATURE);

// ---------------------------------------------------------------------------------------------
// Live heap
// ---------------------------------------------------------------------------------------------

struct Counting;

static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);

// SAFETY: forwards to the system allocator; only counts live bytes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) };
        LIVE_BYTES.fetch_sub(layout.size() as i64, Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            LIVE_BYTES.fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed);
        }
        p
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn live_bytes() -> i64 {
    LIVE_BYTES.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------------------------
// The game
// ---------------------------------------------------------------------------------------------

struct Match;

impl NetGame for Match {
    type Message = Vec<u8>;
    /// Bits 0-7 throttle (`i8`), bits 8-15 turn (`i8`), bit 16 freeze.
    type Input = u32;
    /// The client's index.
    type JoinData = u8;
    const GAME_ID: &'static str = "regia.test.soak900";
    const PROTOCOL_VERSION: u32 = 1;
}

const TICK_HZ: u64 = 60;
const DT: f32 = 1.0 / 60.0;
/// Replication sends every second tick (30 Hz) unless `REGIA_900_SEND_EVERY` says otherwise.
const SEND_EVERY: u32 = 2;
/// The middle rate tier's rate; the near tier is every send, the far tier 2 Hz.
const MID_TIER_HZ: u64 = 10;
const ARENA_M: f32 = 1000.0;
const DRONE_BASE: u32 = 1_000;
const ITEM_BASE: u32 = 100_000;
const BURST_EVERY_TICKS: u64 = 240;
const BURST_ITEMS: u32 = 64;
/// Replication's largest packet: with the 37-byte own-state header the message stays inside one
/// sealed datagram.
const REPL_PACKET_BYTES: usize = 1_080;
const MSG_OWN_STATE: u8 = 1;
const MSG_EVENT: u8 = 2;
const MSG_ACK: u8 = 3;
/// Tag, tick (`u64`), position, velocity and heading.
const OWN_HEADER_BYTES: usize = 1 + 8 + 12 + 12 + 4;
const FREEZE: u32 = 1 << 16;
/// IPv4 and UDP headers, counted on top of the impaired net's payload bytes.
const UDP_IP_BYTES: u64 = 28;
/// The client-side drain after the last moving tick: the world holds still while every client
/// receives the last records.
const DRAIN_MS: u64 = 3_000;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Craft {
    pos: Vec3,
    vel: Vec3,
    heading: f32,
}

fn input_parts(input: u32) -> (f32, f32) {
    let throttle = f32::from(i8::from_le_bytes([(input & 0xff) as u8]));
    let turn = f32::from(i8::from_le_bytes([((input >> 8) & 0xff) as u8]));
    (throttle / 127.0, turn / 127.0)
}

/// One craft tick: turn, thrust along the heading, linear drag, walls that reflect.
fn step_craft(c: &mut Craft, input: u32, drag: f32) {
    if input & FREEZE != 0 {
        c.vel = Vec3::ZERO;
        return;
    }
    let (throttle, turn) = input_parts(input);
    c.heading += turn * 1.6 * DT;
    if c.heading > PI {
        c.heading -= TAU;
    } else if c.heading < -PI {
        c.heading += TAU;
    }
    let forward = Vec3::new(c.heading.cos(), 0.0, c.heading.sin());
    c.vel += forward * (throttle * 24.0 * DT);
    c.vel *= 1.0 - drag * DT;
    c.pos += c.vel * DT;
    for (p, v) in [(&mut c.pos.x, &mut c.vel.x), (&mut c.pos.z, &mut c.vel.z)] {
        if *p > ARENA_M {
            *p = ARENA_M;
            *v = -v.abs();
        } else if *p < -ARENA_M {
            *p = -ARENA_M;
            *v = v.abs();
        }
    }
}

const DRAG: f32 = 0.5;

/// A client's steering: a fresh throttle and turn every 1.5 s from the client's own sequence,
/// frozen from the drain tick on.
fn client_input(idx: usize, tick: u64, drain_tick: u64) -> u32 {
    if tick >= drain_tick {
        return FREEZE;
    }
    let mut r = Rng::new(0x5EED_0900 ^ ((idx as u64) << 32) ^ (tick / 90));
    let throttle = (r.below(188) as i32 - 60) as i8;
    let turn = (r.below(255) as i32 - 127) as i8;
    u32::from(throttle.to_le_bytes()[0]) | (u32::from(turn.to_le_bytes()[0]) << 8)
}

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        let mut r = Self(seed);
        r.next();
        r
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }
}

/// The client's prediction of its own craft.
struct CraftSim {
    drag: f32,
}

impl PredictedSim for CraftSim {
    type State = Craft;
    type Input = u32;

    fn step(&mut self, state: &mut Craft, _tick: u64, input: &u32, _first_run: bool) {
        step_craft(state, *input, self.drag);
    }

    fn matches(&self, predicted: &Craft, server: &Craft) -> bool {
        predicted.pos.distance(server.pos) <= 1e-3 && predicted.vel.distance(server.vel) <= 1e-3
    }

    fn error_m(&self, predicted: &Craft, server: &Craft) -> f32 {
        predicted.pos.distance(server.pos)
    }

    fn pose(&self, state: &Craft) -> (Vec3, Quat) {
        (state.pos, Quat::from_rotation_y(-state.heading))
    }
}

fn encode_own_state(tick: u64, c: &Craft, out: &mut Vec<u8>) {
    out.push(MSG_OWN_STATE);
    out.extend_from_slice(&tick.to_le_bytes());
    for v in [c.pos, c.vel] {
        for f in v.to_array() {
            out.extend_from_slice(&f.to_le_bytes());
        }
    }
    out.extend_from_slice(&c.heading.to_le_bytes());
}

fn decode_own_state(m: &[u8]) -> Option<(u64, Craft)> {
    if m.len() < OWN_HEADER_BYTES || m[0] != MSG_OWN_STATE {
        return None;
    }
    let tick = u64::from_le_bytes(m[1..9].try_into().ok()?);
    let f = |i: usize| -> Option<f32> { Some(f32::from_le_bytes(m[9 + 4 * i..13 + 4 * i].try_into().ok()?)) };
    Some((
        tick,
        Craft {
            pos: Vec3::new(f(0)?, f(1)?, f(2)?),
            vel: Vec3::new(f(3)?, f(4)?, f(5)?),
            heading: f(6)?,
        },
    ))
}

// ---------------------------------------------------------------------------------------------
// The server's world
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Drone {
    center: Vec3,
    radius: f32,
    rate: f32,
    phase: f32,
    pos: Vec3,
    rot: Quat,
}

#[derive(Clone, Copy, Debug)]
struct Item {
    pos: Vec3,
    vel: Vec3,
    dies: u64,
}

/// Planted faults for the negative controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    None,
    /// The server's record of the first drone stays at its spawn pose while the drone moves.
    StaleRecord,
    /// The clients predict with 2 % more drag than the server steps.
    ClientDrift,
}

struct World {
    crafts: Vec<Craft>,
    drones: Vec<Drone>,
    items: BTreeMap<u32, Item>,
    next_item: u32,
    stale_drone: Option<(Vec3, Quat)>,
}

const KIND_CRAFT: u32 = 0;
const KIND_DRONE: u32 = 1;
const KIND_ITEM: u32 = 2;

impl World {
    fn new(clients: usize, drones: usize, seed: u64, fault: Fault) -> Self {
        let crafts = (0..clients)
            .map(|i| {
                let a = i as f32 * TAU / clients as f32;
                Craft {
                    pos: Vec3::new(a.cos() * 600.0, 10.0, a.sin() * 600.0),
                    vel: Vec3::ZERO,
                    heading: a + PI / 2.0,
                }
            })
            .collect();
        let mut r = Rng::new(seed ^ 0xD80E);
        let drones: Vec<Drone> = (0..drones)
            .map(|_| {
                let mut d = Drone {
                    center: Vec3::new(
                        r.range(-900.0, 900.0),
                        r.range(20.0, 200.0),
                        r.range(-900.0, 900.0),
                    ),
                    radius: r.range(20.0, 120.0),
                    rate: r.range(0.05, 0.4),
                    phase: r.range(0.0, TAU),
                    pos: Vec3::ZERO,
                    rot: Quat::IDENTITY,
                };
                orbit(&mut d, 0);
                d
            })
            .collect();
        let stale_drone = (fault == Fault::StaleRecord).then(|| (drones[0].pos, drones[0].rot));
        Self {
            crafts,
            drones,
            items: BTreeMap::new(),
            next_item: ITEM_BASE,
            stale_drone,
        }
    }

    /// The true pose of `key` (never the planted stale record).
    fn truth(&self, key: u32) -> Option<(Vec3, Quat, u32)> {
        if key < DRONE_BASE {
            let c = self.crafts.get(key as usize)?;
            Some((c.pos, Quat::from_rotation_y(-c.heading), KIND_CRAFT))
        } else if key < ITEM_BASE {
            let d = self.drones.get((key - DRONE_BASE) as usize)?;
            Some((d.pos, d.rot, KIND_DRONE))
        } else {
            let it = self.items.get(&key)?;
            Some((it.pos, Quat::IDENTITY, KIND_ITEM))
        }
    }

    fn keys(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.crafts.len() as u32)
            .chain((0..self.drones.len() as u32).map(|i| DRONE_BASE + i))
            .chain(self.items.keys().copied())
    }
}

fn orbit(d: &mut Drone, tick: u64) {
    let a = d.phase + d.rate * tick as f32 * DT;
    d.pos = d.center + Vec3::new(a.cos() * d.radius, 0.0, a.sin() * d.radius);
    d.rot = Quat::from_rotation_y(-a);
}

impl ExternalSource<u32> for World {
    fn priority(&self, key: u32, _client: PeerId, _distance: Option<f32>) -> f32 {
        if key < DRONE_BASE {
            4.0
        } else if key >= ITEM_BASE {
            2.0
        } else {
            1.0
        }
    }

    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        let (pos, rot, kind) = match (key, self.stale_drone) {
            (DRONE_BASE, Some((p, q))) => (p, q, KIND_DRONE),
            _ => self.truth(key).unwrap_or((Vec3::ZERO, Quat::IDENTITY, KIND_ITEM)),
        };
        out.push(FieldValue::Vec3(pos));
        out.push(FieldValue::Quat(rot));
        out.push(FieldValue::Enum(kind));
    }
}

const POS_MIN: Vec3 = Vec3::new(-1100.0, -50.0, -1100.0);
const POS_MAX: Vec3 = Vec3::new(1100.0, 450.0, 1100.0);
const POS_BITS: u32 = 18;

/// The quantized transform record: position, smallest-three rotation, kind.
fn schema() -> SnapshotSchema {
    SnapshotSchema::new(vec![
        FieldDef::new(
            "pos",
            FieldKind::Vec3Quantised {
                min: POS_MIN,
                max: POS_MAX,
                bits: POS_BITS,
            },
        ),
        FieldDef::new("rot", FieldKind::QuatSmallestThree { bits: 10 }),
        FieldDef::new("kind", FieldKind::Enum { variants: 3 }),
    ])
    .expect("the record schema is valid")
}

fn replication_config(send_every: u32) -> ExternalConfig {
    let sends_per_s = TICK_HZ / u64::from(send_every.max(1));
    ExternalConfig {
        tick_hz: TICK_HZ as f64,
        send_every_ticks: send_every,
        max_packet_bytes: REPL_PACKET_BYTES,
        classes: vec![ExternalClass {
            relevance: RelevanceShape::Spatial {
                radius: 1_600.0,
                hysteresis: 0.1,
            },
            priority: 1.0,
            rate_tiers: Some(RateTiers {
                near_m: 150.0,
                mid_m: 450.0,
                mid_every: (sends_per_s / MID_TIER_HZ).max(1) as u32,
                far_hz: 2.0,
            }),
            max_interval_ticks: None,
        }],
        ..ExternalConfig::default()
    }
}

/// The replication's send workers from `REGIA_900_ENCODE_THREADS` (unset: `0`, one per
/// compute-pool thread; `1`: the serial `send_tick`).
fn send_workers() -> usize {
    std::env::var("REGIA_900_ENCODE_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// The overlap pass: every listed query against every body, brute force (the shape a game's own
/// all-pairs pass has). Returns the hits found; hits only feed a count, no response.
struct Collide {
    bodies: Vec<BodyEntry<'static>>,
    hits: Vec<QueryHit>,
    craft: &'static Shape,
    drone: &'static Shape,
    item: &'static Shape,
    all_pairs: bool,
}

fn phys(v: Vec3) -> PhysVec3 {
    PhysVec3::new(v.x, v.y, v.z)
}

impl Collide {
    fn new(all_pairs: bool) -> Self {
        let leak = |r: f32| -> &'static Shape { Box::leak(Box::new(Shape::sphere(PhysVec3::ZERO, r))) };
        Self {
            bodies: Vec::with_capacity(2_048),
            hits: Vec::with_capacity(256),
            craft: leak(4.0),
            drone: leak(2.0),
            item: leak(0.3),
            all_pairs,
        }
    }

    fn run(&mut self, w: &World) -> u64 {
        self.bodies.clear();
        for key in w.keys() {
            let Some((pos, _, kind)) = w.truth(key) else {
                continue;
            };
            let shape = match kind {
                KIND_CRAFT => self.craft,
                KIND_DRONE => self.drone,
                _ => self.item,
            };
            self.bodies.push(BodyEntry {
                stable_id: u64::from(key),
                body_type: BodyType::Dynamic,
                layer_mask: 1,
                transform: PhysTransform::from_translation(phys(pos)),
                shape,
            });
        }
        let backend = SliceBodyBackend(&self.bodies);
        let world = UnifiedQueryWorld::new(&EmptyStaticBackend, &backend);
        let mut filter = QueryFilter {
            include_statics: false,
            ..QueryFilter::ALL
        };
        let crafts = w.crafts.len();
        let mut found = 0u64;
        for (i, b) in self.bodies.iter().enumerate() {
            if !self.all_pairs && i >= crafts {
                break;
            }
            filter.exclude_body = Some(b.stable_id);
            world.overlap_into(
                &OverlapQuery {
                    shape: b.shape,
                    transform: b.transform,
                },
                &filter,
                Mode::Fast,
                &mut self.hits,
            );
            found += self.hits.len() as u64;
        }
        found
    }
}

// ---------------------------------------------------------------------------------------------
// Rows and settings
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Clean,
    Rtt60,
    Rtt150,
    Thin,
}

impl Row {
    const ALL: [Self; 4] = [Self::Clean, Self::Rtt60, Self::Rtt150, Self::Thin];

    fn name(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Rtt60 => "rtt60-loss1",
            Self::Rtt150 => "rtt150-loss3-jitter20-reorder1-dup1",
            Self::Thin => "thin-uplink-5",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "clean" => Some(Self::Clean),
            "rtt60" => Some(Self::Rtt60),
            "rtt150" => Some(Self::Rtt150),
            "thin" => Some(Self::Thin),
            _ => None,
        }
    }

    fn link(self, client: usize) -> LinkSpec {
        let (latency_ms, loss, jitter_ms, reorder, duplicate) = match self {
            Self::Clean => (0, 0.0, 0, 0.0, 0.0),
            Self::Rtt60 | Self::Thin => (30, 0.01, 0, 0.0, 0.0),
            Self::Rtt150 => (75, 0.03, 20, 0.01, 0.01),
        };
        let down = Direction {
            latency_ms,
            loss,
            jitter_ms,
            reorder,
            duplicate,
            reorder_ms: 40,
            ..Direction::clean()
        };
        let mut up = down.clone();
        if self == Self::Thin && client < 5 {
            up.bandwidth_bps = 64_000;
            up.queue_bytes = 2_000;
        }
        LinkSpec {
            up,
            down,
            ..LinkSpec::default()
        }
    }

    /// Corrections allowed per confirmed-or-corrected server state.
    fn correction_bar(self) -> f64 {
        match self {
            Self::Clean | Self::Rtt60 => 0.01,
            Self::Rtt150 | Self::Thin => 0.03,
        }
    }
}

#[derive(Clone, Debug)]
struct Settings {
    row: Row,
    clients: usize,
    drones: usize,
    /// Simulated milliseconds of moving world; the drain follows.
    moving_ms: u64,
    join_wave: usize,
    join_every_ms: u64,
    /// Measurement window start after the last join.
    warmup_ms: u64,
    /// `(at_ms, clients)`: the first `clients` leave at `at_ms` and join again 1 s later.
    rejoin: Option<(u64, usize)>,
    all_pairs: bool,
    seed: u64,
    fault: Fault,
    /// Replication sends every this many ticks.
    send_every: u32,
    /// Each client may take several datagrams per send, up to its byte budget.
    multi: bool,
}

impl Settings {
    fn full(row: Row, secs: u64) -> Self {
        Self {
            row,
            clients: 40,
            drones: 860,
            moving_ms: secs * 1_000,
            join_wave: 10,
            join_every_ms: 2_000,
            warmup_ms: 10_000,
            rejoin: Some((secs * 500, 5)),
            all_pairs: true,
            seed: 0x900,
            fault: Fault::None,
            send_every: SEND_EVERY,
            multi: false,
        }
    }

    fn light(fault: Fault) -> Self {
        let small = fault != Fault::None;
        Self {
            row: Row::Rtt60,
            clients: if small { 8 } else { 40 },
            drones: if small { 292 } else { 860 },
            moving_ms: if small { 6_000 } else { 9_000 },
            join_wave: 10,
            join_every_ms: 400,
            warmup_ms: 1_500,
            rejoin: (!small).then_some((5_000, 2)),
            all_pairs: false,
            seed: 0x901,
            fault,
            send_every: SEND_EVERY,
            multi: false,
        }
    }

    fn join_at(&self, idx: usize) -> u64 {
        200 + (idx / self.join_wave.max(1)) as u64 * self.join_every_ms
    }

    fn window_start_ms(&self) -> u64 {
        self.join_at(self.clients.saturating_sub(1)) + self.warmup_ms
    }
}

// ---------------------------------------------------------------------------------------------
// Measurements
// ---------------------------------------------------------------------------------------------

/// A fixed-bucket histogram (allocated once, before the heap window).
struct Hist {
    buckets: Vec<u64>,
    width: f64,
    n: u64,
    max: f64,
}

impl Hist {
    fn new(width: f64, count: usize) -> Self {
        Self {
            buckets: vec![0; count],
            width,
            n: 0,
            max: 0.0,
        }
    }

    fn add(&mut self, v: f64) {
        let i = ((v / self.width) as usize).min(self.buckets.len() - 1);
        self.buckets[i] += 1;
        self.n += 1;
        self.max = self.max.max(v);
    }

    /// The upper edge of the bucket holding the `p` quantile (the max for the top bucket).
    fn pct(&self, p: f64) -> f64 {
        if self.n == 0 {
            return 0.0;
        }
        let want = ((self.n as f64) * p).ceil().max(1.0) as u64;
        let mut seen = 0;
        for (i, b) in self.buckets.iter().enumerate() {
            seen += b;
            if seen >= want {
                return ((i + 1) as f64 * self.width).min(self.max);
            }
        }
        self.max
    }

    fn spread(&self) -> String {
        format!(
            "{{\"p50\":{:.3},\"p95\":{:.3},\"p99\":{:.3},\"max\":{:.3},\"n\":{}}}",
            self.pct(0.50),
            self.pct(0.95),
            self.pct(0.99),
            self.max,
            self.n
        )
    }
}

/// Server stage timings in microseconds.
struct StageTimes {
    receive: Hist,
    events: Hist,
    sim: Hist,
    collide: Hist,
    replicate: Hist,
    send: Hist,
    tick: Hist,
    tick_no_collide: Hist,
}

impl StageTimes {
    fn new() -> Self {
        let h = || Hist::new(10.0, 50_000);
        Self {
            receive: h(),
            events: h(),
            sim: h(),
            collide: h(),
            replicate: h(),
            send: h(),
            tick: h(),
            tick_no_collide: h(),
        }
    }
}

#[derive(Debug)]
struct Bar {
    id: &'static str,
    passed: bool,
    detail: String,
}

struct Numbers {
    row: &'static str,
    settings: String,
    server_ticks: u64,
    stages: StageTimes,
    client_sim_us: Hist,
    down_bps: Hist,
    up_bps: Hist,
    burst_tick_total: Hist,
    burst_client_msg: Hist,
    steady_tick_total: Hist,
    steady_client_msg: Hist,
    corrections: u64,
    resets: u64,
    server_states: u64,
    window_s: f64,
    backlog_max: u64,
    joins_ms: Vec<u64>,
    rejoins_ms: Vec<u64>,
    rejoins_expected: usize,
    desync_missing: u64,
    desync_stale: u64,
    record_mismatches: u64,
    prediction_mismatches: u64,
    checked_records: u64,
    heap_start: i64,
    heap_end: i64,
    heap_peak: i64,
    net_stats_heap_growth: i64,
    involuntary_ends: u64,
    send_errors: u64,
    decode_errors: u64,
    repl_bytes: u64,
    header_bytes: u64,
    event_bytes: u64,
    wire_down_bytes: u64,
    wire_up_bytes: u64,
    entities_max: usize,
    omitted: u64,
    tier_held: u64,
    tier_sent: [u64; 3],
    budget_skips: u64,
    contacts: u64,
    bursts: u64,
    /// Age in ms of each relevant record's newest received tick, sampled once per second,
    /// by distance tier (near, mid, far).
    record_age_ms: [Hist; 3],
}

impl Numbers {
    fn corrections_per_s(&self) -> f64 {
        (self.corrections + self.resets) as f64 / self.window_s.max(1e-9)
    }

    fn correction_ratio(&self) -> f64 {
        (self.corrections + self.resets) as f64 / self.server_states.max(1) as f64
    }

    fn heap_growth(&self) -> i64 {
        self.heap_end - self.heap_start - self.net_stats_heap_growth
    }

    fn json(&self) -> String {
        let pct = |v: &[u64], p: f64| -> u64 {
            let mut s = v.to_vec();
            s.sort_unstable();
            s.get(((s.len() as f64 * p).ceil() as usize).saturating_sub(1))
                .copied()
                .unwrap_or(0)
        };
        let s = &self.stages;
        format!(
            concat!(
                "{{\"row\":\"{}\",\"settings\":\"{}\",\"server_ticks\":{},",
                "\"tick_us\":{},\"tick_no_collide_us\":{},\"receive_us\":{},\"events_us\":{},\"sim_us\":{},",
                "\"collide_us\":{},\"replicate_us\":{},\"send_us\":{},\"client_sim_us\":{},",
                "\"down_bytes_per_client_s\":{},\"up_bytes_per_client_s\":{},",
                "\"burst_tick_total_bytes\":{},\"burst_client_msg_bytes\":{},",
                "\"steady_tick_total_bytes\":{},\"steady_client_msg_bytes\":{},",
                "\"corrections\":{},\"resets\":{},\"server_states\":{},\"corrections_per_s\":{:.4},",
                "\"correction_ratio\":{:.5},\"reliable_backlog_max\":{},",
                "\"join_ms\":{{\"p50\":{},\"max\":{},\"n\":{}}},\"rejoin_ms\":{{\"p50\":{},\"max\":{},\"n\":{},\"expected\":{}}},",
                "\"desync_missing\":{},\"desync_stale\":{},\"record_mismatches\":{},\"prediction_mismatches\":{},",
                "\"checked_records\":{},\"heap_start\":{},\"heap_end\":{},\"heap_peak\":{},",
                "\"net_stats_heap_growth\":{},\"heap_growth\":{},\"involuntary_ends\":{},\"send_errors\":{},",
                "\"decode_errors\":{},\"repl_bytes\":{},\"own_state_header_bytes\":{},\"reliable_event_bytes\":{},",
                "\"wire_down_bytes\":{},\"wire_up_bytes\":{},\"entities_max\":{},\"omitted\":{},\"tier_held\":{},",
                "\"tier_sent\":[{},{},{}],\"budget_skips\":{},\"contacts\":{},\"bursts\":{},",
                "\"record_age_ms\":{{\"near\":{},\"mid\":{},\"far\":{}}}}}"
            ),
            self.row,
            self.settings,
            self.server_ticks,
            s.tick.spread(),
            s.tick_no_collide.spread(),
            s.receive.spread(),
            s.events.spread(),
            s.sim.spread(),
            s.collide.spread(),
            s.replicate.spread(),
            s.send.spread(),
            self.client_sim_us.spread(),
            self.down_bps.spread(),
            self.up_bps.spread(),
            self.burst_tick_total.spread(),
            self.burst_client_msg.spread(),
            self.steady_tick_total.spread(),
            self.steady_client_msg.spread(),
            self.corrections,
            self.resets,
            self.server_states,
            self.corrections_per_s(),
            self.correction_ratio(),
            self.backlog_max,
            pct(&self.joins_ms, 0.5),
            self.joins_ms.iter().max().copied().unwrap_or(0),
            self.joins_ms.len(),
            pct(&self.rejoins_ms, 0.5),
            self.rejoins_ms.iter().max().copied().unwrap_or(0),
            self.rejoins_ms.len(),
            self.rejoins_expected,
            self.desync_missing,
            self.desync_stale,
            self.record_mismatches,
            self.prediction_mismatches,
            self.checked_records,
            self.heap_start,
            self.heap_end,
            self.heap_peak,
            self.net_stats_heap_growth,
            self.heap_growth(),
            self.involuntary_ends,
            self.send_errors,
            self.decode_errors,
            self.repl_bytes,
            self.header_bytes,
            self.event_bytes,
            self.wire_down_bytes,
            self.wire_up_bytes,
            self.entities_max,
            self.omitted,
            self.tier_held,
            self.tier_sent[0],
            self.tier_sent[1],
            self.tier_sent[2],
            self.budget_skips,
            self.contacts,
            self.bursts,
            self.record_age_ms[0].spread(),
            self.record_age_ms[1].spread(),
            self.record_age_ms[2].spread(),
        )
    }

    /// The bars that do not read the wall clock.
    fn bars(&self, full: bool, row: Row) -> Vec<Bar> {
        let mut bars = vec![
            Bar {
                id: "desync",
                passed: self.desync_missing == 0
                    && self.desync_stale == 0
                    && self.record_mismatches == 0
                    && self.prediction_mismatches == 0
                    && self.checked_records > 0,
                detail: format!(
                    "missing {} stale {} record mismatches {} prediction mismatches {} of {} records",
                    self.desync_missing,
                    self.desync_stale,
                    self.record_mismatches,
                    self.prediction_mismatches,
                    self.checked_records
                ),
            },
            Bar {
                id: "corrections",
                passed: self.correction_ratio() <= row.correction_bar(),
                detail: format!(
                    "{} corrections + {} resets of {} server states ({:.3} %, bar {} %)",
                    self.corrections,
                    self.resets,
                    self.server_states,
                    self.correction_ratio() * 100.0,
                    row.correction_bar() * 100.0
                ),
            },
            Bar {
                id: "reconnect",
                passed: self.rejoins_ms.len() == self.rejoins_expected
                    && self.rejoins_ms.iter().all(|&ms| ms <= 5_000),
                detail: format!(
                    "{:?} ms of {} rejoins (bar 5000 ms each)",
                    self.rejoins_ms, self.rejoins_expected
                ),
            },
            Bar {
                id: "reliable_backlog",
                passed: self.backlog_max <= 256,
                detail: format!("{} queued fragments at most (bar 256)", self.backlog_max),
            },
            Bar {
                id: "involuntary_disconnects",
                passed: self.involuntary_ends == 0,
                detail: format!("{}", self.involuntary_ends),
            },
            Bar {
                id: "send_errors",
                passed: self.send_errors == 0 && self.decode_errors == 0,
                detail: format!(
                    "{} send errors, {} decode errors",
                    self.send_errors, self.decode_errors
                ),
            },
        ];
        if full {
            bars.push(Bar {
                id: "bytes_per_client",
                passed: self.down_bps.pct(0.95) <= 55.0 * 1024.0,
                detail: format!(
                    "down p95 {:.0} B/s peak {:.0} (bar 56320 B/s)",
                    self.down_bps.pct(0.95),
                    self.down_bps.max
                ),
            });
            bars.push(Bar {
                id: "heap",
                passed: self.heap_growth() <= 8 << 20,
                detail: format!("{} B growth over the window (bar 8 MiB)", self.heap_growth()),
            });
        }
        bars
    }
}

// ---------------------------------------------------------------------------------------------
// Clients
// ---------------------------------------------------------------------------------------------

struct Client {
    idx: usize,
    ep: EndpointId,
    net: Option<NetClient<Match, ImpairedSocket>>,
    driver: PredictionDriver<CraftSim>,
    interp: ExternalInterpolator<u32>,
    leaving: bool,
    connect_at: Option<u64>,
    joins_done: usize,
    rejoin_at: Option<u64>,
    next_frame_ms: u64,
    scratch: Vec<FieldValue>,
    msg: Vec<u8>,
}

fn new_driver(fault: Fault) -> PredictionDriver<CraftSim> {
    let drag = if fault == Fault::ClientDrift {
        DRAG * 1.02
    } else {
        DRAG
    };
    PredictionDriver::new(CraftSim { drag }, DriverSettings::default(), Craft::default())
}

fn new_interp() -> ExternalInterpolator<u32> {
    ExternalInterpolator::new(schema(), InterpolatorConfig::default())
}

fn server_addr() -> SocketAddr {
    SocketAddr::from(([10, 90, 0, 1], 40_000))
}

fn client_addr(i: usize) -> SocketAddr {
    SocketAddr::from(([10, 91, (i / 200) as u8, (i % 200) as u8 + 2], 40_000))
}

fn client_config(idx: usize) -> ClientConfig {
    ClientConfig {
        name: format!("c{idx}"),
        ..ClientConfig::default()
    }
}

// ---------------------------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------------------------

fn run(s: &Settings) -> Numbers {
    let net = ImpairedNet::new(s.seed);
    let server_ep = net
        .add_endpoint(server_addr(), LinkSpec::default())
        .expect("the server endpoint binds");
    let config = ServerConfig {
        max_peers: s.clients + 8,
        tick_rate_hz: TICK_HZ as u32,
        ..ServerConfig::default()
    };
    let mut server: NetServer<Match, ImpairedSocket> =
        NetServer::with_secret(net.socket(server_ep), config, [9; 32]);
    server.set_spread_unreliable(true);
    let mut repl: ExternalReplication<u32> =
        ExternalReplication::new(schema(), replication_config(s.send_every))
            .expect("the replication config is valid");
    let workers = send_workers();
    repl.set_send_workers(workers);
    let mut world = World::new(s.clients, s.drones, s.seed, s.fault);
    let mut collide = Collide::new(s.all_pairs);

    let mut clients: Vec<Client> = (0..s.clients)
        .map(|idx| Client {
            idx,
            ep: net
                .add_endpoint(client_addr(idx), s.row.link(idx))
                .expect("a client endpoint binds"),
            net: None,
            driver: new_driver(s.fault),
            interp: new_interp(),
            leaving: false,
            connect_at: None,
            joins_done: 0,
            rejoin_at: Some(s.join_at(idx)),
            next_frame_ms: s.join_at(idx) + (idx as u64 % 16),
            scratch: Vec::with_capacity(8),
            msg: Vec::with_capacity(REPL_PACKET_BYTES + OWN_HEADER_BYTES),
        })
        .collect();

    let drain_tick = s.moving_ms * TICK_HZ / 1_000;
    let end_ms = s.moving_ms + DRAIN_MS;
    let window_start = s.window_start_ms();
    let burst_stop_tick = drain_tick.saturating_sub(200);

    let mut n = Numbers {
        row: s.row.name(),
        settings: format!(
            "clients {} drones {} moving {} ms all_pairs {} fault {:?} send_every {} multi {}",
            s.clients, s.drones, s.moving_ms, s.all_pairs, s.fault, s.send_every, s.multi
        ),
        server_ticks: 0,
        stages: StageTimes::new(),
        client_sim_us: Hist::new(5.0, 20_000),
        down_bps: Hist::new(64.0, 4_096),
        up_bps: Hist::new(16.0, 4_096),
        burst_tick_total: Hist::new(256.0, 1_024),
        burst_client_msg: Hist::new(16.0, 256),
        steady_tick_total: Hist::new(256.0, 1_024),
        steady_client_msg: Hist::new(16.0, 256),
        corrections: 0,
        resets: 0,
        server_states: 0,
        window_s: (s.moving_ms.saturating_sub(window_start)) as f64 / 1_000.0,
        backlog_max: 0,
        joins_ms: Vec::with_capacity(s.clients * 2),
        rejoins_ms: Vec::with_capacity(s.clients),
        rejoins_expected: s.rejoin.map_or(0, |(_, k)| k.min(s.clients)),
        desync_missing: 0,
        desync_stale: 0,
        record_mismatches: 0,
        prediction_mismatches: 0,
        checked_records: 0,
        heap_start: 0,
        heap_end: 0,
        heap_peak: 0,
        net_stats_heap_growth: 0,
        involuntary_ends: 0,
        send_errors: 0,
        decode_errors: 0,
        repl_bytes: 0,
        header_bytes: 0,
        event_bytes: 0,
        wire_down_bytes: 0,
        wire_up_bytes: 0,
        entities_max: 0,
        omitted: 0,
        tier_held: 0,
        tier_sent: [0; 3],
        budget_skips: 0,
        contacts: 0,
        bursts: 0,
        record_age_ms: [
            Hist::new(10.0, 3_000),
            Hist::new(10.0, 3_000),
            Hist::new(10.0, 3_000),
        ],
    };

    let mut peers: BTreeMap<PeerId, usize> = BTreeMap::new();
    let mut held_input = vec![0u32; s.clients];
    let mut packets: Vec<ExternalPacket> = Vec::with_capacity(s.clients);
    let mut got_packet = vec![false; s.clients];
    let mut msg = Vec::with_capacity(REPL_PACKET_BYTES + OWN_HEADER_BYTES);
    let mut rng = Rng::new(s.seed ^ 0x17E5);
    let mut last_burst_tick: Option<u64> = None;
    let mut next_tick: u64 = 0;
    let mut net_stats_heap_start = 0usize;
    let mut heap_window_open = false;
    let mut clients_counters: BTreeMap<PeerId, (u64, u64, [u64; 3], u64)> = BTreeMap::new();

    for now in 0..=end_ms {
        net.advance_to_ms(now);
        let in_window = now >= window_start && now < s.moving_ms;
        if now == window_start && !heap_window_open {
            heap_window_open = true;
            n.heap_start = live_bytes();
            n.heap_peak = n.heap_start;
            net_stats_heap_start = net.stats_heap_bytes();
        }
        if heap_window_open && now < s.moving_ms {
            n.heap_peak = n.heap_peak.max(live_bytes());
        }
        if now == s.moving_ms && heap_window_open {
            n.heap_end = live_bytes();
            n.net_stats_heap_growth = net.stats_heap_bytes() as i64 - net_stats_heap_start as i64;
        }

        // Leaves and (re)joins.
        if let Some((at, count)) = s.rejoin
            && now == at
        {
            for c in clients.iter_mut().take(count) {
                if let Some(cn) = c.net.as_mut() {
                    c.leaving = true;
                    cn.disconnect();
                    cn.flush(now);
                }
                c.net = None;
                c.rejoin_at = Some(now + 1_000);
            }
        }
        for c in &mut clients {
            if c.rejoin_at == Some(now) {
                c.rejoin_at = None;
                if c.joins_done > 0 {
                    net.rebind_now(c.ep);
                }
                c.driver = new_driver(s.fault);
                c.interp = new_interp();
                c.leaving = false;
                match NetClient::<Match, ImpairedSocket>::connect(
                    net.socket(c.ep),
                    server_addr(),
                    client_config(c.idx),
                    &(c.idx as u8),
                ) {
                    Ok(cn) => {
                        c.net = Some(cn);
                        c.connect_at = Some(now);
                        c.next_frame_ms = now;
                    }
                    Err(_) => n.send_errors += 1,
                }
            }
        }

        // The server tick.
        if now >= next_tick * 1_000 / TICK_HZ {
            let tick_started = Instant::now();
            let tick = server.driver().tick();
            {
                let _span = tracing::trace_span!("soak900_server_receive").entered();
                let t = Instant::now();
                server.receive(now);
                n.stages.receive.add(t.elapsed().as_secs_f64() * 1e6);
            }
            let t = Instant::now();
            {
                let _span = tracing::trace_span!("soak900_server_events").entered();
                while let Some(ev) = server.poll_event() {
                    match ev {
                        ServerEvent::PeerJoined { peer, join, .. }
                        | ServerEvent::PeerResumed { peer, join, .. } => {
                            let idx = usize::from(join).min(s.clients - 1);
                            peers.insert(peer, idx);
                            if repl.add_client(peer).is_err()
                                || repl.set_multi_datagram(peer, s.multi).is_err()
                            {
                                n.send_errors += 1;
                            }
                        }
                        ServerEvent::PeerLeft { peer, .. } => {
                            // A rejoined client may already hold a new peer for the same craft;
                            // its held input stays.
                            if let Some(idx) = peers.remove(&peer)
                                && !peers.values().any(|&i| i == idx)
                            {
                                held_input[idx] = 0;
                            }
                            if let Some(c) = repl.counters(peer) {
                                let e = clients_counters.entry(peer).or_default();
                                *e = (c.omitted, c.tier_held, c.tier_sent, c.budget_skips);
                            }
                            repl.remove_client(peer);
                        }
                        ServerEvent::Message { peer, message, .. } => {
                            if message.first() == Some(&MSG_ACK)
                                && let Some(ack) = ExternalAck::from_bytes(&message[1..])
                            {
                                let _ = repl.ack(peer, ack);
                            }
                        }
                        _ => {}
                    }
                }
            }
            n.stages.events.add(t.elapsed().as_secs_f64() * 1e6);

            let t = Instant::now();
            {
                let _span = tracing::trace_span!("soak900_server_sim").entered();
                let inputs = server.advance_tick(|_, _| {});
                for (peer, input) in &inputs {
                    if let Some(&idx) = peers.get(peer) {
                        held_input[idx] = *input;
                    }
                }
                for (idx, c) in world.crafts.iter_mut().enumerate() {
                    let input = if tick >= drain_tick {
                        FREEZE
                    } else {
                        held_input[idx]
                    };
                    step_craft(c, input, DRAG);
                }
                if tick < drain_tick {
                    for d in &mut world.drones {
                        orbit(d, tick);
                    }
                }
                // Items: move, expire, and a burst every few seconds near one craft.
                let mut expired = Vec::new();
                for (k, it) in &mut world.items {
                    if tick >= it.dies || tick >= drain_tick {
                        expired.push(*k);
                        continue;
                    }
                    it.vel.y -= 9.8 * DT;
                    it.pos += it.vel * DT;
                    if it.pos.y < 0.0 {
                        it.pos.y = 0.0;
                        it.vel.y = -it.vel.y * 0.4;
                    }
                }
                for k in expired {
                    world.items.remove(&k);
                    repl.remove(k);
                }
                if tick >= 300 && tick < burst_stop_tick && (tick - 300).is_multiple_of(BURST_EVERY_TICKS) {
                    let at = world.crafts[(n.bursts as usize) % world.crafts.len()].pos
                        + Vec3::new(30.0, 5.0, 0.0);
                    for _ in 0..BURST_ITEMS {
                        let a = rng.range(0.0, TAU);
                        let speed = rng.range(5.0, 25.0);
                        let key = world.next_item;
                        world.next_item += 1;
                        world.items.insert(
                            key,
                            Item {
                                pos: at,
                                vel: Vec3::new(a.cos() * speed, rng.range(5.0, 15.0), a.sin() * speed),
                                dies: tick + 30 + rng.below(121),
                            },
                        );
                    }
                    n.bursts += 1;
                    last_burst_tick = Some(tick);
                    let mut ev = vec![MSG_EVENT];
                    ev.extend_from_slice(&(n.bursts as u32).to_le_bytes());
                    ev.extend_from_slice(&(BURST_ITEMS as u16).to_le_bytes());
                    for f in at.to_array() {
                        ev.extend_from_slice(&f.to_le_bytes());
                    }
                    for &peer in peers.keys() {
                        if server.send(peer, Channel::GAME_RPC, &ev).is_err() {
                            n.send_errors += 1;
                        } else {
                            n.event_bytes += ev.len() as u64;
                        }
                    }
                }
            }
            n.stages.sim.add(t.elapsed().as_secs_f64() * 1e6);

            let t = Instant::now();
            {
                let _span = tracing::trace_span!("soak900_server_collide").entered();
                n.contacts += collide.run(&world);
            }
            let collide_us = t.elapsed().as_secs_f64() * 1e6;
            n.stages.collide.add(collide_us);

            let t = Instant::now();
            let is_send = tick.is_multiple_of(u64::from(s.send_every.max(1)));
            {
                let _span = tracing::trace_span!("soak900_server_replicate").entered();
                packets.clear();
                if is_send {
                    for key in world.keys() {
                        if let Some((pos, _, _)) = world.truth(key)
                            && repl.upsert(key, pos, 0).is_err()
                        {
                            n.send_errors += 1;
                        }
                    }
                    n.entities_max = n.entities_max.max(repl.entity_count());
                    for (&peer, &idx) in &peers {
                        let _ = repl.set_viewpoints(peer, &[world.crafts[idx].pos]);
                        let _ = repl.set_allowance(peer, server.send_allowance(peer));
                    }
                    let sent = if workers == 1 {
                        repl.send_tick(NetTick(tick as u32), &world, &mut packets)
                    } else {
                        repl.send_tick_parallel(NetTick(tick as u32), &world, &mut packets)
                    };
                    if sent.is_err() {
                        n.send_errors += 1;
                    }
                }
            }
            n.stages.replicate.add(t.elapsed().as_secs_f64() * 1e6);

            let t = Instant::now();
            {
                let _span = tracing::trace_span!("soak900_server_send").entered();
                if is_send {
                    let in_burst = last_burst_tick.is_some_and(|b| tick < b + 60);
                    let mut total = 0u64;
                    got_packet.iter_mut().for_each(|g| *g = false);
                    for p in &packets {
                        let Some(&idx) = peers.get(&p.peer) else { continue };
                        got_packet[idx] = true;
                        msg.clear();
                        encode_own_state(tick, &world.crafts[idx], &mut msg);
                        msg.extend_from_slice(&p.bytes);
                        n.repl_bytes += p.bytes.len() as u64;
                        n.header_bytes += OWN_HEADER_BYTES as u64;
                        // With several datagrams per send the own-state header repeats on every
                        // datagram, so charge it per datagram (ADR-16291): the replication budget
                        // then also covers the header, keeping the wire inside the rate. The
                        // charge is gated on multi so a single-datagram send is byte-identical
                        // to before.
                        if s.multi && repl.charge_bytes(p.peer, OWN_HEADER_BYTES).is_err() {
                            n.send_errors += 1;
                        }
                        total += msg.len() as u64;
                        if in_window {
                            if in_burst {
                                n.burst_client_msg.add(msg.len() as f64);
                            } else {
                                n.steady_client_msg.add(msg.len() as f64);
                            }
                        }
                        if server.send(p.peer, Channel::Unreliable, &msg).is_err() {
                            n.send_errors += 1;
                        }
                    }
                    for (&peer, &idx) in &peers {
                        if got_packet[idx] {
                            continue;
                        }
                        msg.clear();
                        encode_own_state(tick, &world.crafts[idx], &mut msg);
                        n.header_bytes += OWN_HEADER_BYTES as u64;
                        total += msg.len() as u64;
                        if server.send(peer, Channel::Unreliable, &msg).is_err() {
                            n.send_errors += 1;
                        }
                    }
                    if in_window {
                        if in_burst {
                            n.burst_tick_total.add(total as f64);
                        } else {
                            n.steady_tick_total.add(total as f64);
                        }
                    }
                }
                server.flush(now);
            }
            n.stages.send.add(t.elapsed().as_secs_f64() * 1e6);
            let tick_us = tick_started.elapsed().as_secs_f64() * 1e6;
            if in_window {
                n.stages.tick.add(tick_us);
                n.stages.tick_no_collide.add(tick_us - collide_us);
            }
            n.server_ticks += 1;
            next_tick += 1;

            if tick.is_multiple_of(TICK_HZ) {
                let _span = tracing::trace_span!("soak900_server_backlog").entered();
                let backlog = server
                    .peer_rows()
                    .iter()
                    .map(|p| p.streams.iter().map(|st| st.queued_fragments as u64).sum::<u64>())
                    .max()
                    .unwrap_or(0);
                n.backlog_max = n.backlog_max.max(backlog);
            }

            // Record age: how old each joined client's newest copy of every relevant record is,
            // by distance tier. Shows which tiers starve when the per-send packet is full.
            if in_window && tick.is_multiple_of(TICK_HZ) {
                let _span = tracing::trace_span!("soak900_record_age").entered();
                for c in &mut clients {
                    if c.connect_at.is_some() {
                        continue;
                    }
                    let Some(peer) = c.net.as_ref().and_then(NetClient::peer_id) else {
                        continue;
                    };
                    let eye = world.crafts[c.idx].pos;
                    for key in repl.relevant(peer) {
                        let Some((pos, _, _)) = world.truth(key) else {
                            continue;
                        };
                        let Some(at) = c.interp.latest(key, &mut c.scratch) else {
                            continue;
                        };
                        let d = eye.distance(pos);
                        let tier = if d <= 150.0 {
                            0
                        } else if d <= 450.0 {
                            1
                        } else {
                            2
                        };
                        let age_ticks = tick.saturating_sub(u64::from(at.0));
                        n.record_age_ms[tier].add((age_ticks * 1_000 / TICK_HZ) as f64);
                    }
                }
            }

            // Join completion: the client predicts and holds every entity the server holds relevant
            // for it.
            for c in &mut clients {
                let (Some(at), Some(cn)) = (c.connect_at, c.net.as_ref()) else {
                    continue;
                };
                let Some(peer) = cn.peer_id() else { continue };
                if !c.driver.started() || repl.counters(peer).is_none_or(|k| k.packets == 0) {
                    continue;
                }
                let relevant = repl.relevant(peer);
                if relevant.is_empty()
                    || relevant
                        .iter()
                        .any(|&k| c.interp.latest(k, &mut c.scratch).is_none())
                {
                    continue;
                }
                if c.joins_done == 0 {
                    n.joins_ms.push(now - at);
                } else {
                    n.rejoins_ms.push(now - at);
                }
                c.joins_done += 1;
                c.connect_at = None;
            }
        } else {
            server.release_spread(now);
        }

        // Client frames at 60 Hz, each on its own phase.
        for c in &mut clients {
            if now < c.next_frame_ms {
                continue;
            }
            c.next_frame_ms = now + 16 + u64::from((now % 3) == 0);
            let Some(cn) = c.net.as_mut() else { continue };
            cn.receive(now);
            let t = Instant::now();
            let _span = tracing::trace_span!("soak900_client_frame").entered();
            let mut received = false;
            while let Some(ev) = cn.poll_event() {
                match ev {
                    ClientEvent::Ended(_) => {
                        if !c.leaving {
                            n.involuntary_ends += 1;
                        }
                    }
                    ClientEvent::Message { message, .. } => match message.first() {
                        Some(&MSG_OWN_STATE) => {
                            let Some((tick, state)) = decode_own_state(&message) else {
                                n.decode_errors += 1;
                                continue;
                            };
                            if !c.driver.started() {
                                c.driver.start(tick, &state);
                            } else {
                                let r = c.driver.on_server_state(tick, &state);
                                if in_window {
                                    match r {
                                        DriverReconcile::Corrected { .. } => {
                                            n.corrections += 1;
                                            n.server_states += 1;
                                        }
                                        DriverReconcile::Reset { .. } => {
                                            n.resets += 1;
                                            n.server_states += 1;
                                        }
                                        DriverReconcile::Confirmed => n.server_states += 1,
                                        _ => {}
                                    }
                                }
                            }
                            if message.len() > OWN_HEADER_BYTES {
                                match c.interp.receive(&message[OWN_HEADER_BYTES..]) {
                                    Ok(_) => received = true,
                                    Err(_) => n.decode_errors += 1,
                                }
                            }
                        }
                        Some(&MSG_EVENT) => {}
                        _ => n.decode_errors += 1,
                    },
                    _ => {}
                }
            }
            if received && let Some(ack) = c.interp.ack() {
                c.msg.clear();
                c.msg.push(MSG_ACK);
                c.msg.extend_from_slice(&ack.to_bytes());
                if cn.send(Channel::Unreliable, &c.msg).is_err() {
                    n.send_errors += 1;
                }
            }
            if cn.is_connected() {
                for tick in cn.due_input_ticks(now) {
                    let input = client_input(c.idx, tick, drain_tick);
                    if cn.send_input(tick, input).is_err() {
                        n.send_errors += 1;
                    }
                    if c.driver.started() {
                        if c.driver.client_tick() + 1 < tick {
                            c.driver.catch_up(tick - 1);
                        }
                        if c.driver.client_tick() + 1 == tick {
                            c.driver.predict(&input);
                        }
                    }
                }
            }
            c.interp.advance(1.0);
            for key in c.interp.keys() {
                let _ = c.interp.sample(key, &mut c.scratch);
            }
            c.driver.advance_visual();
            drop(_span);
            if in_window {
                n.client_sim_us.add(t.elapsed().as_secs_f64() * 1e6);
            }
            cn.flush(now);
        }
    }

    // Final state: the world has held still for the drain, so every client holds the server's
    // last record of every entity relevant to it, and its prediction equals the server's craft.
    for c in &clients {
        // A client that is not connected at the end holds nothing it can be checked on.
        let Some(peer) = c.net.as_ref().and_then(NetClient::peer_id) else {
            n.desync_missing += 1;
            continue;
        };
        let relevant: BTreeSet<u32> = repl.relevant(peer).into_iter().collect();
        let mut out = Vec::new();
        for &key in &relevant {
            n.checked_records += 1;
            let Some((pos, rot, kind)) = world.truth(key) else {
                n.desync_stale += 1;
                continue;
            };
            if c.interp.latest(key, &mut out).is_none() {
                n.desync_missing += 1;
                continue;
            }
            let ok = match out.as_slice() {
                [FieldValue::Vec3(p), FieldValue::Quat(q), FieldValue::Enum(k)] => {
                    p.distance(pos) <= 0.02 && q.dot(rot).abs() >= 0.9995 && *k == kind
                }
                _ => false,
            };
            if !ok {
                n.record_mismatches += 1;
            }
        }
        n.desync_stale += c.interp.keys().filter(|k| !relevant.contains(k)).count() as u64;
        if c.driver.state() != &world.crafts[c.idx] {
            n.prediction_mismatches += 1;
        }
    }

    // Bytes per client per second over the window, both ways (payload plus IP and UDP headers).
    let first_s = (window_start / 1_000) as usize;
    let last_s = (s.moving_ms / 1_000) as usize;
    for c in &clients {
        let st = net.stats(c.ep);
        let at = |v: &Vec<u64>, i: usize| v.get(i).copied().unwrap_or(0);
        for sec in first_s..last_s {
            let down =
                at(&st.down_offered_per_s, sec) + UDP_IP_BYTES * at(&st.down_offered_datagrams_per_s, sec);
            let up = at(&st.up_offered_per_s, sec) + UDP_IP_BYTES * at(&st.up_offered_datagrams_per_s, sec);
            n.down_bps.add(down as f64);
            n.up_bps.add(up as f64);
        }
        n.wire_down_bytes += st.down_offered_per_s.iter().sum::<u64>()
            + UDP_IP_BYTES * st.down_offered_datagrams_per_s.iter().sum::<u64>();
        n.wire_up_bytes += st.up_offered_per_s.iter().sum::<u64>()
            + UDP_IP_BYTES * st.up_offered_datagrams_per_s.iter().sum::<u64>();
    }
    for &peer in peers.keys() {
        if let Some(c) = repl.counters(peer) {
            clients_counters.insert(peer, (c.omitted, c.tier_held, c.tier_sent, c.budget_skips));
        }
    }
    for (omitted, held, sent, skips) in clients_counters.values() {
        n.omitted += omitted;
        n.tier_held += held;
        for (a, b) in n.tier_sent.iter_mut().zip(sent) {
            *a += b;
        }
        n.budget_skips += skips;
    }
    n
}

fn emit(n: &Numbers, bars: &[Bar]) {
    let line = n.json();
    println!("SOAK900 {line}");
    for b in bars {
        println!(
            "SOAK900 bar {} {} {}",
            b.id,
            if b.passed { "PASS" } else { "FAIL" },
            b.detail
        );
    }
    if let Ok(path) = std::env::var("REGIA_900_OUT")
        && let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

/// This target, built with `--no-default-features`, did not enable `ecs`.
#[cfg(not(feature = "ecs"))]
#[test]
fn ecs_feature_is_off() {
    let () = NO_ECS_IN_THIS_BUILD;
}

/// 40 clients and 900 entities for a few simulated seconds on the 60 ms, 1 % loss link: every
/// client joins, two leave and come back, the bursts replicate, and the end state matches.
#[test]
fn light_forty_clients_nine_hundred_entities() {
    let s = Settings::light(Fault::None);
    let n = run(&s);
    let bars = n.bars(false, s.row);
    emit(&n, &bars);
    assert_eq!(
        n.joins_ms.len(),
        s.clients,
        "every client completes its first join"
    );
    assert!(n.bursts > 0, "a burst spawned");
    assert!(
        n.entities_max >= 900,
        "about 900 entities replicate: {}",
        n.entities_max
    );
    assert!(n.repl_bytes > 0 && n.server_states > 0);
    for b in &bars {
        assert!(b.passed, "bar {} failed: {}", b.id, b.detail);
    }
}

/// The light run with several datagrams per send: joins, rejoins and the end state hold, and the
/// downlink stays within the light bars.
#[test]
fn light_forty_clients_multi_datagram() {
    let s = Settings {
        multi: true,
        ..Settings::light(Fault::None)
    };
    let n = run(&s);
    let bars = n.bars(false, s.row);
    emit(&n, &bars);
    assert_eq!(
        n.joins_ms.len(),
        s.clients,
        "every client completes its first join"
    );
    assert_eq!(n.send_errors, 0, "no replication call failed");
    assert!(
        n.entities_max >= 900,
        "about 900 entities replicate: {}",
        n.entities_max
    );
    for b in &bars {
        assert!(b.passed, "bar {} failed: {}", b.id, b.detail);
    }
}

/// Negative control: a server record that stays stale while its entity moves is a record mismatch
/// at the end check.
#[test]
fn light_stale_record_is_caught() {
    let n = run(&Settings::light(Fault::StaleRecord));
    emit(&n, &[]);
    assert!(n.checked_records > 0);
    assert!(n.record_mismatches > 0, "the stale record went unnoticed");
}

/// Negative control: a client sim that drifts from the server's is corrected well past the bar.
#[test]
fn light_client_drift_shows_corrections() {
    let s = Settings::light(Fault::ClientDrift);
    let n = run(&s);
    emit(&n, &[]);
    assert!(
        n.correction_ratio() > s.row.correction_bar(),
        "a drifting client sim stayed under the correction bar: {:.4}",
        n.correction_ratio()
    );
}

/// The full rows (600 simulated seconds by default); see the module docs for the command.
#[test]
#[ignore = "long soak: release build, about a minute of wall time per simulated minute"]
fn soak_900_rows() {
    let secs = std::env::var("REGIA_900_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(600);
    let rows: Vec<Row> = match std::env::var("REGIA_900_ROW").as_deref() {
        Ok("all") | Err(_) => Row::ALL.to_vec(),
        Ok(name) => vec![Row::parse(name).expect("REGIA_900_ROW is clean, rtt60, rtt150, thin or all")],
    };
    let enforce_time = std::env::var("REGIA_900_ENFORCE_TIME").is_ok_and(|v| v == "1");
    let send_every = std::env::var("REGIA_900_SEND_EVERY")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&v| v >= 1)
        .unwrap_or(SEND_EVERY);
    let multi = std::env::var("REGIA_900_MULTI").is_ok_and(|v| v == "1");
    let mut failed = Vec::new();
    for row in rows {
        let s = Settings {
            send_every,
            multi,
            ..Settings::full(row, secs)
        };
        let n = run(&s);
        let mut bars = n.bars(true, row);
        let tick_p95_ms = n.stages.tick.pct(0.95) / 1_000.0;
        let client_p95_ms = n.client_sim_us.pct(0.95) / 1_000.0;
        bars.push(Bar {
            id: "server_tick_p95_wall",
            passed: !enforce_time || tick_p95_ms <= 5.0,
            detail: format!("{tick_p95_ms:.3} ms (target 5 ms, judged only with REGIA_900_ENFORCE_TIME=1)"),
        });
        bars.push(Bar {
            id: "client_sim_p95_wall",
            passed: !enforce_time || client_p95_ms <= 2.0,
            detail: format!("{client_p95_ms:.3} ms per frame (target 2 ms)"),
        });
        emit(&n, &bars);
        failed.extend(
            bars.iter()
                .filter(|b| !b.passed)
                .map(|b| format!("{} {}: {}", row.name(), b.id, b.detail)),
        );
    }
    assert!(failed.is_empty(), "bars failed:\n{}", failed.join("\n"));
}
