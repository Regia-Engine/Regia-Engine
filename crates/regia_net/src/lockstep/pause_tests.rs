// SPDX-License-Identifier: MPL-2.0
//! The lockstep multiplayer pause end to end (spec 124 § 8, ADR-11575): a listen host and up to
//! seven seats on seeded virtual-time links, every peer stepping the pause ledger from the control
//! records the host stamps into frames. Seeded, no wall clock, no sleeps.

use std::collections::{BTreeMap, VecDeque};

use regia_rules::match_flow::{FlowInput, FlowSettings, Issuer, MatchFlow};
use regia_rules::pause::{PauseCtl, PauseEvent, PauseLedger, PausePhase, PausePolicy, PauseRoles};

use super::*;
use crate::desync::{DesyncHash, DesyncReport};
use crate::payload::NetGame;

struct Game;
impl NetGame for Game {
    type Message = Vec<u8>;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "test.pause";
    const PROTOCOL_VERSION: u32 = 1;
}

/// The flow input codes the match-flow test sends as game inputs.
const FLOW_PAUSE: u8 = 1;
const FLOW_RESUME: u8 = 2;

fn mix(mut h: u64, v: u64) -> u64 {
    h ^= v
        .wrapping_add(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(h << 6)
        .wrapping_add(h >> 2);
    h.wrapping_mul(0x0000_0100_0000_01b3)
}

/// A deterministic world that advances only on the steps the ledger lets it run: its hash after
/// the k-th world step depends on k and the seats, never on the frame's tick.
#[derive(Debug, Clone, Default)]
struct Sim {
    state: u64,
    steps: u64,
    /// The hash after each world step, in order.
    by_step: Vec<u64>,
}

impl DesyncHash for Sim {
    fn world_hash(&self, _tick: u64) -> u64 {
        mix(self.state, self.steps)
    }
    fn subsystem_hashes(&self, _tick: u64, out: &mut Vec<(&'static str, u64)>) {
        out.clear();
        out.push(("world", self.state));
        out.push(("steps", self.steps));
    }
}

impl Sim {
    fn fold(&mut self, frame: &LockstepFrame<u8>) {
        self.state = mix(self.state, self.steps);
        for (seat, _) in &frame.inputs {
            self.state = mix(self.state, u64::from(seat.0));
        }
        self.steps += 1;
        self.by_step.push(self.state);
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = self.state.to_le_bytes().to_vec();
        out.extend(self.steps.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Self {
        let mut a = [0u8; 8];
        let mut b = [0u8; 8];
        a.copy_from_slice(&bytes[..8]);
        b.copy_from_slice(&bytes[8..16]);
        Self {
            state: u64::from_le_bytes(a),
            steps: u64::from_le_bytes(b),
            by_step: Vec::new(),
        }
    }
}

struct Link {
    latency_ms: u64,
    loss_per_mille: u64,
    rng: u64,
    queue: VecDeque<(u64, Lane, Vec<u8>)>,
}

impl Link {
    fn new(latency_ms: u64, loss_per_mille: u64, seed: u64) -> Self {
        Self {
            latency_ms,
            loss_per_mille,
            rng: seed,
            queue: VecDeque::new(),
        }
    }

    /// SplitMix64 (public domain, S. Vigna).
    fn next(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn send(&mut self, now: u64, out: Outgoing) {
        if out.lane == Lane::Datagram && self.next() % 1000 < self.loss_per_mille {
            return;
        }
        self.queue.push_back((now + self.latency_ms, out.lane, out.bytes));
    }

    fn due(&mut self, now: u64) -> Vec<(Lane, Vec<u8>)> {
        let mut out = Vec::new();
        while self.queue.front().is_some_and(|(at, _, _)| *at <= now) {
            if let Some((_, lane, bytes)) = self.queue.pop_front() {
                out.push((lane, bytes));
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wifi {
    Good,
    Bad,
}

impl Wifi {
    fn link(self, id: u16, seed: u64) -> Link {
        match self {
            Self::Good => Link::new(8 + u64::from(id) * 3, 5, seed),
            Self::Bad => Link::new(35 + u64::from(id) * 6, 60, seed),
        }
    }
}

/// One step a peer stepped: `(tick, world ran, plain world hash, ledger digest, phase)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stepped {
    tick: u64,
    ran: bool,
    hash: u64,
    digest: Option<u64>,
}

#[derive(Default)]
struct Peer {
    sim: Sim,
    log: Vec<Stepped>,
    plain: BTreeMap<u64, u64>,
    pause_events: Vec<PauseEvent>,
    flow: Option<MatchFlow>,
    flow_ran: Vec<(u64, bool)>,
    /// Flow inputs the flow refused: `(frame tick, error)`, for the failure messages.
    flow_refused: Vec<(u64, String)>,
    /// The world after each vote checkpoint, for the quorum repair's state transfer.
    snaps: BTreeMap<u64, Sim>,
}

/// Snapshots kept per peer: past the vote deadline's checkpoints.
const SNAPS: usize = 40;

impl Peer {
    /// Steps one frame: the flow (when the test runs one), then the world when the ledger runs.
    fn step(&mut self, frame: &LockstepFrame<u8>, ran: bool, digest: Option<u64>) -> u64 {
        if let Some(flow) = &mut self.flow {
            for (seat, input) in &frame.inputs {
                // Only the host sends flow inputs in this rig.
                if seat.0 != 0 {
                    continue;
                }
                let issuer = Issuer::host();
                let code = match input {
                    SeatInput::Present(code) => Some(*code),
                    _ => None,
                };
                let flow_input = match code {
                    Some(FLOW_PAUSE) => Some(FlowInput::Pause { name: "host".into() }),
                    Some(FLOW_RESUME) => Some(FlowInput::Resume {
                        name: "host".into(),
                        host: false,
                    }),
                    _ => None,
                };
                if let Some(flow_input) = flow_input
                    && let Err(e) = flow.apply_from(issuer, &flow_input)
                {
                    self.flow_refused.push((frame.tick, format!("{e:?}")));
                }
            }
            let step = flow.step();
            self.flow_ran.push((frame.tick, step.ran));
        }
        if ran {
            self.sim.fold(frame);
        }
        let hash = self.sim.world_hash(frame.tick);
        self.log.push(Stepped {
            tick: frame.tick,
            ran,
            hash,
            digest,
        });
        self.snap(frame.tick);
        hash
    }

    /// Keeps the world after `tick` when it is a vote checkpoint.
    fn snap(&mut self, tick: u64) {
        if !tick.is_multiple_of(u64::from(config().hash_every)) {
            return;
        }
        self.snaps.insert(tick, self.sim.clone());
        while self.snaps.len() > SNAPS {
            self.snaps.pop_first();
        }
    }

    fn first_frozen_after(&self, from: u64) -> Option<u64> {
        self.log.iter().find(|s| s.tick >= from && !s.ran).map(|s| s.tick)
    }

    fn first_ran_after(&self, from: u64) -> Option<u64> {
        self.log.iter().find(|s| s.tick > from && s.ran).map(|s| s.tick)
    }
}

struct Node {
    seat: LockstepSeat<Game>,
    peer: Peer,
    down: Link,
    up: Link,
    seat_events: Vec<SeatEvent>,
    joined: bool,
}

struct Rig {
    now: u64,
    host: LockstepHost<Game>,
    host_peer: Peer,
    host_events: Vec<HostEvent>,
    nodes: BTreeMap<SeatId, Node>,
    wifi: Wifi,
    /// Flow inputs to send: `(seat, capture tick) -> code`.
    script: BTreeMap<(u16, u64), u8>,
    /// The host's ledger phase after each frame it built: `(tick, phase name)`.
    host_phase: Vec<(u64, &'static str)>,
    refused: Vec<&'static str>,
    /// Whether the rig answers [`SeatEvent::Resync`] with the state transfer (the quorum repair).
    repair: bool,
    /// Seats repaired: `(seat, checkpoint tick)`.
    repaired: Vec<(SeatId, u64)>,
}

const LOCAL: SeatId = SeatId(0);

fn roles() -> PauseRoles {
    PauseRoles {
        host: Some(LOCAL.0),
        ..PauseRoles::default()
    }
}

fn phase_name(ledger: Option<&PauseLedger>) -> &'static str {
    match ledger.map(|l| &l.phase) {
        None => "none",
        Some(PausePhase::Running { .. }) => "running",
        Some(PausePhase::Paused { .. }) => "paused",
        Some(PausePhase::Countdown { .. }) => "countdown",
    }
}

fn config() -> LockstepConfig {
    LockstepConfig::default()
}

impl Rig {
    fn new(seats: u16, wifi: Wifi, policy: Option<PausePolicy>, seed: u64, flow: bool) -> Self {
        let config = config();
        let mut host = LockstepHost::<Game>::new(config.clone(), HostRole::Listen(LOCAL));
        host.set_pause_policy(policy.as_ref(), roles());
        host.add_seat(LOCAL);
        let new_flow = || {
            flow.then(|| {
                let mut f = MatchFlow::new(FlowSettings::default());
                // The match's players are seated in the flow (team 1, one slot per lockstep seat): the
                // ledger refuses a pause with nobody playing (`NoPlayers`).
                for slot in 0..seats {
                    let slot = u8::try_from(slot).expect("a test seat fits a slot");
                    f.seat_player(regia_rules::match_flow::SeatId::new(1, slot))
                        .expect("seated");
                }
                f.set_pause_policy(policy.clone());
                f
            })
        };
        let mut nodes = BTreeMap::new();
        for id in 1..seats {
            let seat = SeatId(id);
            host.add_seat(seat);
            let mut s = LockstepSeat::new(config.clone(), seat);
            s.set_pause_policy(policy.as_ref(), roles());
            nodes.insert(
                seat,
                Node {
                    seat: s,
                    peer: Peer {
                        flow: new_flow(),
                        ..Peer::default()
                    },
                    down: wifi.link(id, seed ^ (0x100 + u64::from(id))),
                    up: wifi.link(id, seed ^ (0x200 + u64::from(id))),
                    seat_events: Vec::new(),
                    joined: true,
                },
            );
        }
        host.start(0);
        Self {
            now: 0,
            host,
            host_peer: Peer {
                flow: new_flow(),
                ..Peer::default()
            },
            host_events: Vec::new(),
            nodes,
            wifi,
            script: BTreeMap::new(),
            host_phase: Vec::new(),
            refused: Vec::new(),
            repair: false,
            repaired: Vec::new(),
        }
    }

    /// The quorum repair's state transfer (spec 124 § 8.3): `target` takes `source`'s world at the
    /// checkpoint `tick` and the pause ledger section after it, then replays its frames after the
    /// checkpoint.
    fn transfer(&mut self, target: SeatId, tick: u64, source: Voter) {
        let (snap, section) = match source {
            Voter::Seat(s) if s == LOCAL => (
                self.host_peer.snaps.get(&tick).cloned(),
                self.host.pause_section_at(tick),
            ),
            Voter::Seat(s) => match self.nodes.get(&s) {
                Some(n) => (n.peer.snaps.get(&tick).cloned(), n.seat.pause_section_at(tick)),
                None => (None, None),
            },
            Voter::Observer => (None, None),
        };
        let snap = snap.unwrap_or_else(|| panic!("{source:?} holds its world at {tick}"));
        let section = section.unwrap_or_else(|| panic!("{source:?} holds its ledger at {tick}"));
        let Some(node) = self.nodes.get_mut(&target) else {
            return;
        };
        node.seat
            .load_resync_sections(tick, std::slice::from_ref(&section))
            .expect("the ledger section loads");
        node.peer.sim = snap;
        let at = node.peer.sim.world_hash(tick);
        node.peer.plain.insert(tick, at);
        let frames: Vec<LockstepFrame<u8>> = node.seat.frames_since(tick + 1).cloned().collect();
        for frame in &frames {
            if node
                .seat
                .world_ran_on(frame.tick)
                .expect("the ledger holds the tick")
            {
                node.peer.sim.fold(frame);
            }
            let plain = node.seat.record_replayed(frame.tick, &node.peer.sim);
            node.peer.plain.insert(frame.tick, plain);
            node.peer.snap(frame.tick);
        }
        node.seat.resynced(tick, at);
        self.repaired.push((target, tick));
    }

    fn step_ms(&mut self) {
        let now = self.now;
        let script = self.script.clone();
        let input = |seat: SeatId, capture: u64| script.get(&(seat.0, capture)).copied().unwrap_or(0);
        let mut transfers = Vec::new();
        for (id, node) in &mut self.nodes {
            for (lane, bytes) in node.down.due(now) {
                if let Err(e) = node.seat.receive(lane, &bytes, now) {
                    self.refused.push(e.code());
                }
            }
            if node.seat.removed() {
                continue;
            }
            while let Some(event) = node.seat.poll_event() {
                if let SeatEvent::StateReady { .. } = event
                    && let Some((tick, bytes)) = node.seat.take_state()
                {
                    node.peer.sim = Sim::decode(&bytes);
                    node.seat.record_replayed(tick, &node.peer.sim);
                    node.peer.plain.insert(tick, node.peer.sim.world_hash(tick));
                }
                if let SeatEvent::SelfCheck { tick, .. } = event {
                    let hash = node.peer.plain.get(&tick).copied().unwrap_or(0);
                    node.seat.revote(tick, hash);
                }
                if let SeatEvent::Resync { tick, source } = event
                    && self.repair
                {
                    transfers.push((*id, tick, source));
                }
                node.seat_events.push(event);
            }
            if now == 0 && node.joined {
                node.seat.submit_input(&input(*id, 0)).expect("first input");
            }
            while let Some(frame) = node.seat.next_frame() {
                let ran = node.seat.world_ran();
                let digest = node.seat.pause_ledger().map(PauseLedger::digest);
                node.peer.step(&frame, ran, digest);
                let plain = node.seat.record_state(frame.tick, &node.peer.sim);
                node.peer.plain.insert(frame.tick, plain);
                let _ = node.seat.submit_input(&input(*id, frame.tick + 1));
            }
            node.peer.pause_events.extend(node.seat.drain_pause_events());
            if now % 16 == u64::from(id.0) % 16 {
                for out in node.seat.outgoing(now) {
                    node.up.send(now, out);
                }
            }
        }
        for (target, tick, source) in transfers {
            self.transfer(target, tick, source);
        }
        for (id, node) in &mut self.nodes {
            for (lane, bytes) in node.up.due(now) {
                match self.host.receive(*id, lane, &bytes, now) {
                    Ok(()) | Err(LockstepError::UnknownSeat(_)) => {}
                    Err(e) => self.refused.push(e.code()),
                }
            }
        }
        if now == 0 {
            self.host.local_input(&input(LOCAL, 0), now).expect("host input");
        }
        while let Some(frame) = self.host.poll_frame(now) {
            let ran = self.host.world_ran();
            let digest = self.host.pause_ledger().map(PauseLedger::digest);
            self.host_peer.step(&frame, ran, digest);
            let plain = self.host.record_state(frame.tick, &self.host_peer.sim);
            self.host_peer.plain.insert(frame.tick, plain);
            self.host_phase
                .push((frame.tick, phase_name(self.host.pause_ledger())));
            self.host
                .local_input(&input(LOCAL, frame.tick + 1), now)
                .expect("host input");
        }
        self.host_peer.pause_events.extend(self.host.drain_pause_events());
        while let Some(event) = self.host.poll_event() {
            if let HostEvent::SelfCheck { tick, .. } = &event {
                let hash = self.host_peer.plain.get(tick).copied().unwrap_or(0);
                self.host.revote(*tick, hash);
            }
            self.host_events.push(event);
        }
        if now.is_multiple_of(16) {
            for (seat, out) in self.host.outgoing(now) {
                if let Some(node) = self.nodes.get_mut(&seat) {
                    node.down.send(now, out);
                }
            }
        }
        self.now += 1;
    }

    /// Runs until the host has built `ticks` frames.
    fn run_ticks(&mut self, ticks: u64) {
        while self.host.tick() < ticks {
            self.step_ms();
            assert!(
                self.now < ticks * 60 + 20_000,
                "the match stalled at tick {}",
                self.host.tick()
            );
        }
    }

    /// Lets the last frames and votes land.
    fn settle(&mut self) {
        for _ in 0..600 {
            self.step_ms();
        }
    }

    fn verdicts(&self) -> Vec<&DesyncVerdict> {
        self.host_events
            .iter()
            .filter_map(|e| match e {
                HostEvent::Desync(v) => Some(v),
                _ => None,
            })
            .collect()
    }

    fn reports(&self) -> Vec<&DesyncReport> {
        self.host_events
            .iter()
            .filter_map(|e| match e {
                HostEvent::DesyncProbed(r) => Some(r),
                _ => None,
            })
            .collect()
    }

    fn peers(&self) -> impl Iterator<Item = (u16, &Peer)> {
        std::iter::once((LOCAL.0, &self.host_peer)).chain(self.nodes.iter().map(|(id, n)| (id.0, &n.peer)))
    }

    /// The host's tick where its ledger first showed `phase` at or after `from`.
    fn host_phase_at(&self, phase: &str, from: u64) -> Option<u64> {
        self.host_phase
            .iter()
            .find(|(t, p)| *t >= from && *p == phase)
            .map(|(t, _)| *t)
    }

    /// Every peer stepped the same ticks with the same world flag, hash and ledger digest.
    fn assert_agreement(&self) {
        let host: BTreeMap<u64, Stepped> = self.host_peer.log.iter().map(|s| (s.tick, *s)).collect();
        for (id, peer) in self.peers() {
            for s in &peer.log {
                if let Some(h) = host.get(&s.tick) {
                    assert_eq!(s, h, "seat {id} differs from the host on tick {}", s.tick);
                }
            }
        }
    }
}

fn resume_ticks(policy: &PausePolicy) -> u64 {
    policy.resolve(config().tick_rate_hz).countdown.resume_ticks
}

/// Acceptance (spec 124 § 8.1): 8 seats on good and bad wifi. A host pause stamped on frame S
/// freezes every world on S; the world hash does not move while paused; a resume on R with
/// C = 180 restarts every seat on R + 180; the hash after each world step equals a never-paused
/// reference's.
#[test]
fn lockstep_pause_on_one_step() {
    let policy = PausePolicy::network_default();
    assert_eq!(resume_ticks(&policy), 180, "C = 180 at 60 Hz");
    for (wifi, seed) in [(Wifi::Good, 0x5eed_0001u64), (Wifi::Bad, 0x5eed_0002)] {
        let mut rig = Rig::new(8, wifi, Some(policy.clone()), seed, false);
        // Past the policy's `min_running_s` (5 s, 300 ticks) since the start.
        rig.run_ticks(400);
        rig.host
            .pause_ctl(PauseCtl::Pause { name: "host".into() })
            .expect("the host may pause");
        rig.run_ticks(500);
        rig.host.pause_ctl(PauseCtl::Resume).expect("the host may resume");
        rig.run_ticks(1_000);
        rig.settle();
        let s = rig.host_peer.first_frozen_after(0).expect("the world froze");
        assert!((400..=410).contains(&s), "{wifi:?}: the pause landed on {s}");
        let r = rig.host_phase_at("countdown", s).expect("the resume was stamped");
        let restart = rig.host_peer.first_ran_after(s).expect("the world restarted");
        assert_eq!(
            restart,
            r + 180,
            "{wifi:?}: a resume on {r} with C = 180 restarts on R + C"
        );
        let frozen_hash = rig.host_peer.plain[&(s - 1)];
        for (id, peer) in rig.peers() {
            assert_eq!(
                peer.first_frozen_after(0),
                Some(s),
                "{wifi:?}: seat {id} froze on S"
            );
            assert_eq!(
                peer.first_ran_after(s),
                Some(restart),
                "{wifi:?}: seat {id} restarted on R + C"
            );
            for t in s..restart {
                if let Some(h) = peer.plain.get(&t) {
                    assert_eq!(*h, frozen_hash, "{wifi:?}: seat {id} moved while paused at {t}");
                }
            }
            assert!(
                peer.log.iter().filter(|x| x.tick > restart).count() > 200,
                "{wifi:?}: seat {id} kept stepping"
            );
        }
        rig.assert_agreement();
        assert!(rig.verdicts().is_empty(), "{wifi:?}: {:?}", rig.verdicts());
        // The never-paused reference: the hash after each world step is the same.
        let mut reference = Rig::new(8, wifi, Some(policy.clone()), seed, false);
        reference.run_ticks(1_200);
        reference.settle();
        for (id, peer) in rig.peers() {
            let want = &reference.host_peer.sim.by_step;
            let got = &peer.sim.by_step;
            let n = got.len().min(want.len());
            assert!(n > 600, "{wifi:?}: seat {id} stepped {n} world steps");
            assert_eq!(got[..n], want[..n], "{wifi:?}: seat {id} per-step hashes");
        }
    }
}

/// Acceptance (spec 124 § 8.3): a corrupted ledger on one seat is caught at the next vote, and the
/// probe names `pause_ledger`.
#[test]
fn lockstep_ledger_divergence_is_a_desync() {
    let mut rig = Rig::new(4, Wifi::Good, Some(PausePolicy::network_default()), 0xd1, false);
    rig.run_ticks(130);
    let corrupted_at = rig.nodes[&SeatId(2)].seat.tick();
    rig.nodes
        .get_mut(&SeatId(2))
        .expect("seat 2")
        .seat
        .corrupt_pause_ledger();
    rig.run_ticks(400);
    rig.settle();
    let verdict = rig
        .verdicts()
        .into_iter()
        .find(|v| v.diverged.contains(&Voter::Seat(SeatId(2))))
        .expect("the vote caught the ledger");
    let every = u64::from(config().hash_every);
    assert!(
        verdict.tick >= corrupted_at && verdict.tick <= corrupted_at + 2 * every,
        "caught at the next vote: {} (corrupted near {corrupted_at})",
        verdict.tick
    );
    let report = rig
        .reports()
        .into_iter()
        .find(|r| r.voter == Voter::Seat(SeatId(2)))
        .expect("the probe ran");
    assert_eq!(report.subsystem.as_deref(), Some("pause_ledger"), "{report:?}");
    // The world itself agreed: only the ledger row differs.
    assert_eq!(report.subsystems, ["pause_ledger"]);
}

/// Acceptance (spec 124 § 8.3): the quorum repair's state transfer carries the pause ledger as an
/// engine section after the game's state. A seat whose ledger diverged takes the source's world
/// and ledger at the checkpoint, replays, votes with the majority again and stays in the match;
/// a pause afterwards freezes it on the host's step.
#[test]
fn lockstep_repair_carries_the_ledger() {
    let mut rig = Rig::new(4, Wifi::Good, Some(PausePolicy::network_default()), 0xd1, false);
    rig.repair = true;
    rig.run_ticks(130);
    let bad = SeatId(2);
    rig.nodes
        .get_mut(&bad)
        .expect("seat 2")
        .seat
        .corrupt_pause_ledger();
    rig.run_ticks(400);
    rig.host
        .pause_ctl(PauseCtl::Pause { name: "host".into() })
        .expect("the host may pause");
    rig.run_ticks(500);
    rig.host.pause_ctl(PauseCtl::Resume).expect("the host may resume");
    rig.run_ticks(900);
    rig.settle();
    let repaired = rig
        .repaired
        .iter()
        .filter(|(s, _)| *s == bad)
        .map(|(_, t)| *t)
        .max()
        .expect("the quorum repaired seat 2");
    let node = &rig.nodes[&bad];
    assert!(!node.seat.removed(), "seat 2 stayed in the match");
    assert!(
        !rig.host_events
            .iter()
            .any(|e| matches!(e, HostEvent::SeatRemoved { seat, .. } if *seat == bad)),
        "seat 2 was not removed"
    );
    // The digest folds the ledger's step, so it is compared on one tick: the seat's last.
    let last = node.peer.log.last().copied().expect("seat 2 stepped");
    let host_at = rig
        .host_peer
        .log
        .iter()
        .find(|x| x.tick == last.tick)
        .map(|x| x.digest);
    assert_eq!(
        Some(last.digest),
        host_at,
        "seat 2's ledger agrees with the host's on {} after the repair at {repaired}",
        last.tick
    );
    let late: Vec<_> = rig
        .verdicts()
        .into_iter()
        .filter(|v| v.diverged.contains(&Voter::Seat(bad)) && v.tick > repaired)
        .collect();
    assert!(
        late.is_empty(),
        "seat 2 diverged again after the repair at {repaired}: {late:?}"
    );
    // The pause after the repair lands on one step on every peer, seat 2 included.
    let s = rig.host_peer.first_frozen_after(400).expect("the world froze");
    for (id, peer) in rig.peers() {
        assert_eq!(peer.first_frozen_after(400), Some(s), "seat {id} froze on S");
    }
    let host: BTreeMap<u64, Stepped> = rig.host_peer.log.iter().map(|x| (x.tick, *x)).collect();
    let after: Vec<_> = rig.nodes[&bad].peer.log.iter().filter(|x| x.tick > 400).collect();
    assert!(after.len() > 300, "seat 2 kept stepping: {}", after.len());
    for x in after {
        if let Some(h) = host.get(&x.tick) {
            assert_eq!(
                x, h,
                "seat 2 agrees with the host on tick {} after the repair",
                x.tick
            );
        }
    }
}

/// Acceptance (spec 124 § 8.1, § 5.2): a seat without the right asks; the request reaches the
/// holders (the host) as the same event on every peer; the host's accept pauses every peer on
/// one agreed step, charged to the approver.
#[test]
fn lockstep_request_routing() {
    let mut rig = Rig::new(4, Wifi::Good, Some(PausePolicy::network_default()), 0xa5, false);
    // Past `min_running_s` (300 ticks).
    rig.run_ticks(360);
    rig.nodes
        .get_mut(&SeatId(3))
        .expect("seat 3")
        .seat
        .send_pause_ctl(PauseCtl::Pause { name: "three".into() })
        .expect("sent");
    // `run_ticks` runs to an absolute tick: 100 ticks for the request to land.
    rig.run_ticks(460);
    let mut id = None;
    for (seat, peer) in rig.peers() {
        let requested: Vec<_> = peer
            .pause_events
            .iter()
            .filter_map(|e| match e {
                PauseEvent::Requested {
                    id, from, recipients, ..
                } => Some((*id, *from, recipients.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(requested.len(), 1, "seat {seat}: {:?}", peer.pause_events);
        assert_eq!(requested[0].1, 3);
        assert_eq!(requested[0].2, vec![LOCAL.0], "routed to the holder");
        id = Some(requested[0].0);
    }
    let id = id.expect("request id");
    assert!(
        rig.host_peer.first_frozen_after(0).is_none(),
        "a request does not pause"
    );
    rig.host
        .pause_ctl(PauseCtl::Answer { id, accept: true })
        .expect("answered");
    rig.run_ticks(760);
    rig.settle();
    let s = rig.host_peer.first_frozen_after(0).expect("the accept paused");
    for (seat, peer) in rig.peers() {
        assert_eq!(
            peer.first_frozen_after(0),
            Some(s),
            "seat {seat}: one agreed step"
        );
        let paused: Vec<_> = peer
            .pause_events
            .iter()
            .filter_map(|e| match e {
                PauseEvent::Paused { charged, .. } => Some(*charged),
                _ => None,
            })
            .collect();
        assert_eq!(
            paused,
            vec![Some(LOCAL.0)],
            "seat {seat}: charged to the approver"
        );
    }
    rig.assert_agreement();
    assert!(rig.verdicts().is_empty());
}

/// Acceptance (spec 124 § 8.3): a seat joins while the match is paused; the ledger rides the
/// catch-up after the game's state, the joiner's first vote matches and it resumes with the rest.
#[test]
fn lockstep_join_while_paused() {
    let policy = PausePolicy::network_default();
    let mut rig = Rig::new(4, Wifi::Bad, Some(policy.clone()), 0x101, false);
    // Past `min_running_s` (300 ticks).
    rig.run_ticks(360);
    rig.host
        .pause_ctl(PauseCtl::Pause { name: "host".into() })
        .expect("paused");
    rig.run_ticks(510);
    let joiner = SeatId(7);
    let mut seat = LockstepSeat::catching_up(config(), joiner);
    seat.set_pause_policy(Some(&policy), roles());
    rig.nodes.insert(
        joiner,
        Node {
            seat,
            peer: Peer::default(),
            down: rig.wifi.link(7, 0x1007),
            up: rig.wifi.link(7, 0x2007),
            seat_events: Vec::new(),
            joined: false,
        },
    );
    let k = rig.host_peer.log.last().expect("stepped").tick;
    let state = rig.host_peer.sim.encode();
    rig.host
        .catch_up(joiner, k, &state, rig.now)
        .expect("the log holds every frame since the state");
    rig.run_ticks(810);
    rig.host.pause_ctl(PauseCtl::Resume).expect("resumed");
    rig.run_ticks(1_210);
    rig.settle();
    let node = &rig.nodes[&joiner];
    assert!(
        node.seat_events
            .iter()
            .any(|e| matches!(e, SeatEvent::StateReady { .. })),
        "the joiner took the state"
    );
    assert!(
        !rig.verdicts()
            .iter()
            .any(|v| v.diverged.contains(&Voter::Seat(joiner))),
        "the joiner's votes match: {:?}",
        rig.verdicts()
    );
    let first = node.peer.log.first().expect("the joiner stepped");
    assert!(!first.ran, "the joiner arrived paused");
    let restart = rig.host_peer.first_ran_after(k).expect("restarted");
    assert_eq!(
        node.peer.first_ran_after(k),
        Some(restart),
        "the joiner resumed with the rest"
    );
    let every = u64::from(config().hash_every);
    let first_vote = node
        .peer
        .log
        .iter()
        .map(|s| s.tick)
        .find(|t| t.is_multiple_of(every))
        .expect("a checkpoint");
    let host_digest = rig
        .host_peer
        .log
        .iter()
        .find(|s| s.tick == first_vote)
        .and_then(|s| s.digest);
    let joiner_digest = node
        .peer
        .log
        .iter()
        .find(|s| s.tick == first_vote)
        .and_then(|s| s.digest);
    assert_eq!(
        joiner_digest, host_digest,
        "the joiner's digest at its first vote"
    );
    rig.assert_agreement();
    assert!(!rig.refused.contains(&"pause_policy_mismatch"));
}

/// Acceptance (spec 124 § 8.4): `FlowInput::Pause` and `FlowInput::Resume` carried in a real
/// lockstep match. With a policy every peer's flow behaves as the ledger (frozen from the pause
/// step, running again C steps after the resume); without one, as before (frozen exactly between
/// the two inputs).
#[test]
fn match_flow_pause_over_frames() {
    let policy = PausePolicy::network_default();
    for with_policy in [true, false] {
        let mut rig = Rig::new(3, Wifi::Good, with_policy.then(|| policy.clone()), 0xf10, true);
        // Past `min_running_s` (300 ticks).
        rig.script.insert((LOCAL.0, 400), FLOW_PAUSE);
        rig.script.insert((LOCAL.0, 560), FLOW_RESUME);
        rig.run_ticks(1_000);
        rig.settle();
        let host: BTreeMap<u64, bool> = rig.host_peer.flow_ran.iter().copied().collect();
        let p = host
            .iter()
            .find(|(_, ran)| !**ran)
            .map(|(t, _)| *t)
            .unwrap_or_else(|| {
                panic!(
                    "the flow paused (policy {with_policy}); refused: {:?}; ran {} steps",
                    rig.host_peer.flow_refused,
                    host.len()
                )
            });
        let back = host
            .iter()
            .find(|(t, ran)| **t > p && **ran)
            .map(|(t, _)| *t)
            .expect("the flow resumed");
        let frozen = back - p;
        if with_policy {
            assert!(
                frozen >= 160 + 180,
                "frozen {frozen} steps: the resume countdown applies"
            );
        } else {
            assert!(
                (150..=170).contains(&frozen),
                "frozen {frozen} steps without a policy"
            );
        }
        for (id, peer) in rig.peers() {
            let theirs: BTreeMap<u64, bool> = peer.flow_ran.iter().copied().collect();
            for (t, ran) in &theirs {
                assert_eq!(
                    host.get(t),
                    Some(ran),
                    "policy {with_policy}: seat {id} flow on {t}"
                );
            }
        }
        // The lockstep world itself never paused: the flow inputs are game inputs.
        assert!(rig.host_peer.first_frozen_after(0).is_none());
    }
}

/// One seat's pause input as the host reads it off the seat's stream.
fn seat_pause_bytes(seat: u16, sequence: u64) -> Vec<u8> {
    let issued = regia_rules::pause::IssuedCtl::seat(seat, sequence, PauseCtl::Vote { yes: true });
    let record = pause::encode_record(&pause::PauseRecord::Ctl(issued)).expect("a vote encodes");
    wire::encode_seat_stream(&wire::SeatStream::PauseCtl(record))
}

/// A listen host with `seats` remote seats and the network default policy, started at 0.
fn bare_host(seats: u16) -> LockstepHost<Game> {
    let mut host = LockstepHost::<Game>::new(config(), HostRole::Listen(LOCAL));
    host.set_pause_policy(Some(&PausePolicy::network_default()), roles());
    for id in 0..=seats {
        host.add_seat(SeatId(id));
    }
    host.start(0);
    host
}

/// Builds frames on `host` until `frames` more were built: `(frame index, seat, sequence)` of every
/// pause input stamped. `sent_after` runs after each frame with its index.
fn stamp_frames(
    host: &mut LockstepHost<Game>,
    now: &mut u64,
    frames: usize,
    mut sent_after: impl FnMut(&mut LockstepHost<Game>, usize, u64),
) -> Vec<(usize, u16, u64)> {
    let mut stamped = Vec::new();
    let mut built = 0;
    while built < frames {
        while built < frames
            && let Some(frame) = host.poll_frame(*now)
        {
            for record in &frame.control {
                if let Ok(pause::PauseRecord::Ctl(issued)) = pause::decode_record(record) {
                    stamped.push((built, issued.seat.unwrap_or(u16::MAX), issued.sequence));
                }
            }
            let _ = host.local_input(&0, *now);
            sent_after(host, built, *now);
            built += 1;
        }
        *now += 1;
        assert!(*now < 60_000, "the host stopped building frames");
    }
    stamped
}

/// ADR-11892: the host shares a frame's pause slots
/// round-robin across frames, not only within one. Twenty seats queue two inputs each before a
/// frame is built (40 inputs, 16 slots a frame): every seat's first input is stamped before any
/// seat's second, so the seats past the sixteenth are not left behind the low seat ids.
#[test]
fn pause_frame_slots_rotate_across_frames() {
    let seats = 20u16;
    let mut host = bare_host(seats);
    for id in 1..=seats {
        for sequence in 1..=2 {
            host.receive(SeatId(id), Lane::Stream, &seat_pause_bytes(id, sequence), 0)
                .expect("the host reads the input");
        }
    }
    let mut now = 0;
    let stamped = stamp_frames(&mut host, &mut now, 6, |_, _, _| {});
    assert_eq!(stamped.len(), 40, "every input was stamped: {stamped:?}");
    let last_first = stamped
        .iter()
        .filter(|(_, _, seq)| *seq == 1)
        .map(|(frame, _, _)| *frame)
        .max();
    let first_second = stamped
        .iter()
        .filter(|(_, _, seq)| *seq == 2)
        .map(|(frame, _, _)| *frame)
        .min();
    assert!(
        last_first <= first_second,
        "a seat's first input waited behind other seats' second ones (last first input in frame \
         {last_first:?}, first second input in frame {first_second:?}): {stamped:?}"
    );
}

/// ADR-11892: an input the ledger's token bucket
/// (spec 124 § 13) would refuse is refused at the host before it is queued, so it never holds a
/// frame slot. A seat spends its burst of 8, then sends 8 more on the same tick: none of the
/// second burst reaches a frame and the ledger counts no rate drop.
#[test]
fn pause_rate_refusals_hold_no_frame_slot() {
    let mut host = bare_host(2);
    let seat = 1u16;
    for sequence in 1..=8 {
        host.receive(SeatId(seat), Lane::Stream, &seat_pause_bytes(seat, sequence), 0)
            .expect("the host reads the input");
    }
    let mut now = 0;
    let mut second_sent = false;
    let stamped = stamp_frames(&mut host, &mut now, 8, |host, _, at| {
        // Right after the frame that spent the burst: the bucket is empty.
        let spent = host
            .pause_ledger()
            .and_then(|l| l.rate.iter().find(|b| b.seat == Some(seat)))
            .is_some_and(|b| b.tokens == 0);
        if spent && !second_sent {
            second_sent = true;
            for sequence in 9..=16 {
                host.receive(SeatId(seat), Lane::Stream, &seat_pause_bytes(seat, sequence), at)
                    .expect("the host reads the input");
            }
        }
    });
    assert!(second_sent, "the first burst was stamped: {stamped:?}");
    let second: Vec<_> = stamped.iter().filter(|(_, _, seq)| *seq > 8).collect();
    let dropped = host
        .pause_ledger()
        .and_then(|l| l.rate.iter().find(|b| b.seat == Some(seat)))
        .map_or(0, |b| b.dropped);
    let rate_events: Vec<_> = host
        .drain_pause_events()
        .into_iter()
        .filter(|e| {
            matches!(
                e,
                PauseEvent::Refused {
                    code: "pause_rate_limited",
                    ..
                }
            )
        })
        .collect();
    assert_eq!(
        (dropped, rate_events.len()),
        (0, 0),
        "a rate-refused input held a frame slot: {second:?}"
    );
    assert!(
        second.len() <= 1,
        "at most the one token refilled since the burst: {second:?}"
    );
}

/// ADR-11892: a repaired divergent ledger tells the
/// game the phase it now holds. Seat 2's ledger refuses the host's pause (its policy was turned
/// off under it), so its game never saw `Paused`; the quorum repair replaces the ledger while the
/// match stays paused, and seat 2's game then receives the host's `Paused`.
#[test]
fn lockstep_repair_restates_the_pause_phase() {
    let mut rig = Rig::new(4, Wifi::Good, Some(PausePolicy::network_default()), 0xd2, false);
    rig.repair = true;
    rig.run_ticks(130);
    let bad = SeatId(2);
    if let Some(ledger) = rig.nodes.get_mut(&bad).expect("seat 2").seat.pause_ledger_mut() {
        ledger.policy.enabled = false;
    }
    rig.run_ticks(400);
    rig.host
        .pause_ctl(PauseCtl::Pause { name: "host".into() })
        .expect("the host may pause");
    rig.run_ticks(700);
    rig.settle();
    let s = rig.host_peer.first_frozen_after(400).expect("the world froze");
    let repaired = rig
        .repaired
        .iter()
        .filter(|(seat, _)| *seat == bad)
        .map(|(_, t)| *t)
        .max()
        .expect("the quorum repaired seat 2");
    let host_pause = rig
        .host_peer
        .pause_events
        .iter()
        .find_map(|e| match e {
            PauseEvent::Paused { id, .. } => Some(*id),
            _ => None,
        })
        .expect("the host paused");
    assert_eq!(
        rig.host.pause_ledger().map(|l| phase_name(Some(l))),
        Some("paused"),
        "the match stays paused"
    );
    let node = &rig.nodes[&bad];
    assert_eq!(
        phase_name(node.seat.pause_ledger()),
        "paused",
        "the repair (at {repaired}) gave seat 2 the paused ledger"
    );
    let told = node
        .peer
        .pause_events
        .iter()
        .any(|e| matches!(e, PauseEvent::Paused { id, .. } if *id == host_pause));
    assert!(
        told,
        "seat 2's game was told of the pause on {s} after the repair at {repaired}: {:?}",
        node.peer.pause_events
    );
}

/// An input only a host may issue is refused before it reaches a frame: from a seat it is outside
/// the rate limit, and it would take the frame slots of the other seats' inputs.
#[test]
fn a_seats_host_only_inputs_reach_no_frame() {
    let mut host = bare_host(2);
    let mut now = 0;
    let stamped = stamp_frames(&mut host, &mut now, 10, |host, frame, now| {
        for k in 0..4 {
            let sequence = frame as u64 * 4 + k + 1;
            let issued = regia_rules::pause::IssuedCtl::seat(1, sequence, PauseCtl::SetAdmins(vec![1; 32]));
            let record = pause::encode_record(&pause::PauseRecord::Ctl(issued)).expect("encodes");
            let bytes = wire::encode_seat_stream(&wire::SeatStream::PauseCtl(record));
            host.receive(SeatId(1), Lane::Stream, &bytes, now)
                .expect("the host reads the input");
        }
    });
    assert_eq!(stamped, vec![], "nothing of it is in a frame");
    let refused = host
        .outgoing(now)
        .into_iter()
        .filter(|(to, out)| *to == SeatId(1) && out.lane == Lane::Stream)
        .filter(|(_, out)| {
            let Ok(wire::SeatStream::PauseCtl(record)) = wire::decode_seat_stream(&out.bytes) else {
                return false;
            };
            matches!(
                pause::decode_record(&record),
                Ok(pause::PauseRecord::Refusal {
                    code: "pause_no_right",
                    ..
                })
            )
        })
        .count();
    assert_eq!(refused, 40, "each is answered");
}

/// The ledgers kept at the frame log's base and at the migration cache's base raise no events
/// themselves, so they hold none however long the match runs.
#[test]
fn the_ledgers_behind_the_frame_log_hold_no_events() {
    let mut rig = Rig::new(2, Wifi::Good, Some(PausePolicy::network_default()), 77, false);
    rig.run_ticks(400);
    rig.host
        .pause_ctl(PauseCtl::Pause { name: "host".into() })
        .expect("the host may pause");
    rig.run_ticks(500);
    rig.host.pause_ctl(PauseCtl::Resume).expect("the host may resume");
    // Both inputs' frames have left the log and the seats' caches.
    rig.run_ticks(600 + rig.host.config().frame_log_ticks as u64);
    rig.settle();
    assert!(
        !rig.host_peer.pause_events.is_empty(),
        "the live ledger raised them"
    );
    assert_eq!(rig.host.pause_base_events(), 0, "the host's base");
    for (seat, node) in &rig.nodes {
        let held = node
            .seat
            .pause_cache_clone()
            .map_or(0, |mut p| p.drain_events().len());
        assert_eq!(held, 0, "seat {}'s cache base", seat.0);
    }
}
