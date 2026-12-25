// SPDX-License-Identifier: MPL-2.0
//! Measures what a game-owned simulation costs on the wire before the game replicates it.
//!
//! A game that keeps its own simulation (no `regia_ecs`) and replicates through
//! [`regia_net::external_replication`] records its state once per tick into a trace, and this tool
//! replays the trace through the real encoders: the transform record of the ECS path, the
//! acknowledged-baseline delta encoder and per-client priority budget of [`ExternalReplication`],
//! and the net-message codec for projectile spawn events. It prints a markdown report: bytes per
//! client per second (mean, p95, max over one-second windows), the largest packet, bytes per
//! record by entity kind, and under a budget the share of deferred records and the update age per
//! distance band.
//!
//! ```text
//! cargo run -p regia_net --example encode_trace                     # synthetic vehicle match
//! cargo run -p regia_net --example encode_trace -- --trace my.trace # your recorded states
//! ```
//!
//! # Options
//!
//! | Flag | Default | Meaning |
//! |---|---|---|
//! | `--trace <file>` | synthetic | Read a recorded trace instead of generating one |
//! | `--write-trace <file>` | | Write the trace that was measured (the synthetic one, to start from) |
//! | `--seconds <s>` | 30 | Length of the synthetic trace |
//! | `--seed <n>` | 1 | Seed of the synthetic trace and of packet loss |
//! | `--send-hz <a,b>` | 20,30 | Send rates to measure (each must divide the trace rate) |
//! | `--budget-kib <k>` | 32 | Per-client budget of the budgeted rows, KiB/s |
//! | `--mtu <bytes>` | 1200 | Largest packet of the budgeted rows |
//! | `--rtt-ms <ms>` | 100 | Round trip: acknowledgements reach the server this late |
//! | `--loss <p>` | 0 | Share of state packets lost (deterministic) |
//! | `--event-kinds <a,b>` | 1,2 synthetic, none for files | Kinds also measured as spawn events |
//! | `--position-step <m>` | 0.001 | Position grid of the quantized rows |
//! | `--burst-kib <k>` | 55 | Per-client rate of the burst table, KiB/s |
//! | `--burst-packet <bytes>` | 32000 | Largest state packet of the burst table (the per-send target) |
//! | `--out <file>` | stdout | Write the report to a file |
//!
//! # Trace format (`regia-trace 1`)
//!
//! A UTF-8 text file, one statement per line; `#` starts a comment, blank lines are skipped.
//!
//! ```text
//! regia-trace 1
//! hz 60
//! kind 0 vehicle 1500 1          # kind <tag 0..=255> <name> [radius_m | world] [priority]
//! kind 1 shell 600 2
//! view 0 1                       # view <client> <entity>: the client's viewpoint follows it
//! tick 0
//! s 1 0 10 3 -4 0 0 0 1 12 0 0 00ff1003   # spawn: id kind px py pz rx ry rz rw vx vy vz [hex]
//! tick 1
//! u 1 10.2 3 -4 0 0.01 0 1 12 0 0 00ff1003 # update: id px py pz rx ry rz rw vx vy vz [hex]
//! d 7                                       # despawn: id
//! ```
//!
//! `hz` is the simulation tick rate. `tick` lines increase; ticks with no line carry no change.
//! An entity keeps its last state until an `u` line or a `d` line names it. The optional hex field
//! is the entity's opaque game bytes (health, ammo, flags), sent as they are. Floats are written in
//! Rust's shortest round-trip form, so a written trace reads back bit for bit.
//!
//! # Methods
//!
//! - **raw f32**: every relevant entity every send as id (4 B), kind (1 B), position, rotation and
//!   velocity as raw `f32` (40 B) and its opaque bytes. The cost of sending the simulation as is.
//! - **transform record, absolute**: the ECS path's quantized transform record
//!   ([`transform_record_bits`], `Movement` mode, spawn form) plus the id as a varint and the opaque
//!   bytes, every relevant entity every send.
//! - **transform record, delta**: the same record in its delta form against the previous send to
//!   that client (an ideal acknowledgement: no loss, no round trip).
//! - **external, acked deltas**: [`ExternalReplication`] with no budget and no rate tiers; the
//!   client acknowledges through an [`ExternalInterpolator`] one round trip later.
//! - **external, budgeted**: the same with the per-client budget, the packet size limit and the
//!   default distance rate tiers. Records that do not fit are deferred to a later send, never
//!   dropped; the age table shows how long.
//!
//! The modeled rows (raw and transform record) add the 10-byte packet header the delta encoder
//! writes, so every row counts the same framing.
//!
//! # Spawn events
//!
//! With `--event-kinds`, a second report section replicates those kinds as events instead of
//! entities: one [`ProjectileFired`] message on spawn (origin, direction, speed, tick, kind), which
//! the client integrates, and one [`ProjectileEnded`] on despawn, to the clients that got the
//! spawn. Messages are encoded with the net-message codec ([`encode_to_vec`]) and counted with
//! the session's reliable message framing (count, type index, target bit, sequence, length per
//! message); they ride in the game's own frame next to the state packet, so they add no packet
//! header. A spawn goes to the clients [`ExternalReplication::relevant_clients`] names for the
//! origin, the end to the clients that got the spawn. In the budgeted row the event bytes of each
//! send are taken from the client's budget with [`ExternalReplication::charge_bytes`] before the
//! state packet is packed, so state plus events stay within the rate.
//!
//! # Burst table
//!
//! The spawn-event section ends with a burst table at the `--burst-kib` rate and a
//! `--burst-packet` packet ceiling: per client and send the bytes sent (state packet plus event
//! messages; p99 and max), per client and one-second window the link rate (mean, p99, max KiB/s),
//! the share of deferred records and the update age of held entities (p99 and max in ticks, every
//! band), without a budget, under the budget with the events uncharged, and with them charged.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::process::ExitCode;

use glam::{Quat, Vec3};
use regia_net::NetMessage;
use regia_net::bits::varint_bits;
use regia_net::codec::{CodecContext, encode_to_vec};
use regia_net::external_replication::{
    ExternalAck, ExternalClass, ExternalConfig, ExternalInterpolator, ExternalPacket, ExternalReplication,
    ExternalSource, InterpolatorConfig,
};
use regia_net::interest::{RateTier, RateTiers, RelevanceShape, spatial_limit};
use regia_net::message::NetMessageRegistry;
use regia_net::model::{NetTick, PeerId};
use regia_net::replication::{NetTransform, TransformReplication, transform_record_bits};
use regia_net::snapshot_delta::{
    FieldDef, FieldKind, FieldValue, OUTER_HEADER_BYTES, SnapshotEncoder, SnapshotSchema, WorldSnapshot,
};

/// Hysteresis of every kind's relevance radius (the external path's default).
pub const HYSTERESIS: f32 = 0.1;

// ---------------------------------------------------------------------------------------------
// Trace
// ---------------------------------------------------------------------------------------------

/// One entity kind of a trace.
#[derive(Debug, Clone, PartialEq)]
pub struct KindInfo {
    /// The kind's tag in `s` lines.
    pub tag: u8,
    /// A display name (no spaces).
    pub name: String,
    /// Relevance radius in metres; `None`: relevant everywhere.
    pub radius_m: Option<f32>,
    /// Base priority of the budgeted rows (> 0).
    pub priority: f32,
}

/// An entity's state at one tick.
#[derive(Debug, Clone, PartialEq)]
pub struct Motion {
    /// Position in metres.
    pub position: Vec3,
    /// Rotation.
    pub rotation: Quat,
    /// Linear velocity in metres per second.
    pub velocity: Vec3,
    /// The game's own bytes, sent as they are.
    pub opaque: Vec<u8>,
}

/// One change in a trace tick.
#[derive(Debug, Clone, PartialEq)]
pub enum TraceEvent {
    /// An entity appears.
    Spawn {
        /// Entity id.
        id: u32,
        /// Kind tag.
        kind: u8,
        /// Its state.
        motion: Motion,
    },
    /// An entity's new state.
    Update {
        /// Entity id.
        id: u32,
        /// Its state.
        motion: Motion,
    },
    /// An entity goes away.
    Despawn {
        /// Entity id.
        id: u32,
    },
}

/// A recorded state trace.
#[derive(Debug, Clone, PartialEq)]
pub struct Trace {
    /// Simulation ticks per second.
    pub hz: u32,
    /// The entity kinds.
    pub kinds: Vec<KindInfo>,
    /// `(client, entity)`: each client's viewpoint follows that entity.
    pub views: Vec<(u32, u32)>,
    /// The changes of each tick, tick 0 first.
    pub ticks: Vec<Vec<TraceEvent>>,
}

/// A trace line that does not parse.
#[derive(Debug, Clone, PartialEq)]
pub struct TraceError {
    /// 1-based line number (0: the trace as a whole).
    pub line: usize,
    /// What is wrong.
    pub message: String,
}

impl std::fmt::Display for TraceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.line == 0 {
            write!(f, "trace: {}", self.message)
        } else {
            write!(f, "trace line {}: {}", self.line, self.message)
        }
    }
}

impl std::error::Error for TraceError {}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| s.get(i..i + 2).and_then(|b| u8::from_str_radix(b, 16).ok()))
        .collect()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn parse_motion(words: &[&str]) -> Result<Motion, String> {
    if words.len() != 10 && words.len() != 11 {
        return Err(format!(
            "expected 10 floats and optional hex bytes, got {} fields",
            words.len()
        ));
    }
    let mut f = [0.0f32; 10];
    for (slot, w) in f.iter_mut().zip(words) {
        *slot = w.parse::<f32>().map_err(|_| format!("`{w}` is not a number"))?;
        if !slot.is_finite() {
            return Err(format!("`{w}` is not finite"));
        }
    }
    let opaque = match words.get(10) {
        Some(h) => hex_decode(h).ok_or_else(|| format!("`{h}` is not hex bytes"))?,
        None => Vec::new(),
    };
    Ok(Motion {
        position: Vec3::new(f[0], f[1], f[2]),
        rotation: Quat::from_xyzw(f[3], f[4], f[5], f[6]),
        velocity: Vec3::new(f[7], f[8], f[9]),
        opaque,
    })
}

fn parse_num<T: std::str::FromStr>(word: Option<&&str>, what: &str) -> Result<T, String> {
    let w = word.ok_or_else(|| format!("missing {what}"))?;
    w.parse::<T>().map_err(|_| format!("`{w}` is not a valid {what}"))
}

/// Parses a `regia-trace 1` file.
pub fn parse_trace(text: &str) -> Result<Trace, TraceError> {
    let mut trace = Trace {
        hz: 0,
        kinds: Vec::new(),
        views: Vec::new(),
        ticks: Vec::new(),
    };
    let mut header = false;
    let mut current: Option<usize> = None;
    for (index, raw) in text.lines().enumerate() {
        let line = index + 1;
        let err = |message: String| TraceError { line, message };
        let content = raw.split('#').next().unwrap_or("").trim();
        if content.is_empty() {
            continue;
        }
        let words: Vec<&str> = content.split_whitespace().collect();
        let Some((&head, rest)) = words.split_first() else {
            continue;
        };
        if !header {
            if words != ["regia-trace", "1"] {
                return Err(err("the first statement must be `regia-trace 1`".into()));
            }
            header = true;
            continue;
        }
        match head {
            "hz" => {
                let hz: u32 = parse_num(rest.first(), "tick rate").map_err(err)?;
                if hz == 0 || hz > 1000 {
                    return Err(err(format!("tick rate must be 1..=1000, is {hz}")));
                }
                trace.hz = hz;
            }
            "kind" => {
                let tag: u8 = parse_num(rest.first(), "kind tag").map_err(err)?;
                let name = rest.get(1).ok_or_else(|| err("missing kind name".into()))?;
                let radius_m = match rest.get(2) {
                    None => Some(1000.0),
                    Some(&"world") => None,
                    Some(_) => {
                        let r: f32 = parse_num(rest.get(2), "radius").map_err(err)?;
                        if !(r > 0.0 && r.is_finite()) {
                            return Err(err(format!("radius must be > 0, is {r}")));
                        }
                        Some(r)
                    }
                };
                let priority = match rest.get(3) {
                    None => 1.0,
                    Some(_) => parse_num::<f32>(rest.get(3), "priority").map_err(err)?,
                };
                if !(priority > 0.0 && priority.is_finite()) {
                    return Err(err(format!("priority must be > 0, is {priority}")));
                }
                if trace.kinds.iter().any(|k| k.tag == tag) {
                    return Err(err(format!("kind {tag} declared twice")));
                }
                trace.kinds.push(KindInfo {
                    tag,
                    name: (*name).to_string(),
                    radius_m,
                    priority,
                });
            }
            "view" => {
                let client: u32 = parse_num(rest.first(), "client").map_err(err)?;
                let entity: u32 = parse_num(rest.get(1), "entity id").map_err(err)?;
                if trace.views.iter().any(|(c, _)| *c == client) {
                    return Err(err(format!("client {client} has two views")));
                }
                trace.views.push((client, entity));
            }
            "tick" => {
                let n: usize = parse_num(rest.first(), "tick").map_err(err)?;
                if current.is_some_and(|c| n <= c) {
                    return Err(err(format!(
                        "tick {n} does not follow tick {}",
                        current.unwrap_or(0)
                    )));
                }
                if n > 10_000_000 {
                    return Err(err(format!("tick {n} is past the 10,000,000-tick limit")));
                }
                trace.ticks.resize_with(n + 1, Vec::new);
                current = Some(n);
            }
            "s" | "u" | "d" => {
                let at = current.ok_or_else(|| err("state line before the first `tick`".into()))?;
                let id: u32 = parse_num(rest.first(), "entity id").map_err(err)?;
                let event = match head {
                    "s" => {
                        let kind: u8 = parse_num(rest.get(1), "kind tag").map_err(err)?;
                        if !trace.kinds.iter().any(|k| k.tag == kind) {
                            return Err(err(format!("kind {kind} is not declared")));
                        }
                        let motion = parse_motion(rest.get(2..).unwrap_or(&[])).map_err(err)?;
                        TraceEvent::Spawn { id, kind, motion }
                    }
                    "u" => {
                        let motion = parse_motion(rest.get(1..).unwrap_or(&[])).map_err(err)?;
                        TraceEvent::Update { id, motion }
                    }
                    _ => TraceEvent::Despawn { id },
                };
                if let Some(tick) = trace.ticks.get_mut(at) {
                    tick.push(event);
                }
            }
            other => return Err(err(format!("unknown statement `{other}`"))),
        }
    }
    let whole = |message: &str| TraceError {
        line: 0,
        message: message.to_string(),
    };
    if !header {
        return Err(whole("empty trace"));
    }
    if trace.hz == 0 {
        return Err(whole("no `hz` line"));
    }
    if trace.kinds.is_empty() {
        return Err(whole("no `kind` line"));
    }
    if trace.views.is_empty() {
        return Err(whole("no `view` line: at least one client must watch an entity"));
    }
    Ok(trace)
}

fn write_motion(out: &mut String, m: &Motion) {
    let p = m.position;
    let r = m.rotation;
    let v = m.velocity;
    let _ = write!(
        out,
        " {} {} {} {} {} {} {} {} {} {}",
        p.x, p.y, p.z, r.x, r.y, r.z, r.w, v.x, v.y, v.z
    );
    if !m.opaque.is_empty() {
        out.push(' ');
        out.push_str(&hex_encode(&m.opaque));
    }
}

/// Writes `trace` in the `regia-trace 1` format ([`parse_trace`] reads it back unchanged).
pub fn write_trace(trace: &Trace) -> String {
    let mut out = String::from("regia-trace 1\n");
    let _ = writeln!(out, "hz {}", trace.hz);
    for k in &trace.kinds {
        let radius = k.radius_m.map_or_else(|| "world".to_string(), |r| r.to_string());
        let _ = writeln!(out, "kind {} {} {} {}", k.tag, k.name, radius, k.priority);
    }
    for (client, entity) in &trace.views {
        let _ = writeln!(out, "view {client} {entity}");
    }
    for (n, events) in trace.ticks.iter().enumerate() {
        if events.is_empty() && n + 1 != trace.ticks.len() {
            continue;
        }
        let _ = writeln!(out, "tick {n}");
        for e in events {
            match e {
                TraceEvent::Spawn { id, kind, motion } => {
                    let _ = write!(out, "s {id} {kind}");
                    write_motion(&mut out, motion);
                }
                TraceEvent::Update { id, motion } => {
                    let _ = write!(out, "u {id}");
                    write_motion(&mut out, motion);
                }
                TraceEvent::Despawn { id } => {
                    let _ = write!(out, "d {id}");
                }
            }
            out.push('\n');
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Synthetic trace
// ---------------------------------------------------------------------------------------------

/// A small deterministic generator (splitmix64).
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    /// A generator from `seed`.
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// The next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }

    /// Uniform in `[lo, hi)`.
    pub fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }

    /// Uniform in `0..n` (`n` > 0).
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n.max(1) as u64) as usize
    }
}

/// Shape of the synthetic vehicle match.
#[derive(Debug, Clone, PartialEq)]
pub struct SyntheticConfig {
    /// Trace length in seconds.
    pub seconds: f32,
    /// Simulation ticks per second.
    pub hz: u32,
    /// Hover vehicles at the start (ids `1..=vehicles`).
    pub vehicles: u32,
    /// Clients; client `c` watches vehicle `c + 1`.
    pub clients: u32,
    /// Half the map's side in metres (the map is `2 × half` square).
    pub map_half_m: f32,
    /// Cannon shells fired per second (kind 1).
    pub shells_per_s: f32,
    /// Rockets fired per second (kind 2).
    pub rockets_per_s: f32,
    /// When the shell burst starts, in seconds.
    pub burst_at_s: f32,
    /// Extra shells fired over the burst's one second.
    pub burst_shells: u32,
    /// When the reinforcement wave spawns (one tick), in seconds.
    pub wave_at_s: f32,
    /// Vehicles in the reinforcement wave (ids from 1001).
    pub wave_size: u32,
    /// Seed.
    pub seed: u64,
}

impl SyntheticConfig {
    /// The large vehicle match: 200 hover vehicles over a 2 km map, about 100 live projectiles,
    /// a burst of 300 extra shells in one second, a 64-vehicle wave in one tick, 8 clients.
    pub fn vehicle_match(seconds: f32, seed: u64) -> Self {
        Self {
            seconds,
            hz: 60,
            vehicles: 200,
            clients: 8,
            map_half_m: 1000.0,
            shells_per_s: 40.0,
            rockets_per_s: 13.3,
            burst_at_s: seconds * 0.4,
            burst_shells: 300,
            wave_at_s: seconds * 0.6,
            wave_size: 64,
            seed,
        }
    }
}

/// Kind tag of the synthetic hover vehicles.
pub const KIND_VEHICLE: u8 = 0;
/// Kind tag of the synthetic cannon shells.
pub const KIND_SHELL: u8 = 1;
/// Kind tag of the synthetic rockets.
pub const KIND_ROCKET: u8 = 2;

const SHELL_SPEED: f32 = 140.0;
const SHELL_LIFE_S: f32 = 1.5;
const ROCKET_SPEED: f32 = 55.0;
const ROCKET_LIFE_S: f32 = 3.0;
const GRAVITY: f32 = 9.81;
const FIRST_PROJECTILE_ID: u32 = 100_000;
const FIRST_WAVE_ID: u32 = 1001;

struct Vehicle {
    id: u32,
    position: Vec3,
    heading: f32,
    turn: f32,
    speed: f32,
    phase: f32,
    health: u16,
    ammo: u8,
    flags: u8,
}

impl Vehicle {
    fn motion(&self, t: f32) -> Motion {
        let dir = Vec3::new(self.heading.sin(), 0.0, self.heading.cos());
        let rotation = Quat::from_rotation_y(self.heading) * Quat::from_rotation_z(-0.5 * self.turn);
        let climb = 0.3 * 1.3 * (1.3 * t + self.phase).cos();
        let health = self.health.to_le_bytes();
        Motion {
            position: self.position,
            rotation,
            velocity: dir * self.speed + Vec3::Y * climb,
            opaque: vec![health[0], health[1], self.ammo, self.flags],
        }
    }

    fn step(&mut self, rng: &mut Rng, dt: f32, t: f32, half: f32) {
        self.turn = (self.turn + rng.range(-0.08, 0.08)).clamp(-0.6, 0.6);
        self.heading += self.turn * dt;
        self.speed = (self.speed + rng.range(-1.0, 1.0)).clamp(10.0, 30.0);
        let dir = Vec3::new(self.heading.sin(), 0.0, self.heading.cos());
        self.position += dir * self.speed * dt;
        if self.position.x.abs() > half {
            self.heading = -self.heading;
            self.position.x = self.position.x.clamp(-half, half);
        }
        if self.position.z.abs() > half {
            self.heading = std::f32::consts::PI - self.heading;
            self.position.z = self.position.z.clamp(-half, half);
        }
        self.position.y = 3.0 + 0.3 * (1.3 * t + self.phase).sin();
        if rng.unit() < 0.002 {
            self.health = self.health.saturating_sub(25);
        }
        if rng.unit() < 0.001 {
            self.flags ^= 1 << rng.below(8);
        }
    }
}

struct Projectile {
    id: u32,
    kind: u8,
    position: Vec3,
    velocity: Vec3,
    dies_at: u32,
}

impl Projectile {
    fn motion(&self) -> Motion {
        let dir = self.velocity.normalize_or(Vec3::Z);
        Motion {
            position: self.position,
            rotation: Quat::from_rotation_arc(Vec3::Z, dir),
            velocity: self.velocity,
            opaque: Vec::new(),
        }
    }
}

/// Generates the synthetic vehicle match of `cfg`.
pub fn synthesize(cfg: &SyntheticConfig) -> Trace {
    let mut rng = Rng::new(cfg.seed);
    let hz = cfg.hz.max(1);
    let dt = 1.0 / hz as f32;
    let ticks = (cfg.seconds * hz as f32).round().max(1.0) as u32;
    let half = cfg.map_half_m;
    let mut vehicles: Vec<Vehicle> = (1..=cfg.vehicles)
        .map(|id| Vehicle {
            id,
            position: Vec3::new(rng.range(-half, half), 3.0, rng.range(-half, half)),
            heading: rng.range(-std::f32::consts::PI, std::f32::consts::PI),
            turn: 0.0,
            speed: rng.range(10.0, 30.0),
            phase: rng.range(0.0, std::f32::consts::TAU),
            health: 1000,
            ammo: 200,
            flags: 0,
        })
        .collect();
    let mut projectiles: Vec<Projectile> = Vec::new();
    let mut next_projectile = FIRST_PROJECTILE_ID;
    let mut shell_carry = 0.0f32;
    let mut rocket_carry = 0.0f32;
    let burst_start = (cfg.burst_at_s * hz as f32).round() as u32;
    let wave_tick = (cfg.wave_at_s * hz as f32).round() as u32;
    let mut out = Vec::with_capacity(ticks as usize);

    for tick in 0..ticks {
        let t = tick as f32 * dt;
        let mut events = Vec::new();
        if tick == 0 {
            for v in &vehicles {
                events.push(TraceEvent::Spawn {
                    id: v.id,
                    kind: KIND_VEHICLE,
                    motion: v.motion(t),
                });
            }
        } else {
            for v in &mut vehicles {
                v.step(&mut rng, dt, t, half);
                events.push(TraceEvent::Update {
                    id: v.id,
                    motion: v.motion(t),
                });
            }
        }
        if tick == wave_tick && cfg.wave_size > 0 {
            let side = (cfg.wave_size as f32).sqrt().ceil() as u32;
            for i in 0..cfg.wave_size {
                let v = Vehicle {
                    id: FIRST_WAVE_ID + i,
                    position: Vec3::new(
                        (half * 0.8 + (i % side) as f32 * 10.0).min(half),
                        3.0,
                        (half * 0.8 + (i / side) as f32 * 10.0).min(half),
                    ),
                    heading: -2.4,
                    turn: 0.0,
                    speed: 15.0,
                    phase: i as f32,
                    health: 1000,
                    ammo: 200,
                    flags: 0,
                };
                events.push(TraceEvent::Spawn {
                    id: v.id,
                    kind: KIND_VEHICLE,
                    motion: v.motion(t),
                });
                vehicles.push(v);
            }
        }

        for p in &mut projectiles {
            if p.kind == KIND_SHELL {
                p.velocity.y -= GRAVITY * dt;
            }
            p.position += p.velocity * dt;
        }
        projectiles.retain(|p| {
            let alive = tick < p.dies_at && p.position.y > 0.0;
            if alive {
                events.push(TraceEvent::Update {
                    id: p.id,
                    motion: p.motion(),
                });
            } else {
                events.push(TraceEvent::Despawn { id: p.id });
            }
            alive
        });

        shell_carry += cfg.shells_per_s * dt;
        rocket_carry += cfg.rockets_per_s * dt;
        let mut fire: Vec<(u8, Option<usize>)> = Vec::new();
        while shell_carry >= 1.0 {
            shell_carry -= 1.0;
            fire.push((KIND_SHELL, None));
        }
        while rocket_carry >= 1.0 {
            rocket_carry -= 1.0;
            fire.push((KIND_ROCKET, None));
        }
        if tick >= burst_start && tick < burst_start + hz && cfg.burst_shells > 0 {
            // The burst is a fight around the first client's vehicle: its nearest neighbours fire.
            let per_tick = cfg.burst_shells / hz;
            let extra = u32::from(tick - burst_start < cfg.burst_shells % hz);
            let centre = vehicles.first().map_or(Vec3::ZERO, |v| v.position);
            let mut near: Vec<(f32, usize)> = vehicles
                .iter()
                .enumerate()
                .map(|(i, v)| (v.position.distance_squared(centre), i))
                .collect();
            near.sort_by(|a, b| a.0.total_cmp(&b.0));
            near.truncate(16);
            for _ in 0..per_tick + extra {
                let shooter = near.get(rng.below(near.len())).map(|(_, i)| *i);
                fire.push((KIND_SHELL, shooter));
            }
        }
        for (kind, shooter) in fire {
            if vehicles.is_empty() {
                break;
            }
            let i = shooter.unwrap_or_else(|| rng.below(vehicles.len()));
            let Some(v) = vehicles.get_mut(i) else {
                continue;
            };
            v.ammo = v.ammo.saturating_sub(1);
            let aim = v.heading + rng.range(-0.3, 0.3);
            let (speed, life, lift) = if kind == KIND_SHELL {
                (SHELL_SPEED, SHELL_LIFE_S, rng.range(0.02, 0.08))
            } else {
                (ROCKET_SPEED, ROCKET_LIFE_S, rng.range(-0.02, 0.02))
            };
            let dir = Vec3::new(aim.sin() * lift.cos(), lift.sin(), aim.cos() * lift.cos());
            let p = Projectile {
                id: next_projectile,
                kind,
                position: v.position + Vec3::Y * 2.0,
                velocity: dir * speed,
                dies_at: tick + (life * hz as f32).round() as u32,
            };
            next_projectile += 1;
            events.push(TraceEvent::Spawn {
                id: p.id,
                kind,
                motion: p.motion(),
            });
            projectiles.push(p);
        }
        out.push(events);
    }

    Trace {
        hz,
        kinds: vec![
            KindInfo {
                tag: KIND_VEHICLE,
                name: "hover-vehicle".into(),
                radius_m: Some(1500.0),
                priority: 1.0,
            },
            KindInfo {
                tag: KIND_SHELL,
                name: "shell".into(),
                radius_m: Some(600.0),
                priority: 2.0,
            },
            KindInfo {
                tag: KIND_ROCKET,
                name: "rocket".into(),
                radius_m: Some(800.0),
                priority: 2.0,
            },
        ],
        views: (0..cfg.clients.min(cfg.vehicles)).map(|c| (c, c + 1)).collect(),
        ticks: out,
    }
}

// ---------------------------------------------------------------------------------------------
// Playback
// ---------------------------------------------------------------------------------------------

/// One live entity during playback.
#[derive(Debug, Clone)]
struct Live {
    kind: u8,
    motion: Motion,
}

/// Replays a trace tick by tick.
struct Playback<'a> {
    trace: &'a Trace,
    entities: BTreeMap<u32, Live>,
    spawned: Vec<u32>,
    despawned: Vec<(u32, Live)>,
}

impl<'a> Playback<'a> {
    fn new(trace: &'a Trace) -> Self {
        Self {
            trace,
            entities: BTreeMap::new(),
            spawned: Vec::new(),
            despawned: Vec::new(),
        }
    }

    fn step(&mut self, tick: usize) {
        self.spawned.clear();
        self.despawned.clear();
        let Some(events) = self.trace.ticks.get(tick) else {
            return;
        };
        for e in events {
            match e {
                TraceEvent::Spawn { id, kind, motion } => {
                    self.entities.insert(
                        *id,
                        Live {
                            kind: *kind,
                            motion: motion.clone(),
                        },
                    );
                    self.spawned.push(*id);
                }
                TraceEvent::Update { id, motion } => {
                    if let Some(live) = self.entities.get_mut(id) {
                        live.motion = motion.clone();
                    }
                }
                TraceEvent::Despawn { id } => {
                    if let Some(live) = self.entities.remove(id) {
                        self.despawned.push((*id, live));
                    }
                }
            }
        }
    }

    fn viewpoint(&self, entity: u32, last: Vec3) -> Vec3 {
        self.entities.get(&entity).map_or(last, |l| l.motion.position)
    }
}

// ---------------------------------------------------------------------------------------------
// Spawn events
// ---------------------------------------------------------------------------------------------

/// A projectile spawn event: the client integrates the projectile from it.
#[derive(Debug, Clone, PartialEq, NetMessage)]
#[net(direction = "broadcast", id = "example.encode_trace.projectile_fired")]
pub struct ProjectileFired {
    /// The projectile's id (names it in [`ProjectileEnded`]).
    pub id: u32,
    /// The server tick it was fired on.
    pub tick: u32,
    /// Its kind tag.
    pub kind: u8,
    /// Origin x in metres.
    #[replicate(quantize(min = -2048.0, max = 2048.0, bits = 22))]
    pub x: f32,
    /// Origin y in metres.
    #[replicate(quantize(min = -256.0, max = 768.0, bits = 20))]
    pub y: f32,
    /// Origin z in metres.
    #[replicate(quantize(min = -2048.0, max = 2048.0, bits = 22))]
    pub z: f32,
    /// Unit direction of flight.
    #[replicate(unit_vec(bits = 16))]
    pub direction: Vec3,
    /// Muzzle speed in metres per second.
    #[replicate(quantize(min = 0.0, max = 1024.0, bits = 14))]
    pub speed: f32,
}

/// A projectile's end (impact or expiry): the client removes its integrated copy.
#[derive(Debug, Clone, PartialEq, NetMessage)]
#[net(direction = "broadcast", id = "example.encode_trace.projectile_ended")]
pub struct ProjectileEnded {
    /// The projectile's id.
    pub id: u32,
    /// The server tick it ended on.
    pub tick: u32,
}

/// The message types of the event mode, in registration order.
pub fn event_registry() -> NetMessageRegistry {
    let mut r = NetMessageRegistry::default();
    r.register::<ProjectileFired>();
    r.register::<ProjectileEnded>();
    r
}

/// Bits of one message in the session's reliable message framing: type index, target bit,
/// sequence and length as the session writes them, then the codec payload.
pub fn framed_message_bits(type_index: u16, seq: u32, payload_bytes: usize) -> usize {
    varint_bits(u64::from(type_index))
        + 1
        + varint_bits(u64::from(seq))
        + varint_bits(payload_bytes as u64)
        + 8 * payload_bytes
}

// ---------------------------------------------------------------------------------------------
// Statistics
// ---------------------------------------------------------------------------------------------

/// Mean, 95th percentile and maximum of a sample set.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Summary {
    /// Mean.
    pub mean: f64,
    /// 95th percentile (nearest rank).
    pub p95: f64,
    /// Maximum.
    pub max: f64,
    /// Samples.
    pub count: usize,
}

impl Summary {
    /// The summary of `samples`.
    pub fn of(samples: &[f64]) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(f64::total_cmp);
        let rank = ((sorted.len() as f64 * 0.95).ceil() as usize).clamp(1, sorted.len());
        Self {
            mean: sorted.iter().sum::<f64>() / sorted.len() as f64,
            p95: sorted.get(rank - 1).copied().unwrap_or(0.0),
            max: sorted.last().copied().unwrap_or(0.0),
            count: sorted.len(),
        }
    }

    fn percentile(samples: &[f64], q: f64) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(f64::total_cmp);
        let rank = ((sorted.len() as f64 * q).ceil() as usize).clamp(1, sorted.len());
        sorted.get(rank - 1).copied().unwrap_or(0.0)
    }
}

/// Per-client byte counts bucketed into one-second windows.
#[derive(Debug, Clone)]
struct Windows {
    hz: usize,
    ticks: usize,
    bytes: Vec<Vec<u64>>,
}

impl Windows {
    fn new(clients: usize, hz: u32, ticks: usize) -> Self {
        let seconds = ticks / hz.max(1) as usize;
        Self {
            hz: hz.max(1) as usize,
            ticks,
            bytes: vec![vec![0; seconds.max(1)]; clients],
        }
    }

    fn add(&mut self, client: usize, tick: usize, bytes: u64) {
        let seconds = (self.ticks / self.hz).max(1);
        let w = (tick / self.hz).min(seconds - 1);
        if let Some(slot) = self.bytes.get_mut(client).and_then(|c| c.get_mut(w)) {
            *slot += bytes;
        }
    }

    fn summary(&self) -> Summary {
        let samples: Vec<f64> = self.bytes.iter().flatten().map(|b| *b as f64).collect();
        Summary::of(&samples)
    }
}

/// Update ages of one distance band, in ticks.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BandAge {
    /// Median age.
    pub p50: f64,
    /// 95th percentile age.
    pub p95: f64,
    /// Largest age.
    pub max: f64,
    /// Samples (relevant entity × client × send).
    pub samples: usize,
}

impl BandAge {
    fn of(ages: &[f64]) -> Self {
        Self {
            p50: Summary::percentile(ages, 0.5),
            p95: Summary::percentile(ages, 0.95),
            max: ages.iter().copied().fold(0.0, f64::max),
            samples: ages.len(),
        }
    }
}

/// One method at one send rate.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// The method.
    pub method: String,
    /// Sends per second.
    pub send_hz: u32,
    /// State bytes per client per second.
    pub per_second: Summary,
    /// Largest state packet in bytes.
    pub max_packet: u64,
    /// Spawn-event bytes per client per second (event mode only).
    pub events: Summary,
    /// Share of relevant records deferred by the budget (budgeted rows only).
    pub deferred: Option<f64>,
    /// Update ages by band (near, mid, far; budgeted rows only).
    pub ages: Option<[BandAge; 3]>,
}

/// Bytes per record of one kind under one method.
#[derive(Debug, Clone, PartialEq)]
pub struct KindRow {
    /// The kind's name.
    pub kind: String,
    /// The method.
    pub method: String,
    /// Sends per second.
    pub send_hz: u32,
    /// Mean bytes per record.
    pub bytes_per_record: f64,
}

/// The measurements of one projectile mode.
#[derive(Debug, Clone, PartialEq)]
pub struct ModeReport {
    /// What the mode is.
    pub label: String,
    /// Kinds sent as events instead of entities.
    pub event_kinds: Vec<u8>,
    /// One row per method and rate.
    pub rows: Vec<Row>,
    /// Bytes per record by kind.
    pub kinds: Vec<KindRow>,
    /// Mean bytes of one spawn event and of one end event, framing included (event mode only).
    pub event_sizes: Option<(f64, f64)>,
    /// The burst table (event mode only): without a budget, under the burst budget with the events
    /// uncharged, and with them charged, per send rate.
    pub burst: Vec<BurstRow>,
}

/// One row of the burst table.
#[derive(Debug, Clone, PartialEq)]
pub struct BurstRow {
    /// The method.
    pub method: String,
    /// Sends per second.
    pub send_hz: u32,
    /// Per client and send: state packet plus event bytes, 99th percentile.
    pub delta_p99: f64,
    /// Per client and send: state packet plus event bytes, largest.
    pub delta_max: f64,
    /// Per client and one-second window: state plus event bytes per second, mean, p99 and max.
    pub link: (f64, f64, f64),
    /// Share of relevant records deferred by the budget (budgeted rows only).
    pub deferred: Option<f64>,
    /// Update age of held entities over every band, ticks: 99th percentile and largest (budgeted
    /// rows only).
    pub age: Option<(f64, f64)>,
    /// Event bytes charged to the budgets, and the part dropped at the debt clamp.
    pub charged: (u64, u64),
}

/// Shape of the measured trace.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TraceShape {
    /// Ticks.
    pub ticks: usize,
    /// Tick rate.
    pub hz: u32,
    /// Clients.
    pub clients: usize,
    /// Per kind, in declaration order.
    pub kinds: Vec<KindShape>,
}

/// Live counts and spawn rates of one kind.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct KindShape {
    /// The kind's name.
    pub name: String,
    /// Mean live entities per tick.
    pub mean_live: f64,
    /// Most live entities in one tick.
    pub max_live: usize,
    /// Spawns over the trace.
    pub spawns: usize,
    /// Most spawns in one tick.
    pub most_in_tick: usize,
    /// Most spawns in any one-second window.
    pub most_in_second: usize,
}

/// Settings of a measurement.
#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    /// Send rates to measure.
    pub send_hz: Vec<u32>,
    /// Per-client budget of the budgeted rows, KiB/s.
    pub budget_kib: f32,
    /// Largest packet of the budgeted rows.
    pub mtu: usize,
    /// Round trip in milliseconds.
    pub rtt_ms: u32,
    /// Share of state packets lost.
    pub loss: f32,
    /// Position grid step of the quantized rows, metres.
    pub position_step_m: f32,
    /// Seed of packet loss.
    pub seed: u64,
    /// Per-client rate of the burst table, KiB/s.
    pub burst_kib: f32,
    /// Largest state packet of the burst table, bytes.
    pub burst_packet: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            send_hz: vec![20, 30],
            budget_kib: 32.0,
            mtu: 1200,
            rtt_ms: 100,
            loss: 0.0,
            position_step_m: 0.001,
            seed: 1,
            burst_kib: 55.0,
            burst_packet: 32_000,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Measurement
// ---------------------------------------------------------------------------------------------

fn kind_info(trace: &Trace, tag: u8) -> Option<&KindInfo> {
    trace.kinds.iter().find(|k| k.tag == tag)
}

fn in_range(trace: &Trace, kind: u8, view: Vec3, at: Vec3, was_in: bool) -> bool {
    match kind_info(trace, kind).and_then(|k| k.radius_m) {
        None => true,
        Some(r) => view.distance(at) <= spatial_limit(r, HYSTERESIS, was_in),
    }
}

fn net_transform(m: &Motion) -> NetTransform {
    NetTransform {
        translation: m.position,
        rotation: m.rotation,
        scale: Vec3::ONE,
        velocity: Some(m.velocity),
    }
}

/// The shape of `trace`: live counts and spawn rates per kind.
pub fn trace_shape(trace: &Trace) -> TraceShape {
    let mut play = Playback::new(trace);
    let hz = trace.hz.max(1) as usize;
    let ticks = trace.ticks.len().max(1);
    let mut kinds: Vec<KindShape> = trace
        .kinds
        .iter()
        .map(|k| KindShape {
            name: k.name.clone(),
            ..KindShape::default()
        })
        .collect();
    let mut live_sum = vec![0u64; kinds.len()];
    let mut series: Vec<Vec<usize>> = vec![Vec::with_capacity(trace.ticks.len()); kinds.len()];
    for tick in 0..trace.ticks.len() {
        play.step(tick);
        let mut live = vec![0usize; kinds.len()];
        let mut spawned = vec![0usize; kinds.len()];
        let slot = |kind: u8| trace.kinds.iter().position(|k| k.tag == kind);
        for l in play.entities.values() {
            if let Some(n) = slot(l.kind).and_then(|i| live.get_mut(i)) {
                *n += 1;
            }
        }
        for id in &play.spawned {
            if let Some(n) = play
                .entities
                .get(id)
                .and_then(|l| slot(l.kind))
                .and_then(|i| spawned.get_mut(i))
            {
                *n += 1;
            }
        }
        for ((((k, sum), l), s), series) in kinds
            .iter_mut()
            .zip(live_sum.iter_mut())
            .zip(&live)
            .zip(&spawned)
            .zip(series.iter_mut())
        {
            *sum += *l as u64;
            k.max_live = k.max_live.max(*l);
            k.spawns += s;
            k.most_in_tick = k.most_in_tick.max(*s);
            series.push(*s);
        }
    }
    for ((k, sum), series) in kinds.iter_mut().zip(&live_sum).zip(&series) {
        k.mean_live = *sum as f64 / ticks as f64;
        let mut window = 0usize;
        for (t, s) in series.iter().enumerate() {
            window += s;
            if t >= hz {
                window -= series.get(t - hz).copied().unwrap_or(0);
            }
            k.most_in_second = k.most_in_second.max(window);
        }
    }
    TraceShape {
        ticks: trace.ticks.len(),
        hz: trace.hz,
        clients: trace.views.len(),
        kinds,
    }
}

/// Per-client state of the modeled rows.
#[derive(Default)]
struct ModeledClient {
    view: Vec3,
    relevant: BTreeSet<u32>,
    last_sent: BTreeMap<u32, (NetTransform, u32)>,
    fired: BTreeSet<u32>,
    pending_events: Vec<(u16, usize)>,
    event_seq: u32,
}

/// The raw, transform-record and event measurements at one send rate.
struct Modeled {
    raw: Row,
    abs: Row,
    delta: Row,
    kinds: Vec<KindRow>,
    events: Summary,
    event_sizes: (f64, f64),
}

fn measure_modeled(
    trace: &Trace,
    opts: &Options,
    send_hz: u32,
    event_kinds: &[u8],
) -> Result<Modeled, String> {
    let every = (trace.hz / send_hz.max(1)).max(1) as usize;
    let registry = event_registry();
    let fired_index = registry
        .index_of::<ProjectileFired>()
        .ok_or("the event registry lost ProjectileFired")?;
    let ended_index = registry
        .index_of::<ProjectileEnded>()
        .ok_or("the event registry lost ProjectileEnded")?;
    let cx = CodecContext::detached();
    let step = Some(opts.position_step_m);
    let ticks = trace.ticks.len();
    let n = trace.views.len();
    let mut clients: Vec<ModeledClient> = (0..n).map(|_| ModeledClient::default()).collect();
    let mut w_raw = Windows::new(n, trace.hz, ticks);
    let mut w_abs = Windows::new(n, trace.hz, ticks);
    let mut w_delta = Windows::new(n, trace.hz, ticks);
    let mut w_events = Windows::new(n, trace.hz, ticks);
    let mut max_raw = 0u64;
    let mut max_abs = 0u64;
    let mut max_delta = 0u64;
    // Per kind: (raw bytes, abs bits, delta bits, records).
    let mut per_kind: BTreeMap<u8, (u64, u64, u64, u64)> = BTreeMap::new();
    let mut fired_sizes = (0u64, 0u64);
    let mut ended_sizes = (0u64, 0u64);
    let mut play = Playback::new(trace);

    for tick in 0..ticks {
        play.step(tick);
        for (c, client) in clients.iter_mut().enumerate() {
            let entity = trace.views.get(c).map_or(0, |v| v.1);
            client.view = play.viewpoint(entity, client.view);
        }
        // Spawn events of event kinds go to every client within reach of the origin.
        for id in &play.spawned {
            let Some(live) = play.entities.get(id) else {
                continue;
            };
            if !event_kinds.contains(&live.kind) {
                continue;
            }
            let m = &live.motion;
            let msg = ProjectileFired {
                id: *id,
                tick: tick as u32,
                kind: live.kind,
                x: m.position.x,
                y: m.position.y,
                z: m.position.z,
                direction: m.velocity.normalize_or(Vec3::Z),
                speed: m.velocity.length(),
            };
            let len = encode_to_vec(&msg, &cx).len();
            fired_sizes.0 += len as u64;
            fired_sizes.1 += 1;
            for client in &mut clients {
                if in_range(trace, live.kind, client.view, m.position, false) {
                    client.fired.insert(*id);
                    client.pending_events.push((fired_index, len));
                }
            }
        }
        for (id, live) in &play.despawned {
            if !event_kinds.contains(&live.kind) {
                continue;
            }
            let len = encode_to_vec(
                &ProjectileEnded {
                    id: *id,
                    tick: tick as u32,
                },
                &cx,
            )
            .len();
            ended_sizes.0 += len as u64;
            ended_sizes.1 += 1;
            for client in &mut clients {
                if client.fired.remove(id) {
                    client.pending_events.push((ended_index, len));
                }
            }
        }
        if !tick.is_multiple_of(every) {
            continue;
        }
        for (c, client) in clients.iter_mut().enumerate() {
            if !client.pending_events.is_empty() {
                let mut bits = varint_bits(client.pending_events.len() as u64);
                for (index, len) in client.pending_events.drain(..) {
                    bits += framed_message_bits(index, client.event_seq, len);
                    client.event_seq = client.event_seq.wrapping_add(1);
                }
                w_events.add(c, tick, bits.div_ceil(8) as u64);
            }
            let mut raw = OUTER_HEADER_BYTES as u64;
            let mut abs_bits = 0u64;
            let mut delta_bits = 0u64;
            let mut now_relevant = BTreeSet::new();
            for (id, live) in &play.entities {
                if event_kinds.contains(&live.kind) {
                    continue;
                }
                let was_in = client.relevant.contains(id);
                if !in_range(trace, live.kind, client.view, live.motion.position, was_in) {
                    continue;
                }
                now_relevant.insert(*id);
                let opaque = live.motion.opaque.len() as u64;
                let t = net_transform(&live.motion);
                let id_bits = varint_bits(u64::from(*id)) as u64;
                let r = 4 + 1 + 40 + opaque;
                let a = id_bits
                    + transform_record_bits(TransformReplication::Movement, &t, None, step) as u64
                    + 8 * opaque
                    + if was_in { 0 } else { 8 };
                let d = match client.last_sent.get(id) {
                    Some((base, at)) if was_in => {
                        id_bits
                            + transform_record_bits(
                                TransformReplication::Movement,
                                &t,
                                Some((base, tick as u32 - at)),
                                step,
                            ) as u64
                            + 8 * opaque
                    }
                    _ => a,
                };
                raw += r;
                abs_bits += a;
                delta_bits += d;
                let k = per_kind.entry(live.kind).or_default();
                k.0 += r;
                k.1 += a;
                k.2 += d;
                k.3 += 1;
                client.last_sent.insert(*id, (t, tick as u32));
            }
            // A removal costs its id.
            for gone in client.relevant.difference(&now_relevant) {
                let bits = varint_bits(u64::from(*gone)) as u64;
                abs_bits += bits;
                delta_bits += bits;
                client.last_sent.remove(gone);
            }
            client.relevant = now_relevant;
            let abs = OUTER_HEADER_BYTES as u64 + abs_bits.div_ceil(8);
            let delta = OUTER_HEADER_BYTES as u64 + delta_bits.div_ceil(8);
            w_raw.add(c, tick, raw);
            w_abs.add(c, tick, abs);
            w_delta.add(c, tick, delta);
            max_raw = max_raw.max(raw);
            max_abs = max_abs.max(abs);
            max_delta = max_delta.max(delta);
        }
    }

    let events = w_events.summary();
    let row = |method: &str, w: &Windows, max_packet: u64| Row {
        method: method.to_string(),
        send_hz,
        per_second: w.summary(),
        max_packet,
        events,
        deferred: None,
        ages: None,
    };
    let mut kinds = Vec::new();
    for (tag, (r, a, d, records)) in &per_kind {
        let name = kind_info(trace, *tag).map_or_else(|| tag.to_string(), |k| k.name.clone());
        let records = (*records).max(1) as f64;
        for (method, bytes) in [
            ("raw f32", *r as f64),
            ("transform record, absolute", *a as f64 / 8.0),
            ("transform record, delta", *d as f64 / 8.0),
        ] {
            kinds.push(KindRow {
                kind: name.clone(),
                method: method.into(),
                send_hz,
                bytes_per_record: bytes / records,
            });
        }
    }
    let mean = |(sum, count): (u64, u64)| {
        if count == 0 {
            0.0
        } else {
            sum as f64 / count as f64
        }
    };
    Ok(Modeled {
        raw: row("raw f32", &w_raw, max_raw),
        abs: row("transform record, absolute", &w_abs, max_abs),
        delta: row("transform record, delta", &w_delta, max_delta),
        kinds,
        events,
        event_sizes: (mean(fired_sizes), mean(ended_sizes)),
    })
}

/// The external path's wire schema for a trace: quantized position over the trace's bounds at
/// the position step, smallest-three rotation, velocity at 1/32 m/s, the kind, and the opaque
/// bytes as 32-bit words.
pub fn external_schema(trace: &Trace, position_step_m: f32) -> Result<(SnapshotSchema, usize), String> {
    let mut lo = Vec3::splat(f32::MAX);
    let mut hi = Vec3::splat(f32::MIN);
    let mut vmax = Vec3::splat(1.0);
    let mut opaque = 0usize;
    for e in trace.ticks.iter().flatten() {
        let m = match e {
            TraceEvent::Spawn { motion, .. } | TraceEvent::Update { motion, .. } => motion,
            TraceEvent::Despawn { .. } => continue,
        };
        lo = lo.min(m.position);
        hi = hi.max(m.position);
        vmax = vmax.max(m.velocity.abs());
        opaque = opaque.max(m.opaque.len());
    }
    if lo.x > hi.x {
        lo = Vec3::ZERO;
        hi = Vec3::ONE;
    }
    lo -= Vec3::ONE;
    hi += Vec3::ONE;
    let bits_for =
        |span: f32, step: f32| ((span / step.max(1e-6)).max(2.0).log2().ceil() as u32).clamp(2, 32);
    let span = (hi - lo).max_element();
    let pos_bits = bits_for(span, position_step_m);
    let vmax = vmax.ceil() + Vec3::ONE;
    let vel_bits = bits_for(2.0 * vmax.max_element(), 1.0 / 32.0);
    let words = opaque.div_ceil(4);
    let mut fields = vec![
        FieldDef::new(
            "position",
            FieldKind::Vec3Quantised {
                min: lo,
                max: hi,
                bits: pos_bits,
            },
        ),
        FieldDef::new("rotation", FieldKind::QuatSmallestThree { bits: 10 }),
        FieldDef::new(
            "velocity",
            FieldKind::Vec3Quantised {
                min: -vmax,
                max: vmax,
                bits: vel_bits,
            },
        ),
        FieldDef::new("kind", FieldKind::U8),
    ];
    for i in 0..words {
        fields.push(FieldDef::new(format!("opaque{i}"), FieldKind::U32));
    }
    let schema = SnapshotSchema::new(fields).map_err(|e| format!("schema: {e}"))?;
    Ok((schema, words))
}

struct Source<'a> {
    entities: &'a BTreeMap<u32, Live>,
    words: usize,
}

impl ExternalSource<u32> for Source<'_> {
    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        let Some(live) = self.entities.get(&key) else {
            return;
        };
        let m = &live.motion;
        out.push(FieldValue::Vec3(m.position));
        out.push(FieldValue::Quat(m.rotation));
        out.push(FieldValue::Vec3(m.velocity));
        out.push(FieldValue::U8(live.kind));
        for i in 0..self.words {
            let mut word = [0u8; 4];
            for (j, b) in word.iter_mut().enumerate() {
                *b = m.opaque.get(i * 4 + j).copied().unwrap_or(0);
            }
            out.push(FieldValue::U32(u32::from_le_bytes(word)));
        }
    }
}

/// Settings of one external-path run.
#[derive(Debug, Clone, Copy)]
struct ExternalRun<'a> {
    send_hz: u32,
    budget_bytes: Option<u32>,
    /// Largest state packet.
    max_packet: usize,
    event_kinds: &'a [u8],
    only_kind: Option<u8>,
    /// Take each send's event bytes from the client's budget ([`ExternalReplication::charge_bytes`]).
    charge_events: bool,
}

/// What one external-path run measured.
struct ExternalResult {
    per_second: Summary,
    max_packet: u64,
    bytes: u64,
    packets: u64,
    records: u64,
    omitted: u64,
    ages: [Vec<f64>; 3],
    /// Event bytes per client per second.
    events: Summary,
    /// State plus event bytes per client and one-second window.
    link: Vec<f64>,
    /// State plus event bytes per client and send.
    deltas: Vec<f64>,
    /// Bytes charged and bytes dropped at the debt clamp, over the clients.
    charged: (u64, u64),
}

/// Spawn and end events of the event kinds: who gets them and what they cost.
struct EventLedger {
    fired_index: u16,
    ended_index: u16,
    cx: CodecContext<'static>,
    /// Per client: the projectiles whose spawn it got.
    fired: Vec<BTreeSet<u32>>,
    /// Per client: (type index, payload bytes) of the messages waiting for the next send.
    pending: Vec<Vec<(u16, usize)>>,
    /// Per client: the next reliable message sequence.
    seq: Vec<u32>,
    targets: Vec<PeerId>,
}

impl EventLedger {
    fn new(clients: usize) -> Result<Self, String> {
        let registry = event_registry();
        Ok(Self {
            fired_index: registry
                .index_of::<ProjectileFired>()
                .ok_or("the event registry lost ProjectileFired")?,
            ended_index: registry
                .index_of::<ProjectileEnded>()
                .ok_or("the event registry lost ProjectileEnded")?,
            cx: CodecContext::detached(),
            fired: vec![BTreeSet::new(); clients],
            pending: vec![Vec::new(); clients],
            seq: vec![0; clients],
            targets: Vec::with_capacity(clients),
        })
    }

    /// Queues this tick's spawn events (to the clients `relevant_clients` names) and end events
    /// (to the clients that got the spawn).
    fn tick(
        &mut self,
        trace: &Trace,
        play: &Playback<'_>,
        repl: &ExternalReplication<u32>,
        event_kinds: &[u8],
        tick: u32,
    ) -> Result<(), String> {
        for id in &play.spawned {
            let Some(live) = play.entities.get(id).filter(|l| event_kinds.contains(&l.kind)) else {
                continue;
            };
            let m = &live.motion;
            let msg = ProjectileFired {
                id: *id,
                tick,
                kind: live.kind,
                x: m.position.x,
                y: m.position.y,
                z: m.position.z,
                direction: m.velocity.normalize_or(Vec3::Z),
                speed: m.velocity.length(),
            };
            let len = encode_to_vec(&msg, &self.cx).len();
            let class = trace.kinds.iter().position(|k| k.tag == live.kind).unwrap_or(0) as u16;
            repl.relevant_clients(m.position, class, &mut self.targets)
                .map_err(|e| format!("relevant_clients {id}: {e}"))?;
            for peer in &self.targets {
                let c = peer.0 as usize;
                if let (Some(fired), Some(pending)) = (self.fired.get_mut(c), self.pending.get_mut(c)) {
                    fired.insert(*id);
                    pending.push((self.fired_index, len));
                }
            }
        }
        for (id, live) in &play.despawned {
            if !event_kinds.contains(&live.kind) {
                continue;
            }
            let len = encode_to_vec(&ProjectileEnded { id: *id, tick }, &self.cx).len();
            for (fired, pending) in self.fired.iter_mut().zip(&mut self.pending) {
                if fired.remove(id) {
                    pending.push((self.ended_index, len));
                }
            }
        }
        Ok(())
    }

    /// Frames client `c`'s waiting messages for this send and returns their bytes.
    fn take(&mut self, c: usize) -> u64 {
        let (Some(pending), Some(seq)) = (self.pending.get_mut(c), self.seq.get_mut(c)) else {
            return 0;
        };
        if pending.is_empty() {
            return 0;
        }
        let mut bits = varint_bits(pending.len() as u64);
        for (index, len) in pending.drain(..) {
            bits += framed_message_bits(index, *seq, len);
            *seq = seq.wrapping_add(1);
        }
        bits.div_ceil(8) as u64
    }
}

fn run_external(trace: &Trace, opts: &Options, run: ExternalRun<'_>) -> Result<ExternalResult, String> {
    let (schema, words) = external_schema(trace, opts.position_step_m)?;
    let every = (trace.hz / run.send_hz.max(1)).max(1);
    let budgeted = run.budget_bytes.is_some();
    let classes: Vec<ExternalClass> = trace
        .kinds
        .iter()
        .map(|k| ExternalClass {
            relevance: k
                .radius_m
                .map_or(RelevanceShape::World, |radius| RelevanceShape::Spatial {
                    radius,
                    hysteresis: HYSTERESIS,
                }),
            priority: k.priority,
            rate_tiers: budgeted.then(RateTiers::default),
            max_interval_ticks: None,
        })
        .collect();
    let config = ExternalConfig {
        tick_hz: f64::from(trace.hz),
        send_every_ticks: every,
        rate: run.budget_bytes.unwrap_or(1 << 30),
        max_packet_bytes: run.max_packet,
        classes,
        ..ExternalConfig::default()
    };
    let mut repl: ExternalReplication<u32> =
        ExternalReplication::new(schema.clone(), config).map_err(|e| format!("external config: {e}"))?;
    let rtt_ticks = (u64::from(opts.rtt_ms) * u64::from(trace.hz)).div_ceil(1000) as u32;
    let n = trace.views.len();
    let mut interps: Vec<ExternalInterpolator<u32>> = (0..n)
        .map(|_| ExternalInterpolator::new(schema.clone(), InterpolatorConfig::default()))
        .collect();
    for c in 0..n {
        repl.add_client(PeerId(c as u32)).map_err(|e| e.to_string())?;
    }
    let mut views = vec![Vec3::ZERO; n];
    let mut acks: Vec<(u32, usize, ExternalAck)> = Vec::new();
    let mut first_relevant: Vec<BTreeMap<u32, u32>> = vec![BTreeMap::new(); n];
    let mut windows = Windows::new(n, trace.hz, trace.ticks.len());
    let mut w_events = Windows::new(n, trace.hz, trace.ticks.len());
    let mut w_link = Windows::new(n, trace.hz, trace.ticks.len());
    let mut deltas: Vec<f64> = Vec::new();
    let mut sent = vec![0u64; n];
    let mut ledger = EventLedger::new(n)?;
    let mut max_packet = 0u64;
    let mut ages: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut loss = Rng::new(opts.seed ^ 0x5eed_1055);
    let mut packets: Vec<ExternalPacket> = Vec::new();
    let mut fields = Vec::new();
    let mut play = Playback::new(trace);

    for tick in 0..trace.ticks.len() {
        let now = tick as u32;
        play.step(tick);
        let replicated =
            |kind: u8| !run.event_kinds.contains(&kind) && run.only_kind.is_none_or(|k| k == kind);
        for (id, live) in &play.despawned {
            if replicated(live.kind) {
                repl.remove(*id);
            }
        }
        for (id, live) in &play.entities {
            if !replicated(live.kind) {
                continue;
            }
            let class = trace.kinds.iter().position(|k| k.tag == live.kind).unwrap_or(0) as u16;
            repl.upsert(*id, live.motion.position, class)
                .map_err(|e| format!("upsert {id}: {e}"))?;
        }
        for (c, view) in views.iter_mut().enumerate() {
            let entity = trace.views.get(c).map_or(0, |v| v.1);
            *view = play.viewpoint(entity, *view);
            repl.set_viewpoints(PeerId(c as u32), &[*view])
                .map_err(|e| e.to_string())?;
        }
        if !run.event_kinds.is_empty() {
            ledger.tick(trace, &play, &repl, run.event_kinds, now)?;
        }
        let send = now.is_multiple_of(every);
        if send {
            for (c, s) in sent.iter_mut().enumerate() {
                let events = ledger.take(c);
                *s = events;
                w_events.add(c, tick, events);
                w_link.add(c, tick, events);
                if run.charge_events && events > 0 {
                    repl.charge_bytes(PeerId(c as u32), events as usize)
                        .map_err(|e| e.to_string())?;
                }
            }
        }
        let mut due = Vec::new();
        acks.retain(|(at, c, ack)| {
            let ready = *at <= now;
            if ready {
                due.push((*c, *ack));
            }
            !ready
        });
        for (c, ack) in due {
            repl.ack(PeerId(c as u32), ack).map_err(|e| e.to_string())?;
        }
        packets.clear();
        let source = Source {
            entities: &play.entities,
            words,
        };
        repl.send_tick(NetTick(now), &source, &mut packets)
            .map_err(|e| format!("send tick {now}: {e}"))?;
        for p in &packets {
            let c = p.peer.0 as usize;
            let len = p.bytes.len() as u64;
            windows.add(c, tick, len);
            w_link.add(c, tick, len);
            if let Some(s) = sent.get_mut(c) {
                *s += len;
            }
            max_packet = max_packet.max(len);
            if opts.loss > 0.0 && loss.unit() < opts.loss {
                continue;
            }
            let Some(interp) = interps.get_mut(c) else {
                continue;
            };
            if interp.receive(&p.bytes).is_ok()
                && let Some(ack) = interp.ack()
            {
                acks.push((now + rtt_ticks, c, ack));
            }
        }
        if send {
            deltas.extend(sent.iter().map(|b| *b as f64));
        }
        if budgeted && send {
            for (c, interp) in interps.iter().enumerate() {
                let peer = PeerId(c as u32);
                let relevant = repl.relevant(peer);
                let Some(first) = first_relevant.get_mut(c) else {
                    continue;
                };
                first.retain(|k, _| relevant.binary_search(k).is_ok());
                for key in relevant {
                    let since = *first.entry(key).or_insert(now);
                    let age = match interp.latest(key, &mut fields) {
                        Some(t) => now.saturating_sub(t.0),
                        None => now - since,
                    };
                    let band = match repl.tier_of(peer, key) {
                        Some(RateTier::Mid) => 1,
                        Some(RateTier::Far) => 2,
                        _ => 0,
                    };
                    if let Some(a) = ages.get_mut(band) {
                        a.push(f64::from(age));
                    }
                }
            }
        }
    }

    let mut totals = (0u64, 0u64, 0u64, 0u64);
    let mut charged = (0u64, 0u64);
    for c in 0..n {
        if let Some(k) = repl.counters(PeerId(c as u32)) {
            totals.0 += k.bytes;
            totals.1 += k.packets;
            totals.2 += k.records;
            totals.3 += k.omitted;
            charged.0 += k.charged_bytes;
            charged.1 += k.charge_clamped_bytes;
        }
    }
    Ok(ExternalResult {
        per_second: windows.summary(),
        max_packet,
        bytes: totals.0,
        packets: totals.1,
        records: totals.2,
        omitted: totals.3,
        ages,
        events: w_events.summary(),
        link: w_link.bytes.iter().flatten().map(|b| *b as f64).collect(),
        deltas,
        charged,
    })
}

impl ExternalResult {
    fn deferred(&self) -> f64 {
        let offered = self.records + self.omitted;
        if offered == 0 {
            0.0
        } else {
            self.omitted as f64 / offered as f64
        }
    }

    fn burst_row(&self, method: String, send_hz: u32, budgeted: bool) -> BurstRow {
        let ages: Vec<f64> = self.ages.iter().flatten().copied().collect();
        let link_mean = if self.link.is_empty() {
            0.0
        } else {
            self.link.iter().sum::<f64>() / self.link.len() as f64
        };
        BurstRow {
            method,
            send_hz,
            delta_p99: Summary::percentile(&self.deltas, 0.99),
            delta_max: self.deltas.iter().copied().fold(0.0, f64::max),
            link: (
                link_mean,
                Summary::percentile(&self.link, 0.99),
                self.link.iter().copied().fold(0.0, f64::max),
            ),
            deferred: budgeted.then(|| self.deferred()),
            age: budgeted.then(|| {
                (
                    Summary::percentile(&ages, 0.99),
                    ages.iter().copied().fold(0.0, f64::max),
                )
            }),
            charged: self.charged,
        }
    }
}

/// Bytes of a delta-encoder packet with no records, for `schema`.
fn empty_packet_bytes(schema: &SnapshotSchema) -> Result<u64, String> {
    let mut enc = SnapshotEncoder::new(schema.clone());
    let bytes = enc
        .encode(NetTick(0), &WorldSnapshot::empty(), None, 1 << 16)
        .map_err(|e| format!("empty packet: {e}"))?;
    Ok(bytes.len() as u64)
}

/// Measures every method on `trace` with `event_kinds` sent as spawn events (empty: every kind
/// as entities).
pub fn measure(
    trace: &Trace,
    opts: &Options,
    event_kinds: &[u8],
    per_kind: bool,
) -> Result<ModeReport, String> {
    let mut rows = Vec::new();
    let mut kinds = Vec::new();
    let mut event_sizes = None;
    let mut burst = Vec::new();
    let events_mode = !event_kinds.is_empty();
    let (schema, _) = external_schema(trace, opts.position_step_m)?;
    let empty = empty_packet_bytes(&schema)?;
    let budget = (opts.budget_kib * 1024.0).round().max(0.0) as u32;
    for &hz in &opts.send_hz {
        if hz == 0 || !trace.hz.is_multiple_of(hz) {
            return Err(format!(
                "send rate {hz} Hz does not divide the trace's {} Hz",
                trace.hz
            ));
        }
        let modeled = measure_modeled(trace, opts, hz, event_kinds)?;
        if !event_kinds.is_empty() {
            event_sizes = Some(modeled.event_sizes);
        }
        let events = modeled.events;
        rows.push(modeled.raw);
        rows.push(modeled.abs);
        rows.push(modeled.delta);
        if per_kind {
            kinds.extend(modeled.kinds);
        }
        let open = run_external(
            trace,
            opts,
            ExternalRun {
                send_hz: hz,
                budget_bytes: None,
                max_packet: 1 << 20,
                event_kinds,
                only_kind: None,
                charge_events: false,
            },
        )?;
        rows.push(Row {
            method: "external, acked deltas".into(),
            send_hz: hz,
            per_second: open.per_second,
            max_packet: open.max_packet,
            events,
            deferred: None,
            ages: None,
        });
        let held = run_external(
            trace,
            opts,
            ExternalRun {
                send_hz: hz,
                budget_bytes: Some(budget),
                max_packet: opts.mtu,
                event_kinds,
                only_kind: None,
                charge_events: events_mode,
            },
        )?;
        rows.push(Row {
            method: if events_mode {
                format!("external, budget {} KiB/s, events charged", opts.budget_kib)
            } else {
                format!("external, budget {} KiB/s", opts.budget_kib)
            },
            send_hz: hz,
            per_second: held.per_second,
            max_packet: held.max_packet,
            events: if events_mode { held.events } else { events },
            deferred: Some(held.deferred()),
            ages: Some([
                BandAge::of(&held.ages[0]),
                BandAge::of(&held.ages[1]),
                BandAge::of(&held.ages[2]),
            ]),
        });
        if per_kind {
            for k in &trace.kinds {
                if event_kinds.contains(&k.tag) {
                    continue;
                }
                let alone = run_external(
                    trace,
                    opts,
                    ExternalRun {
                        send_hz: hz,
                        budget_bytes: None,
                        max_packet: 1 << 20,
                        event_kinds,
                        only_kind: Some(k.tag),
                        charge_events: false,
                    },
                )?;
                if alone.records == 0 {
                    continue;
                }
                let state = alone.bytes.saturating_sub(alone.packets * empty);
                kinds.push(KindRow {
                    kind: k.name.clone(),
                    method: "external, acked deltas".into(),
                    send_hz: hz,
                    bytes_per_record: state as f64 / alone.records as f64,
                });
            }
        }
        if events_mode {
            let rate = (opts.burst_kib * 1024.0).round().max(0.0) as u32;
            burst.push(open.burst_row("external, no budget".into(), hz, false));
            for charge_events in [false, true] {
                let r = run_external(
                    trace,
                    opts,
                    ExternalRun {
                        send_hz: hz,
                        budget_bytes: Some(rate),
                        max_packet: opts.burst_packet,
                        event_kinds,
                        only_kind: None,
                        charge_events,
                    },
                )?;
                let method = format!(
                    "external, budget {} KiB/s, events {}",
                    opts.burst_kib,
                    if charge_events { "charged" } else { "not charged" }
                );
                burst.push(r.burst_row(method, hz, true));
            }
        }
    }
    let label = if event_kinds.is_empty() {
        "every kind replicated as entities".to_string()
    } else {
        let names: Vec<String> = event_kinds
            .iter()
            .map(|t| kind_info(trace, *t).map_or_else(|| t.to_string(), |k| k.name.clone()))
            .collect();
        format!("{} sent once as spawn events", names.join(", "))
    };
    Ok(ModeReport {
        label,
        event_kinds: event_kinds.to_vec(),
        rows,
        kinds,
        event_sizes,
        burst,
    })
}

// ---------------------------------------------------------------------------------------------
// Report
// ---------------------------------------------------------------------------------------------

/// Renders the shape and the mode reports as markdown.
pub fn render(shape: &TraceShape, opts: &Options, modes: &[ModeReport]) -> String {
    let mut s = String::new();
    let ms = |ticks: f64| ticks * 1000.0 / f64::from(shape.hz.max(1));
    let _ = writeln!(s, "# encode_trace report\n");
    let _ = writeln!(
        s,
        "{} ticks at {} Hz ({:.1} s), {} clients; position step {} m, round trip {} ms, loss {}.\n",
        shape.ticks,
        shape.hz,
        shape.ticks as f64 / f64::from(shape.hz.max(1)),
        shape.clients,
        opts.position_step_m,
        opts.rtt_ms,
        opts.loss
    );
    let _ = writeln!(
        s,
        "| Kind | Mean live | Max live | Spawns | Most in a tick | Most in a second |"
    );
    let _ = writeln!(s, "|---|---:|---:|---:|---:|---:|");
    for k in &shape.kinds {
        let _ = writeln!(
            s,
            "| {} | {:.1} | {} | {} | {} | {} |",
            k.name, k.mean_live, k.max_live, k.spawns, k.most_in_tick, k.most_in_second
        );
    }
    for mode in modes {
        let _ = writeln!(s, "\n## {}\n", mode.label);
        let _ = writeln!(
            s,
            "Bytes per client per second over one-second windows (state; events in their own columns).\n"
        );
        let _ = writeln!(
            s,
            "| Method | Hz | Mean B/s | p95 B/s | Max B/s | Max packet B | Events mean B/s | Events p95 B/s | Total mean B/s | Deferred |"
        );
        let _ = writeln!(s, "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
        for r in &mode.rows {
            let deferred = r
                .deferred
                .map_or_else(|| "-".to_string(), |d| format!("{:.1} %", d * 100.0));
            let _ = writeln!(
                s,
                "| {} | {} | {:.0} | {:.0} | {:.0} | {} | {:.0} | {:.0} | {:.0} | {} |",
                r.method,
                r.send_hz,
                r.per_second.mean,
                r.per_second.p95,
                r.per_second.max,
                r.max_packet,
                r.events.mean,
                r.events.p95,
                r.per_second.mean + r.events.mean,
                deferred
            );
        }
        if let Some((fired, ended)) = mode.event_sizes {
            let _ = writeln!(
                s,
                "\nOne spawn event's codec payload is {fired:.1} B and one end event's {ended:.1} B; framing adds about 3 B per message."
            );
        }
        let aged: Vec<&Row> = mode.rows.iter().filter(|r| r.ages.is_some()).collect();
        if !aged.is_empty() {
            let _ = writeln!(
                s,
                "\nUpdate age under the budget: ticks (and ms) since the newest record of a relevant entity the client holds, sampled every send.\n"
            );
            let _ = writeln!(s, "| Hz | Band | p50 | p95 | Max | Samples |");
            let _ = writeln!(s, "|---:|---|---:|---:|---:|---:|");
            for r in aged {
                if let Some(bands) = &r.ages {
                    for (name, b) in ["near", "mid", "far"].iter().zip(bands) {
                        let _ = writeln!(
                            s,
                            "| {} | {} | {:.0} ({:.0} ms) | {:.0} ({:.0} ms) | {:.0} ({:.0} ms) | {} |",
                            r.send_hz,
                            name,
                            b.p50,
                            ms(b.p50),
                            b.p95,
                            ms(b.p95),
                            b.max,
                            ms(b.max),
                            b.samples
                        );
                    }
                }
            }
        }
        if !mode.kinds.is_empty() {
            let _ = writeln!(s, "\nBytes per record by kind (one entity in one packet).\n");
            let _ = writeln!(s, "| Kind | Method | Hz | B/record |");
            let _ = writeln!(s, "|---|---|---:|---:|");
            for k in &mode.kinds {
                let _ = writeln!(
                    s,
                    "| {} | {} | {} | {:.2} |",
                    k.kind, k.method, k.send_hz, k.bytes_per_record
                );
            }
        }
        if !mode.burst.is_empty() {
            let _ = writeln!(
                s,
                "\n### Burst: {} KiB/s per client, state packets up to {} B\n",
                opts.burst_kib, opts.burst_packet
            );
            let _ = writeln!(
                s,
                "Per client and send: state packet plus event messages. Link: per client and one-second window. \
                 Age: ticks since the newest record of a held entity, every band, sampled every send.\n"
            );
            let _ = writeln!(
                s,
                "| Method | Hz | Send p99 B | Send max B | Link mean KiB/s | Link p99 KiB/s | Link max KiB/s | Deferred | Age p99 | Age max | Charged B | Clamped B |"
            );
            let _ = writeln!(s, "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
            for b in &mode.burst {
                let age = |t: Option<f64>| {
                    t.map_or_else(|| "-".to_string(), |t| format!("{t:.0} ({:.0} ms)", ms(t)))
                };
                let _ = writeln!(
                    s,
                    "| {} | {} | {:.0} | {:.0} | {:.1} | {:.1} | {:.1} | {} | {} | {} | {} | {} |",
                    b.method,
                    b.send_hz,
                    b.delta_p99,
                    b.delta_max,
                    b.link.0 / 1024.0,
                    b.link.1 / 1024.0,
                    b.link.2 / 1024.0,
                    b.deferred
                        .map_or_else(|| "-".to_string(), |d| format!("{:.1} %", d * 100.0)),
                    age(b.age.map(|a| a.0)),
                    age(b.age.map(|a| a.1)),
                    b.charged.0,
                    b.charged.1
                );
            }
        }
    }
    s
}

// ---------------------------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------------------------

fn parse_list<T: std::str::FromStr>(s: &str, what: &str) -> Result<Vec<T>, String> {
    s.split(',')
        .filter(|w| !w.is_empty())
        .map(|w| {
            w.trim()
                .parse::<T>()
                .map_err(|_| format!("`{w}` is not a valid {what}"))
        })
        .collect()
}

/// Runs the tool on command-line arguments (without the program name) and returns the report.
pub fn run(args: &[String]) -> Result<String, String> {
    let mut opts = Options::default();
    let mut trace_path: Option<String> = None;
    let mut write_path: Option<String> = None;
    let mut out_path: Option<String> = None;
    let mut seconds = 30.0f32;
    let mut event_kinds: Option<Vec<u8>> = None;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or_else(|| format!("{flag} needs a value"));
        let num = |v: String, what: &str| {
            v.parse::<f64>()
                .map_err(|_| format!("`{v}` is not a valid {what}"))
        };
        match flag.as_str() {
            "--trace" => trace_path = Some(value()?),
            "--write-trace" => write_path = Some(value()?),
            "--out" => out_path = Some(value()?),
            "--seconds" => seconds = num(value()?, "length")? as f32,
            "--seed" => {
                opts.seed = value()?
                    .parse()
                    .map_err(|_| "--seed needs an integer".to_string())?
            }
            "--send-hz" => opts.send_hz = parse_list(&value()?, "send rate")?,
            "--budget-kib" => opts.budget_kib = num(value()?, "budget")? as f32,
            "--mtu" => opts.mtu = num(value()?, "packet size")? as usize,
            "--rtt-ms" => opts.rtt_ms = num(value()?, "round trip")? as u32,
            "--loss" => opts.loss = num(value()?, "loss")? as f32,
            "--event-kinds" => event_kinds = Some(parse_list(&value()?, "kind tag")?),
            "--position-step" => opts.position_step_m = num(value()?, "position step")? as f32,
            "--burst-kib" => opts.burst_kib = num(value()?, "burst rate")? as f32,
            "--burst-packet" => opts.burst_packet = num(value()?, "packet size")? as usize,
            "--help" | "-h" => return Ok(HELP.to_string()),
            other => return Err(format!("unknown option `{other}` (try --help)")),
        }
    }
    if !(seconds > 0.0 && seconds <= 3600.0) {
        return Err(format!("--seconds must be in (0, 3600], is {seconds}"));
    }
    if !(0.0..1.0).contains(&opts.loss) {
        return Err(format!("--loss must be in [0, 1), is {}", opts.loss));
    }
    if opts.mtu < 64 {
        return Err(format!("--mtu must be >= 64, is {}", opts.mtu));
    }
    if opts.burst_packet < 64 {
        return Err(format!("--burst-packet must be >= 64, is {}", opts.burst_packet));
    }
    if !(opts.position_step_m > 0.0 && opts.position_step_m.is_finite()) {
        return Err(format!(
            "--position-step must be > 0, is {}",
            opts.position_step_m
        ));
    }
    let trace_hz = |hz: u32| -> Result<(), String> {
        match opts.send_hz.iter().find(|s| **s == 0 || !hz.is_multiple_of(**s)) {
            Some(bad) => Err(format!("send rate {bad} Hz does not divide the trace's {hz} Hz")),
            None => Ok(()),
        }
    };
    if trace_path.is_none() {
        trace_hz(SyntheticConfig::vehicle_match(seconds, opts.seed).hz)?;
    }
    let (trace, default_events) = match &trace_path {
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
            (
                parse_trace(&text).map_err(|e| format!("{path}: {e}"))?,
                Vec::new(),
            )
        }
        None => (
            synthesize(&SyntheticConfig::vehicle_match(seconds, opts.seed)),
            vec![KIND_SHELL, KIND_ROCKET],
        ),
    };
    if let Some(path) = &write_path {
        std::fs::write(path, write_trace(&trace)).map_err(|e| format!("cannot write {path}: {e}"))?;
    }
    trace_hz(trace.hz)?;
    let event_kinds = event_kinds.unwrap_or(default_events);
    let shape = trace_shape(&trace);
    let mut modes = vec![measure(&trace, &opts, &[], true)?];
    if !event_kinds.is_empty() {
        modes.push(measure(&trace, &opts, &event_kinds, false)?);
    }
    let report = render(&shape, &opts, &modes);
    if let Some(path) = &out_path {
        std::fs::write(path, &report).map_err(|e| format!("cannot write {path}: {e}"))?;
    }
    Ok(report)
}

const HELP: &str = "encode_trace: measure a game-owned simulation's replication bytes\n\
usage: encode_trace [--trace FILE] [--write-trace FILE] [--seconds S] [--seed N]\n\
                    [--send-hz 20,30] [--budget-kib 32] [--mtu 1200] [--rtt-ms 100]\n\
                    [--loss 0] [--event-kinds 1,2] [--position-step 0.001]\n\
                    [--burst-kib 55] [--burst-packet 32000] [--out FILE]\n";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(report) => {
            print!("{report}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("encode_trace: {e}");
            ExitCode::from(2)
        }
    }
}
