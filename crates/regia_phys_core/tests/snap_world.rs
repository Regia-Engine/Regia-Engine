// SPDX-License-Identifier: MPL-2.0
//! A stand-in world built on `arena` + `snap`, driven through the scenarios a game's sim tests
//! run on its snapshot: lockstep determinism, round trip and continuation, refusal of bad bytes,
//! layout partitions, forking from shared static data, seeking by restore and replay, host pause,
//! and storage under `Snapshot` (`DetState`).
//!
//! The fork pattern: a world splits into `Arc`-shared static data (tables that never change during
//! a match: class stats, hull geometry, terrain) and the dynamic state the snapshot holds. A fork
//! decodes only the dynamic bytes and clones the `Arc`s, so forking a world for a prediction or a
//! seek costs the state's size, not the tables'. The static data is not in the snapshot; a fork
//! from a template whose statics differ is the caller's error to prevent (compare a fingerprint).

use std::sync::Arc;

#[path = "support/rng.rs"]
mod rng;
use regia_phys_core::arena::{Arena, EntityId, Slot};
use regia_phys_core::snap::{self, Codec, Error, Layout, Marks, Reader, Writer};
use regia_phys_core::state::{self, DetReader, DetState, DetStateError, DetWriter};
use regia_phys_core::types::{BasisPose, Collider, ColliderShape, Vec3};
use rng::Rng;

/// The step length, in seconds.
const DT: f32 = 1.0 / 32.0;
/// The stand-in format's slot ceiling.
const MAX_SLOTS: usize = 4096;
/// The stand-in format version.
const VERSION: u32 = 1;

/// Static data shared by every fork of a world.
#[derive(Debug, PartialEq)]
struct Statics {
    gravity: f32,
    names: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Body {
    transform: BasisPose,
    velocity: Vec3,
    radius: f32,
    collider: Collider,
    label: String,
}

impl Codec for Body {
    fn encode(&self, w: &mut Writer) {
        self.transform.encode(w);
        w.put_vec3(self.velocity);
        w.put_f32(self.radius);
        self.collider.encode(w);
        w.put_str(&self.label);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        Ok(Body {
            transform: BasisPose::decode(r)?,
            velocity: r.vec3()?,
            radius: r.f32()?,
            collider: Collider::decode(r)?,
            label: r.string()?,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
struct State {
    /// Host ticks, paused or not.
    tick: u64,
    /// Ticks the simulation advanced; never ahead of `tick`.
    simulation_tick: u64,
    paused: bool,
    rng: u64,
    arena: Arena<Body>,
    next_shot: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PartKind {
    Head,
    SlotCount,
    Slot {
        index: u32,
        generation: u32,
        present: bool,
    },
    Tail,
}

impl State {
    fn new() -> Self {
        State {
            tick: 0,
            simulation_tick: 0,
            paused: false,
            rng: 0x9e37_79b9_7f4a_7c15,
            arena: Arena::new(),
            next_shot: 0,
        }
    }

    fn encode_marked(&self, w: &mut Writer, marks: &mut Marks<PartKind>) {
        w.put_u64(self.tick);
        w.put_u64(self.simulation_tick);
        w.put_flag(self.paused);
        w.put_u64(self.rng);
        marks.cut(w, PartKind::Head);
        self.arena.encode_marked(
            w,
            marks,
            PartKind::SlotCount,
            |index, slot: &Slot<Body>| PartKind::Slot {
                index,
                generation: slot.generation,
                present: slot.entity.is_some(),
            },
            |w, b| b.encode(w),
        );
        w.put_u32(self.next_shot);
        marks.cut(w, PartKind::Tail);
    }

    fn bytes(&self) -> Vec<u8> {
        let mut w = Writer::new();
        self.encode(&mut w);
        w.finish().unwrap_or_default()
    }

    fn hash(&self) -> u64 {
        snap::fnv1a(&self.bytes())
    }

    fn restore(bytes: &[u8]) -> Result<State, Error> {
        snap::decode_canonical(bytes, VERSION, State::decode, State::encode)
    }
}

impl Codec for State {
    fn encode(&self, w: &mut Writer) {
        self.encode_marked(w, &mut Marks::off());
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        let tick = r.counter64()?;
        let simulation_tick = r.counter64()?;
        if simulation_tick > tick {
            return Err(Error::Invalid("simulation time is ahead of the host clock"));
        }
        let paused = r.flag()?;
        let rng = r.u64()?;
        let arena = Arena::decode(r, MAX_SLOTS, Body::decode)?;
        let next_shot = r.counter32()?;
        Ok(State {
            tick,
            simulation_tick,
            paused,
            rng,
            arena,
            next_shot,
        })
    }
}

impl DetState for State {
    const STATE_TAG: [u8; 8] = *b"snapwrld";
    const STATE_VERSION: u32 = VERSION;
    fn save(&self, w: &mut DetWriter) {
        snap::put_det(w, self);
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        snap::take_det(r, VERSION)
    }
}

#[derive(Clone, Copy, Debug)]
enum Command {
    Spawn(Vec3),
    Despawn(EntityId),
    Push(EntityId, Vec3),
    Pause(bool),
}

struct World {
    statics: Arc<Statics>,
    state: State,
}

impl World {
    fn new() -> Self {
        World {
            statics: Arc::new(Statics {
                gravity: 9.75,
                names: (0..64).map(|i| format!("class-{i}")).collect(),
            }),
            state: State::new(),
        }
    }

    /// A world with this world's statics and the state in `bytes`; the template is not touched.
    fn fork(&self, bytes: &[u8]) -> Result<World, Error> {
        Ok(World {
            statics: Arc::clone(&self.statics),
            state: State::restore(bytes)?,
        })
    }

    fn next_rng(&mut self) -> u64 {
        // xorshift64: integer-only, the same on every target.
        let mut x = self.state.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state.rng = x;
        x
    }

    fn step(&mut self, commands: &[Command]) {
        let s = &mut self.state;
        s.tick += 1;
        if s.paused {
            // Only an unpause gets through; gameplay state does not move.
            if commands.iter().any(|c| matches!(c, Command::Pause(false))) {
                s.paused = false;
            }
            return;
        }
        s.simulation_tick += 1;
        for c in commands {
            match *c {
                Command::Spawn(at) => {
                    let n = self.statics.names.len();
                    let label = self.statics.names[(self.state.next_shot as usize) % n].clone();
                    self.state.next_shot += 1;
                    let body = Body {
                        transform: BasisPose::at(at),
                        velocity: Vec3::new(0.5, 4.0, -0.25),
                        radius: 0.5,
                        collider: Collider {
                            shape: ColliderShape::Sphere { radius: 0.5 },
                            mass: 2.0,
                        },
                        label,
                    };
                    self.state.arena.insert(body).ok();
                }
                Command::Despawn(id) => {
                    self.state.arena.remove(id);
                }
                Command::Push(id, dv) => {
                    if let Some(b) = self.state.arena.get_mut(id) {
                        b.velocity.x += dv.x;
                        b.velocity.y += dv.y;
                        b.velocity.z += dv.z;
                    }
                }
                Command::Pause(p) => self.state.paused = p,
            }
        }
        let g = self.statics.gravity;
        let jitter = (self.next_rng() >> 40) as f32 * (1.0 / 16_777_216.0);
        for b in self.state.arena.values_mut() {
            b.velocity.y -= g * DT;
            b.velocity.x += (jitter - 0.5) * 0.01;
            let p = &mut b.transform.position;
            p.x += b.velocity.x * DT;
            p.y += b.velocity.y * DT;
            p.z += b.velocity.z * DT;
            if p.y < 0.0 {
                p.y = 0.0;
                b.velocity.y *= -0.5;
            }
        }
    }
}

/// The commands for a tick: a function of the tick and the live ids only, so a replay from any
/// restored tick issues the same commands.
fn commands_for(tick: u64, state: &State) -> Vec<Command> {
    let mut rng = Rng::new(0xc0de_0000 ^ tick);
    let mut out = Vec::new();
    let live: Vec<EntityId> = state.arena.iter().map(|(id, _)| id).collect();
    if tick.is_multiple_of(3) && live.len() < 40 {
        out.push(Command::Spawn(Vec3::new(
            rng.f32() * 10.0,
            1.0 + rng.f32(),
            rng.f32() * 10.0,
        )));
    }
    if !live.is_empty() && tick.is_multiple_of(5) {
        out.push(Command::Despawn(live[(rng.next_u32() as usize) % live.len()]));
    }
    if !live.is_empty() && tick.is_multiple_of(2) {
        let id = live[(rng.next_u32() as usize) % live.len()];
        out.push(Command::Push(
            id,
            Vec3::new(rng.f32() - 0.5, rng.f32() * 2.0, rng.f32() - 0.5),
        ));
    }
    if tick.is_multiple_of(11) {
        // A stale id: refers to a generation that was never handed out.
        out.push(Command::Despawn(EntityId {
            index: 0,
            generation: u32::MAX - 3,
        }));
    }
    out
}

fn run(world: &mut World, ticks: u64) -> Vec<u64> {
    let mut hashes = Vec::with_capacity(ticks as usize);
    for _ in 0..ticks {
        let cmds = commands_for(world.state.tick, &world.state);
        world.step(&cmds);
        hashes.push(world.state.hash());
    }
    hashes
}

#[test]
fn two_worlds_stay_identical_for_ten_thousand_ticks() {
    let mut a = World::new();
    let mut b = World::new();
    let ha = run(&mut a, 10_000);
    let hb = run(&mut b, 10_000);
    assert_eq!(ha, hb);
    assert_eq!(a.state, b.state);
    let distinct: std::collections::BTreeSet<u64> = ha.iter().copied().collect();
    assert!(distinct.len() > 9_000, "the hash moves with the state");
    assert!(a.state.arena.len() > 3);
}

/// The state word after 3000 ticks, and a fold of every tick's word, locked across targets: the
/// step's `f32` arithmetic (separate multiplies and adds, no fused ops) and the codec both match.
#[test]
fn world_run_golden() {
    let mut a = World::new();
    let hashes = run(&mut a, 3000);
    let fold = hashes
        .iter()
        .fold(snap::FNV_OFFSET, |h, x| snap::fnv1a_extend(h, &x.to_le_bytes()));
    let got = (a.state.hash(), fold, a.state.bytes().len());
    println!(
        "golden world_run: 0x{:016x} fold 0x{:016x} len {}",
        got.0, got.1, got.2
    );
    assert_eq!(
        got,
        (0x6ee0_d305_835b_0895, 0x8f59_6354_7822_eca1, 3629),
        "the world run moved"
    );
}

#[test]
fn round_trip_then_continue_matches_the_uninterrupted_run() {
    let mut a = World::new();
    run(&mut a, 700);
    let bytes = a.state.bytes();
    let mut b = World::new();
    b.state = State::restore(&bytes).unwrap_or_else(|e| panic!("restore: {e}"));
    assert_eq!(b.state, a.state);
    assert_eq!(b.state.bytes(), bytes);
    assert_eq!(run(&mut a, 500), run(&mut b, 500));
}

#[test]
fn bad_bytes_are_refused() {
    let mut a = World::new();
    run(&mut a, 300);
    let bytes = a.state.bytes();
    // Every strict prefix.
    for cut in 0..bytes.len() {
        assert!(State::restore(&bytes[..cut]).is_err(), "prefix {cut} accepted");
    }
    // Trailing bytes.
    let mut long = bytes.clone();
    long.push(0);
    assert_eq!(State::restore(&long).err(), Some(Error::TrailingBytes));
    // A huge slot count is refused before any slot is read.
    let mut huge = bytes[..25].to_vec();
    huge.extend_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        State::restore(&huge).err(),
        Some(Error::Invalid("too many entity slots"))
    );
    let mut short = bytes[..25].to_vec();
    short.extend_from_slice(&100u32.to_le_bytes());
    short.extend_from_slice(&[0; 40]);
    assert_eq!(State::restore(&short).err(), Some(Error::Truncated));
    // A bad flag byte.
    let mut flag = bytes.clone();
    flag[16] = 2;
    assert_eq!(
        State::restore(&flag).err(),
        Some(Error::Invalid("flag byte is not 0 or 1"))
    );
}

#[test]
fn layout_partitions_every_snapshot_of_a_long_run() {
    let mut a = World::new();
    for _ in 0..40 {
        run(&mut a, 25);
        let bytes = a.state.bytes();
        let (state, layout): (State, Layout<PartKind>) =
            snap::decode_with_layout(&bytes, VERSION, State::decode, |s, w, m| s.encode_marked(w, m))
                .unwrap_or_else(|e| panic!("layout: {e}"));
        assert_eq!(state, a.state);
        assert!(layout.is_partition());
        assert_eq!(layout.parts.len(), a.state.arena.slots().len() + 3);
        assert_eq!(layout.parts[0].kind, PartKind::Head);
        assert_eq!(layout.parts[0].range, 0..25);
    }
    // One step later, the head changes and so does at least one live slot.
    let before = a.state.bytes();
    let (_, lb) = snap::decode_with_layout(&before, VERSION, State::decode, |s, w, m| s.encode_marked(w, m))
        .unwrap_or_else(|e| panic!("{e}"));
    run(&mut a, 1);
    let after = a.state.bytes();
    let (_, la) = snap::decode_with_layout(&after, VERSION, State::decode, |s, w, m| s.encode_marked(w, m))
        .unwrap_or_else(|e| panic!("{e}"));
    let changed = lb.changed(&before, &la, &after);
    assert!(changed.contains(&&PartKind::Head));
    assert!(
        changed
            .iter()
            .any(|k| matches!(k, PartKind::Slot { present: true, .. }))
    );
}

#[test]
fn fork_shares_statics_and_continues_identically() {
    let mut template = World::new();
    run(&mut template, 400);
    let bytes = template.state.bytes();
    let template_state = template.state.clone();

    let mut fork = template.fork(&bytes).unwrap_or_else(|e| panic!("fork: {e}"));
    assert!(
        Arc::ptr_eq(&fork.statics, &template.statics),
        "statics are shared, not copied"
    );
    assert_eq!(Arc::strong_count(&template.statics), 2);

    // A world with its own, equal statics continues the same way as the fork.
    let mut separate = World::new();
    separate.state = State::restore(&bytes).unwrap_or_else(|e| panic!("{e}"));
    assert!(!Arc::ptr_eq(&separate.statics, &template.statics));
    assert_eq!(*separate.statics, *template.statics);
    assert_eq!(run(&mut fork, 300), run(&mut separate, 300));
    assert_eq!(
        template.state, template_state,
        "forking never changes the template"
    );
    drop(fork);
    assert_eq!(Arc::strong_count(&template.statics), 1);
}

#[test]
fn clones_and_restores_are_independent() {
    let mut a = World::new();
    run(&mut a, 200);
    let saved = a.state.clone();
    let bytes = a.state.bytes();
    run(&mut a, 50);
    assert_ne!(a.state, saved);
    assert_eq!(
        saved.bytes(),
        bytes,
        "the saved clone did not move with the world"
    );
    let restored = State::restore(&bytes).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(restored, saved);
}

#[test]
fn seek_by_restore_and_replay_reproduces_the_timeline() {
    let mut a = World::new();
    let mut keyframes = Vec::new();
    let mut timeline = Vec::new();
    for _ in 0..10 {
        keyframes.push(a.state.bytes());
        timeline.extend(run(&mut a, 100));
    }
    // Seek to every keyframe and replay to the end.
    for (k, frame) in keyframes.iter().enumerate() {
        let mut w = World::new();
        w.state = State::restore(frame).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(w.state.tick, (k as u64) * 100);
        let replay = run(&mut w, 1000 - (k as u64) * 100);
        assert_eq!(replay, timeline[k * 100..], "seek to keyframe {k}");
    }
}

#[test]
fn host_pause_freezes_gameplay_and_survives_a_restore() {
    let mut a = World::new();
    run(&mut a, 50);
    a.step(&[Command::Pause(true)]);
    assert!(a.state.paused);
    let frozen = a.state.clone();
    for _ in 0..30 {
        let cmds = commands_for(a.state.tick, &a.state);
        a.step(&cmds);
    }
    assert_eq!(a.state.tick, frozen.tick + 30);
    assert_eq!(
        a.state.simulation_tick, frozen.simulation_tick,
        "simulation time stopped"
    );
    let mut same_tick = a.state.clone();
    same_tick.tick = frozen.tick;
    assert_eq!(
        same_tick.bytes(),
        frozen.bytes(),
        "gameplay bytes unchanged while paused"
    );

    // The pause is state: a restored world is still paused and resumes the same way.
    let mut b = World::new();
    b.state = State::restore(&a.state.bytes()).unwrap_or_else(|e| panic!("{e}"));
    assert!(b.state.paused);
    a.step(&[Command::Pause(false)]);
    b.step(&[Command::Pause(false)]);
    assert!(!a.state.paused);
    assert_eq!(run(&mut a, 100), run(&mut b, 100));

    // Simulation time ahead of the host clock is refused.
    let mut future = a.state.clone();
    future.simulation_tick = future.tick + 1;
    assert_eq!(
        State::restore(&future.bytes()).err(),
        Some(Error::Invalid("simulation time is ahead of the host clock"))
    );
}

#[test]
fn the_codec_sits_under_det_state() {
    let mut a = World::new();
    run(&mut a, 500);
    let framed = state::snapshot(&a.state, a.state.tick).unwrap_or_else(|e| panic!("snapshot: {e}"));
    let (tick, back): (u64, State) = state::restore(&framed).unwrap_or_else(|e| panic!("restore: {e}"));
    assert_eq!(tick, a.state.tick);
    assert_eq!(back, a.state);
    assert_eq!(back.hash(), a.state.hash());

    // The DetState body is the codec bytes behind a u32 length.
    let body = state::to_bytes(&a.state).unwrap_or_else(|e| panic!("{e}"));
    let codec = a.state.bytes();
    assert_eq!(&body[4..], &codec[..]);
    assert_eq!(body[..4], (codec.len() as u32).to_le_bytes());

    // A blob that decodes but is not canonical is a bad value of the state.
    let mut w = DetWriter::new();
    let mut bad = codec.clone();
    bad[16] = 7;
    w.bytes(&bad);
    let bytes = w.into_bytes().unwrap_or_default();
    let err = state::from_bytes::<State>(&bytes, Default::default()).err();
    assert_eq!(err.map(|e| e.code()), Some("bad_value"));
}
