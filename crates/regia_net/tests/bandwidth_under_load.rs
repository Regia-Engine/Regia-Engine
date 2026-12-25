// SPDX-License-Identifier: MPL-2.0
//! Per-client bandwidth under load (spec 72 § 7, spec 120 § 8): 400 moving units replicated
//! through the relevance pipeline to many clients on the acknowledged state channel, each client
//! behind its own link (clean, relayed, lossy, long round trip, or a 1 Mbit/s bottleneck). Every
//! frame the server sends is counted on its way out; ages come from the server's per-connection
//! send state. Assertions use those counts, never a clock; the server's send time is printed only.
//!
//! A bottleneck link is modelled as a byte queue drained at the link rate with a 64 KiB buffer
//! (the transport's per-class unreliable cap): unreliable frames that do not fit are dropped,
//! reliable ones wait. "Known" means the server's rate controller reports the link rate as the
//! connection's send allowance (what the session bridge does each pump), "unknown" means it does
//! not (the controller has not found the rate yet).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use glam::{Quat, Vec3};
use regia_ecs::prelude::*;
use regia_net::replication::{
    ClientReplication, MAX_STATE_PACKET_LOG, ServerReplication, register_replicated,
};
use regia_net::runtime::Datagram;
use regia_net::testing::{FrameFate, LoopbackHub, SplitMix64};
use regia_net::*;
use regia_scene::transform::Transform;

/// Fixed steps per second (the default tick rate).
const HZ: u64 = 60;
/// Ticks between sends (the default send rate, 30 Hz).
const SEND_EVERY: u32 = 2;
/// The project's per-client rate in bytes per second (the default).
const CLIENT_RATE: u32 = 262_144;
/// A per-client rate well under what the army asks for (about a third of it).
const TIGHT_RATE: u32 = 32_768;
/// A 1 Mbit/s link in bytes per second.
const SLOW_RATE: u32 = 125_000;
/// The bottleneck's buffer: the transport's per-class unreliable queue cap.
const SLOW_BUFFER: f64 = 65_536.0;
/// The units.
const UNITS: usize = 400;
/// Half the field's side in metres.
const HALF: f32 = 200.0;
/// The units' relevance radius in metres.
const RADIUS: f32 = 250.0;

#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Hp {
    hp: u32,
}

#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Order {
    target: u32,
    stance: u8,
}

/// A client's link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Link {
    /// Clean and direct.
    Good,
    /// Through a relay: two more ticks each way.
    Relay,
    /// 3 % of unreliable frames lost each way.
    Loss3,
    /// About 250 ms round trip: seven more ticks each way.
    Rtt250,
    /// A 1 Mbit/s bottleneck downstream; `known`: the server's send allowance says so.
    Slow { known: bool },
}

impl Link {
    fn name(self) -> &'static str {
        match self {
            Link::Good => "good",
            Link::Relay => "relay",
            Link::Loss3 => "loss3",
            Link::Rtt250 => "rtt250",
            Link::Slow { known: true } => "1mbit",
            Link::Slow { known: false } => "1mbit?",
        }
    }

    /// The rate the server holds this client to under a project rate of `client_rate`.
    fn rate(self, client_rate: u32) -> u32 {
        match self {
            Link::Slow { known: true } => SLOW_RATE.min(client_rate),
            _ => client_rate,
        }
    }
}

/// Ages in ticks, by band, as a histogram (the last bucket holds everything beyond it).
#[derive(Clone)]
struct AgeHist {
    bands: [Vec<u64>; 3],
}

const AGE_BUCKETS: usize = 512;

impl AgeHist {
    fn new() -> Self {
        Self {
            bands: [vec![0; AGE_BUCKETS], vec![0; AGE_BUCKETS], vec![0; AGE_BUCKETS]],
        }
    }

    fn add(&mut self, band: usize, age: u32) {
        let i = (age as usize).min(AGE_BUCKETS - 1);
        self.bands[band][i] += 1;
    }

    /// The `q` quantile of a band in ticks (`None` when the band is empty).
    fn quantile(&self, band: usize, q: f64) -> Option<u32> {
        let h = &self.bands[band];
        let n: u64 = h.iter().sum();
        if n == 0 {
            return None;
        }
        let want = ((n as f64) * q).ceil().max(1.0) as u64;
        let mut seen = 0;
        for (age, c) in h.iter().enumerate() {
            seen += c;
            if seen >= want {
                return Some(age as u32);
            }
        }
        Some(AGE_BUCKETS as u32 - 1)
    }

    fn max(&self, band: usize) -> Option<u32> {
        self.bands[band].iter().rposition(|c| *c > 0).map(|i| i as u32)
    }
}

/// What one client saw.
#[derive(Clone)]
struct ClientStats {
    link: Link,
    /// Bytes the server sent it, per second.
    sent_per_s: Vec<u64>,
    /// Bytes its budget charged, per second: each record's encoded bytes plus the per-record
    /// framing estimate, summed over send ticks.
    charged_per_s: Vec<u64>,
    /// Bytes it sent in the worst single step.
    max_step_bytes: u64,
    /// The bottleneck's queue in bytes, worst per second.
    queue_per_s: Vec<u64>,
    /// Unreliable frames the bottleneck dropped.
    link_dropped: u64,
    ages: AgeHist,
    /// Ticks between the server's tick and the newest state frame the client holds for each
    /// held entity, by the server's band: staleness as the client sees it (transit included).
    client_ages: AgeHist,
    /// The most sent frames the server remembered for this connection (its unacknowledged log).
    log_max: usize,
    /// Deltas deferred by the budget, summed over send ticks.
    deferred: u64,
    /// The most deltas deferred at one send tick.
    deferred_max: u32,
    /// The most spawn records waiting at one send tick.
    spawns_pending_max: u32,
    /// The most starved entities at one send tick.
    starved_max: u32,
    /// The lowest carried budget (debt) seen.
    carry_min: f64,
    /// Held entities at the end.
    held: u32,
}

impl ClientStats {
    fn new(link: Link, seconds: usize) -> Self {
        Self {
            link,
            sent_per_s: vec![0; seconds + 1],
            charged_per_s: vec![0; seconds + 1],
            max_step_bytes: 0,
            queue_per_s: vec![0; seconds + 1],
            link_dropped: 0,
            ages: AgeHist::new(),
            client_ages: AgeHist::new(),
            log_max: 0,
            deferred: 0,
            deferred_max: 0,
            spawns_pending_max: 0,
            starved_max: 0,
            carry_min: 0.0,
            held: 0,
        }
    }

    /// The `q` quantile of the bytes sent per second from `from` on.
    fn rate_quantile(&self, from: usize, q: f64) -> u64 {
        per_second_quantile(&self.sent_per_s, from, q)
    }

    /// The `q` quantile of the bytes charged per second from `from` on.
    fn charged_quantile(&self, from: usize, q: f64) -> u64 {
        per_second_quantile(&self.charged_per_s, from, q)
    }
}

/// The `q` quantile of whole seconds `from..` of a per-second series (the last, partial second
/// left out).
fn per_second_quantile(series: &[u64], from: usize, q: f64) -> u64 {
    let mut v: Vec<u64> = series[from..series.len() - 1].to_vec();
    v.sort_unstable();
    if v.is_empty() {
        return 0;
    }
    let i = (((v.len() as f64) * q).ceil() as usize).clamp(1, v.len()) - 1;
    v[i]
}

/// The link model shared by the hub's filters.
struct Model {
    links: Vec<Link>,
    rng: SplitMix64,
    stats: Vec<ClientStats>,
    /// Per client: the step at which the bottleneck is free again (fractional).
    busy_until: Vec<f64>,
    step_bytes: Vec<u64>,
    /// Set before each hub step; taken by the first server frame (the server's tick time).
    step_start: Option<std::time::Instant>,
    server_us: Vec<f64>,
}

impl Model {
    fn index(peer: PeerId) -> usize {
        peer.0 as usize - 1
    }

    fn down(&mut self, d: &Datagram, step: u64) -> FrameFate {
        if let Some(t) = self.step_start.take() {
            self.server_us.push(t.elapsed().as_secs_f64() * 1e6);
        }
        let i = Self::index(d.peer);
        let len = d.bytes.len() as u64;
        let second = (step / HZ) as usize;
        let s = &mut self.stats[i];
        if let Some(b) = s.sent_per_s.get_mut(second) {
            *b += len;
        }
        self.step_bytes[i] += len;
        match self.links[i] {
            Link::Good => FrameFate::Deliver,
            Link::Relay => FrameFate::Delay(2),
            Link::Rtt250 => FrameFate::Delay(7),
            Link::Loss3 => {
                if !d.channel.is_reliable() && self.rng.next_f64() < 0.03 {
                    FrameFate::Drop
                } else {
                    FrameFate::Deliver
                }
            }
            Link::Slow { .. } => {
                let per_step = f64::from(SLOW_RATE) / HZ as f64;
                let now = step as f64;
                let start = self.busy_until[i].max(now);
                let queued = (start - now) * per_step;
                if queued + len as f64 > SLOW_BUFFER && !d.channel.is_reliable() {
                    s.link_dropped += 1;
                    return FrameFate::Drop;
                }
                let done = start + len as f64 / per_step;
                self.busy_until[i] = done;
                let queue = ((done - now) * per_step) as u64;
                if let Some(q) = s.queue_per_s.get_mut(second) {
                    *q = (*q).max(queue);
                }
                FrameFate::Delay((done - now).floor() as u64)
            }
        }
    }

    fn up(&mut self, d: &Datagram) -> FrameFate {
        match self.links[Self::index(d.peer)] {
            Link::Relay => FrameFate::Delay(2),
            Link::Rtt250 => FrameFate::Delay(7),
            Link::Loss3 if !d.channel.is_reliable() && self.rng.next_f64() < 0.03 => FrameFate::Drop,
            _ => FrameFate::Deliver,
        }
    }
}

fn setup(world: &mut World) {
    register_replicated::<Hp>(world, ReplicateOptions::default());
    register_replicated::<Order>(world, ReplicateOptions::default());
    {
        let mut settings = world.resource_mut::<NetSettings>();
        settings.replication.state_channel = StateChannel::Unreliable;
        settings.replication.send_every_ticks = SEND_EVERY;
        settings.replication.client_rate_bytes = CLIENT_RATE;
        settings.replication.grid_cell_m = 32.0;
    }
    if *world.resource::<NetMode>() != NetMode::Client {
        regia_net::runtime::ensure_resources(world);
        install_net_interest(world);
        let mut profiles = world.resource_mut::<NetProfiles>();
        profiles
            .insert(
                "unit",
                NetProfile {
                    relevance: RelevanceShape::Spatial {
                        radius: RADIUS,
                        hysteresis: 0.1,
                    },
                    ..NetProfile::default()
                },
            )
            .unwrap_or_else(|e| panic!("unit profile: {e}"));
        profiles.set_default("unit");
    }
}

/// A scenario: the clients' links, how long, the seed of the field, and the project's rates.
struct Scenario {
    links: Vec<Link>,
    seconds: usize,
    seed: u64,
    /// The per-client rate in bytes per second (`client_rate_bytes`).
    rate: u32,
    /// Ticks between sends (`send_every_ticks`).
    send_every: u32,
    /// The server's total cap in bytes per second (`server_rate_bytes`, 0 = none).
    server_rate: u32,
}

impl Scenario {
    /// `links` for `seconds` at the default rates.
    fn new(links: Vec<Link>, seconds: usize, seed: u64) -> Self {
        Self {
            links,
            seconds,
            seed,
            rate: CLIENT_RATE,
            send_every: SEND_EVERY,
            server_rate: 0,
        }
    }
}

/// Applies a scenario's rates to a world's settings.
fn set_rates(world: &mut World, sc: &Scenario) {
    let mut settings = world.resource_mut::<NetSettings>();
    settings.replication.client_rate_bytes = sc.rate;
    settings.replication.send_every_ticks = sc.send_every;
    settings.replication.server_rate_bytes = sc.server_rate;
}

/// What a run measured.
struct RunResult {
    /// The project's per-client rate of the run.
    rate: u32,
    clients: Vec<ClientStats>,
    server_us: Vec<f64>,
    copies_visited: u64,
    priority_slots: u64,
}

fn run(sc: &Scenario) -> RunResult {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, sc.seed, setup);
    set_rates(&mut hub.server.world, sc);
    let model = Arc::new(Mutex::new(Model {
        links: sc.links.clone(),
        rng: SplitMix64::new(sc.seed ^ 0x9e37_79b9),
        stats: sc
            .links
            .iter()
            .map(|l| ClientStats::new(*l, sc.seconds))
            .collect(),
        busy_until: vec![0.0; sc.links.len()],
        step_bytes: vec![0; sc.links.len()],
        step_start: None,
        server_us: Vec::new(),
    }));
    let m = Arc::clone(&model);
    hub.down_filter = Some(Box::new(move |d, step| {
        m.lock().map_or(FrameFate::Deliver, |mut m| m.down(d, step))
    }));
    let m = Arc::clone(&model);
    hub.up_filter = Some(Box::new(move |d, _| {
        m.lock().map_or(FrameFate::Deliver, |mut m| m.up(d))
    }));
    let mut rng = SplitMix64::new(sc.seed);
    let mut r = move |lo: f32, hi: f32| lo + (hi - lo) * rng.next_f64() as f32;
    // The units: an army spread over the field, each with a heading it keeps for a while.
    let mut units: Vec<(Entity, Vec3)> = (0..UNITS)
        .map(|i| {
            let p = Vec3::new(r(-HALF, HALF), 0.0, r(-HALF, HALF));
            let e = hub
                .server
                .world
                .spawn((
                    Replicated::default(),
                    Transform::from_translation(p),
                    Hp { hp: 100 },
                    Order {
                        target: i as u32,
                        stance: 0,
                    },
                ))
                .id();
            let a = r(0.0, std::f32::consts::TAU);
            (e, Vec3::new(a.cos(), 0.0, a.sin()) * r(1.0, 4.0))
        })
        .collect();
    for (i, link) in sc.links.iter().enumerate() {
        let c = hub.add_client();
        let peer = hub.clients[c].peer;
        assert_eq!(c, i);
        set_rates(&mut hub.clients[c].world, sc);
        let at = Vec3::new(r(-HALF, HALF) * 0.8, 0.0, r(-HALF, HALF) * 0.8);
        let yaw = r(0.0, std::f32::consts::TAU);
        hub.server.world.spawn((
            NetViewpoint {
                player: NetPlayerId { peer, local: 0 },
            },
            Transform {
                translation: at,
                rotation: Quat::from_rotation_y(yaw),
                ..Transform::default()
            },
        ));
        if let Link::Slow { known: true } = link {
            hub.server
                .world
                .resource_mut::<ServerReplication>()
                .set_send_allowance(peer, Some(SLOW_RATE));
        }
    }
    let dt = 1.0 / HZ as f32;
    let steps = sc.seconds as u64 * HZ;
    // Per client: the tick each held entity was first seen held (the age of one never sent).
    let mut first_held: Vec<HashMap<NetId, u32>> = vec![HashMap::new(); sc.links.len()];
    let mut copies_visited = 0;
    let mut priority_slots = 0;
    for step in 0..steps {
        // Units walk, turn now and then, and take damage now and then.
        for (k, (e, v)) in units.iter_mut().enumerate() {
            if (step + k as u64).is_multiple_of(97) {
                let a = r(0.0, std::f32::consts::TAU);
                *v = Vec3::new(a.cos(), 0.0, a.sin()) * r(1.0, 4.0);
            }
            if let Some(mut t) = hub.server.world.get_mut::<Transform>(*e) {
                t.translation += *v * dt;
                if t.translation.x.abs() > HALF || t.translation.z.abs() > HALF {
                    *v = -*v;
                }
                t.rotation = Quat::from_rotation_y(v.z.atan2(v.x));
            }
            if (step + k as u64 * 7).is_multiple_of(41)
                && let Some(mut hp) = hub.server.world.get_mut::<Hp>(*e)
            {
                hp.hp = hp.hp.saturating_sub(1).max(1);
            }
            if (step + k as u64 * 13).is_multiple_of(180)
                && let Some(mut o) = hub.server.world.get_mut::<Order>(*e)
            {
                o.target = o.target.wrapping_mul(31).wrapping_add(7) % UNITS as u32;
                o.stance = (o.stance + 1) % 4;
            }
        }
        if let Ok(mut m) = model.lock() {
            m.step_start = Some(std::time::Instant::now());
            m.step_bytes.iter_mut().for_each(|b| *b = 0);
        }
        hub.step();
        let tick = hub.server_tick().0;
        let interest = hub.server.world.resource::<NetInterest>();
        let rep = hub.server.world.resource::<ServerReplication>();
        copies_visited += rep.copies_visited();
        priority_slots += rep.priority_slots();
        let Ok(mut m) = model.lock() else {
            continue;
        };
        m.step_start = None;
        for (i, fh) in first_held.iter_mut().enumerate() {
            let peer = PeerId(i as u32 + 1);
            let step_bytes = m.step_bytes[i];
            let s = &mut m.stats[i];
            s.max_step_bytes = s.max_step_bytes.max(step_bytes);
            let Some(pi) = interest.peers.get(&peer) else {
                continue;
            };
            // The server advances its tick at the end of the send, so this step sent when the
            // tick before it is a send tick; the counters hold that send's numbers.
            let sent_now = tick
                .checked_sub(1)
                .is_some_and(|t| t.is_multiple_of(sc.send_every));
            if sent_now {
                let c = pi.send.counters;
                if let Some(b) = s.charged_per_s.get_mut((step / HZ) as usize) {
                    *b += u64::from(c.budget_used);
                }
                s.deferred += u64::from(c.deferred);
                s.deferred_max = s.deferred_max.max(c.deferred);
                s.spawns_pending_max = s.spawns_pending_max.max(c.spawns_pending);
                s.starved_max = s.starved_max.max(c.starved);
                s.carry_min = s.carry_min.min(pi.send.carry);
            }
            s.held = pi.held_count() as u32;
            if let Some(link) = rep.state_link(peer) {
                s.log_max = s.log_max.max(link.log_frames());
            }
            // Ages after the spawn burst, every sixth step.
            if step < 3 * HZ || !step.is_multiple_of(6) {
                continue;
            }
            let client = hub.clients[i].world.get_resource::<ClientReplication>();
            for (id, es) in pi.entity_states() {
                if es.linger_left.is_some() {
                    continue;
                }
                let since = *fh.entry(id).or_insert(tick);
                let last = pi
                    .send_state(id)
                    .and_then(|ss| ss.last_sent)
                    .map_or(since, |t| t.0.max(since));
                let band = es.distance.map_or(2, |d| ((d / RADIUS * 3.0) as usize).min(2));
                s.ages.add(band, tick.saturating_sub(last));
                let carried = client
                    .and_then(|c| c.state.carried_tick(id))
                    .map_or(since, |t| t.0.max(since));
                s.client_ages.add(band, tick.saturating_sub(carried));
            }
        }
    }
    let m = model.lock().unwrap_or_else(|e| e.into_inner());
    RunResult {
        rate: sc.rate,
        clients: m.stats.clone(),
        server_us: m.server_us.clone(),
        copies_visited,
        priority_slots,
    }
}

fn quantile(v: &[f64], q: f64) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    if v.is_empty() {
        return 0.0;
    }
    let i = (((v.len() as f64) * q).ceil() as usize).clamp(1, v.len()) - 1;
    v[i]
}

fn opt(v: Option<u32>) -> String {
    v.map_or_else(|| "-".to_string(), |v| v.to_string())
}

/// Prints one run as a table: one row per client.
fn print(label: &str, r: &RunResult) {
    eprintln!("== {label}");
    eprintln!(
        "server: send-step us p50 {:.0} p95 {:.0}; copies visited {}, priority slots {}",
        quantile(&r.server_us, 0.5),
        quantile(&r.server_us, 0.95),
        r.copies_visited,
        r.priority_slots
    );
    eprintln!(
        "client link    rate     B/s p50  B/s p95  max/s   chg p50 step-max held | sent-age near p50/p95/max | mid | far | client-age near | mid | far | deferred/s dmax spq starv carry | log linkq-max drop"
    );
    for (i, c) in r.clients.iter().enumerate() {
        let secs = c.sent_per_s.len().saturating_sub(2).max(1) as u64;
        let max_s = c.sent_per_s[1..c.sent_per_s.len() - 1]
            .iter()
            .max()
            .copied()
            .unwrap_or(0);
        let band = |h: &AgeHist, b: usize| {
            format!(
                "{}/{}/{}",
                opt(h.quantile(b, 0.5)),
                opt(h.quantile(b, 0.95)),
                opt(h.max(b))
            )
        };
        eprintln!(
            "{i:>3} {:<7} {:>7} {:>8} {:>8} {:>8} {:>8} {:>6} {:>4} | {:>12} | {:>12} | {:>12} | {:>12} | {:>12} | {:>12} | {:>6} {:>4} {:>3} {:>4} {:>7.0} | {:>4} {:>7} {}",
            c.link.name(),
            c.link.rate(r.rate),
            c.rate_quantile(1, 0.5),
            c.rate_quantile(1, 0.95),
            max_s,
            c.charged_quantile(1, 0.5),
            c.max_step_bytes,
            c.held,
            band(&c.ages, 0),
            band(&c.ages, 1),
            band(&c.ages, 2),
            band(&c.client_ages, 0),
            band(&c.client_ages, 1),
            band(&c.client_ages, 2),
            c.deferred / secs,
            c.deferred_max,
            c.spawns_pending_max,
            c.starved_max,
            c.carry_min,
            c.log_max,
            c.queue_per_s.iter().max().copied().unwrap_or(0),
            c.link_dropped,
        );
    }
}

fn mixed(n: usize) -> Vec<Link> {
    let kinds = [
        Link::Good,
        Link::Relay,
        Link::Loss3,
        Link::Rtt250,
        Link::Slow { known: true },
        Link::Good,
        Link::Relay,
        Link::Slow { known: false },
    ];
    (0..n).map(|i| kinds[i % kinds.len()]).collect()
}

/// The measurement: 16 and 40 clients over mixed links at the default rate and at a tight one,
/// one slow client among good ones at 30 Hz and 60 Hz sends. Prints the tables; run with
/// `--ignored --nocapture`.
#[test]
#[ignore = "measurement: prints per-client tables"]
fn explore_bandwidth_under_load() {
    for rate in [CLIENT_RATE, TIGHT_RATE] {
        for n in [16usize, 40] {
            let r = run(&Scenario {
                rate,
                ..Scenario::new(mixed(n), 20, 7)
            });
            print(&format!("army{UNITS} x {n} clients, mixed links, {rate} B/s"), &r);
        }
    }
    for send_every in [SEND_EVERY, 1] {
        let hz = HZ / u64::from(send_every);
        let all_good = run(&Scenario {
            send_every,
            ..Scenario::new(vec![Link::Good; 16], 20, 7)
        });
        print(&format!("16 clients, all good, {hz} Hz sends"), &all_good);
        for known in [false, true] {
            let mut links = vec![Link::Good; 16];
            links[15] = Link::Slow { known };
            let one_slow = run(&Scenario {
                send_every,
                ..Scenario::new(links, 20, 7)
            });
            print(
                &format!(
                    "15 good + one 1 Mbit/s ({}), {hz} Hz sends",
                    if known { "known" } else { "unknown" }
                ),
                &one_slow,
            );
        }
    }
}

/// Bytes a client may receive in one second beyond its rate: one send tick's share of the rate
/// (unspent budget carries over at most one tick) plus the framing the budget does not charge
/// (state-frame headers and the tick section, a few bytes per frame).
fn burst_tolerance(rate: u32, send_every: u32) -> u64 {
    u64::from(rate) * u64::from(send_every) / HZ + FRAMING_SLACK
}

/// Framing per second the per-record budget does not see.
const FRAMING_SLACK: u64 = 2048;

/// Asserts the per-client budget of a run: every whole second carries at most the client's rate
/// plus the burst tolerance, every client is sent something, the server's frame log stays bounded.
fn assert_within_budget(r: &RunResult, send_every: u32) {
    for (i, c) in r.clients.iter().enumerate() {
        let rate = c.link.rate(r.rate);
        let cap = u64::from(rate) + burst_tolerance(rate, send_every);
        let whole = &c.sent_per_s[..c.sent_per_s.len() - 1];
        for (second, bytes) in whole.iter().enumerate() {
            assert!(
                *bytes <= cap,
                "client {i} ({}) second {second}: {bytes} B over {cap} B",
                c.link.name()
            );
        }
        assert!(
            c.rate_quantile(1, 0.5) > 0,
            "client {i} ({}) was sent nothing",
            c.link.name()
        );
        assert!(
            c.log_max <= MAX_STATE_PACKET_LOG,
            "client {i} ({}): {} frames in the server's log",
            c.link.name(),
            c.log_max
        );
    }
}

/// Per-client budget, at the default rate and at one that holds every client to about a third of
/// what the army asks for: on every link, every whole second carries at most the client's rate
/// plus the burst tolerance; the server's frame log stays bounded; the 1 Mbit/s client whose rate
/// the server knows fits its link (its bottleneck never drops a frame).
#[test]
fn every_client_stays_within_its_budget() {
    for rate in [CLIENT_RATE, TIGHT_RATE] {
        let r = run(&Scenario {
            rate,
            ..Scenario::new(mixed(8), 8, 3)
        });
        print(&format!("budget: army400 x 8 clients, {rate} B/s"), &r);
        assert_within_budget(&r, SEND_EVERY);
        for c in r.clients.iter().filter(|c| c.link == Link::Slow { known: true }) {
            assert_eq!(c.link_dropped, 0, "the known 1 Mbit/s link dropped frames");
            assert!(
                c.queue_per_s.iter().all(|q| (*q as f64) < SLOW_BUFFER),
                "the known 1 Mbit/s link's queue reached its buffer"
            );
        }
    }
}

/// Update age under a budget that cannot carry every change: the age (ticks since the server last
/// sent an entity to a client) stays under a stated bound in every band, and nearer bands are
/// fresher. The bounds per band, in ticks: `AGE_BOUND`.
#[test]
fn update_age_stays_bounded_per_band_under_a_tight_budget() {
    let r = run(&Scenario {
        rate: TIGHT_RATE,
        ..Scenario::new(mixed(8), 8, 3)
    });
    print("age: army400 x 8 clients, tight budget", &r);
    for (i, c) in r.clients.iter().enumerate() {
        assert!(c.deferred > 0, "client {i}: the tight budget deferred nothing");
        for (band, bound) in AGE_BOUND.iter().enumerate() {
            let max = c.ages.max(band).unwrap_or(0);
            assert!(
                max <= *bound,
                "client {i} ({}) band {band}: an entity waited {max} ticks, bound {bound}",
                c.link.name()
            );
        }
        let p95 = |b| c.ages.quantile(b, 0.95).unwrap_or(0);
        assert!(
            p95(0) <= p95(1) && p95(1) <= p95(2),
            "client {i} ({}): p95 ages near {} mid {} far {} are not ordered by distance",
            c.link.name(),
            p95(0),
            p95(1),
            p95(2)
        );
    }
}

/// The most ticks an entity may go unsent per band (near, mid, far) under `TIGHT_RATE`: about
/// twice the worst seen on these links (7, 15 and 61 ticks), the far band on the 250 ms link.
const AGE_BOUND: [u32; 3] = [AGE_NEAR, AGE_MID, AGE_FAR];
const AGE_NEAR: u32 = 16;
const AGE_MID: u32 = 32;
const AGE_FAR: u32 = 128;

/// Slow-client isolation: a client behind a 1 Mbit/s link, known to the server or not, does not
/// change what the other clients are sent. Same field, same viewpoints, sends at 60 Hz so the
/// army asks the slow link for more than it carries; the other clients' bytes in every second,
/// their worst step and their update ages per band must equal the all-good run's. Each connection
/// packs against its own budget, priorities and acknowledgments, so nothing may differ.
#[test]
fn a_slow_client_does_not_change_the_others() {
    let n = 6;
    let scenario = |slow: Option<Link>| {
        let mut links = vec![Link::Good; n];
        if let Some(l) = slow {
            links[n - 1] = l;
        }
        run(&Scenario {
            send_every: 1,
            ..Scenario::new(links, 8, 5)
        })
    };
    let base = scenario(None);
    for slow in [Link::Slow { known: false }, Link::Slow { known: true }] {
        let with = scenario(Some(slow));
        print(&format!("isolation: {} good + {}", n - 1, slow.name()), &with);
        for i in 0..n - 1 {
            let (a, b) = (&base.clients[i], &with.clients[i]);
            assert_eq!(
                a.sent_per_s,
                b.sent_per_s,
                "client {i}: bytes per second alone (left) and next to {} (right)",
                slow.name()
            );
            assert_eq!(
                a.max_step_bytes,
                b.max_step_bytes,
                "client {i}: worst step bytes changed next to {}",
                slow.name()
            );
            for band in 0..3 {
                for (what, ha, hb) in [
                    ("sent", &a.ages, &b.ages),
                    ("client", &a.client_ages, &b.client_ages),
                ] {
                    assert_eq!(
                        (ha.quantile(band, 0.95), ha.max(band)),
                        (hb.quantile(band, 0.95), hb.max(band)),
                        "client {i} band {band} {what} age changed next to {}",
                        slow.name()
                    );
                }
            }
        }
        if slow == (Link::Slow { known: true }) {
            assert_within_budget(&with, 1);
        }
    }
}

/// The server's cap is shared by the rates the connections can take: a client whose link the
/// rate controller holds below the project rate counts at its link rate, so the cap's share it
/// cannot use goes to the others instead of being left idle. Two good clients and one known
/// 1 Mbit/s client under a cap of 0.4 client rates: the scale is cap / (2 rate + slow rate), so
/// each good client gets about 0.161 of its rate (0.133 if the slow client counted at the full
/// rate) and the slow one 0.161 of its link; every share is under what the army asks for.
/// The budget charges each record its encoded bytes rounded up plus a per-record framing estimate
/// above what a bit-packed record costs, so the charged bytes meet the share and the bytes on the
/// link stay under it.
#[test]
fn a_known_slow_link_does_not_shrink_the_server_cap_for_the_others() {
    let cap = CLIENT_RATE / 5 * 2;
    let r = run(&Scenario {
        server_rate: cap,
        ..Scenario::new(vec![Link::Good, Link::Good, Link::Slow { known: true }], 8, 5)
    });
    print(
        "server cap of 0.4 rates, two good clients and one known 1 Mbit/s",
        &r,
    );
    let scale = f64::from(cap) / f64::from(2 * CLIENT_RATE + SLOW_RATE);
    let counted_in_full = f64::from(cap) / f64::from(3 * CLIENT_RATE);
    for (i, c) in r.clients.iter().enumerate() {
        let rate = c.link.rate(r.rate);
        let share = f64::from(rate) * scale;
        let tolerance = burst_tolerance(rate, SEND_EVERY) as f64;
        let charged = c.charged_quantile(1, 0.5) as f64;
        assert!(
            charged >= share * 0.97,
            "client {i} ({}): charged {charged:.0} B/s, share {share:.0} B/s (counted in full: {:.0})",
            c.link.name(),
            f64::from(rate) * counted_in_full
        );
        assert!(
            charged <= share + tolerance,
            "client {i} ({}): charged {charged:.0} B/s over its share {share:.0} B/s",
            c.link.name()
        );
        let p50 = c.rate_quantile(1, 0.5) as f64;
        assert!(
            p50 <= share + tolerance,
            "client {i} ({}): {p50:.0} B/s over its share {share:.0} B/s",
            c.link.name()
        );
    }
    let total: u64 = r.clients.iter().map(|c| c.rate_quantile(1, 0.5)).sum();
    assert!(
        total <= u64::from(cap) + 3 * FRAMING_SLACK,
        "{total} B/s over the server cap {cap}"
    );
}

/// When every link is slow and known, the server's cap only scales them if their link rates
/// together exceed it. Three known 1 Mbit/s clients under a cap a little above three link rates,
/// with sends at 60 Hz so the army asks each for more than its link carries: the cap does not bind,
/// so each client is charged its full link rate (counted at the project rate, the three would sum
/// to about twice the cap and each be held to about half its link).
#[test]
fn a_cap_above_the_slow_links_total_does_not_scale_them() {
    let cap = 3 * SLOW_RATE + SLOW_RATE / 5;
    let r = run(&Scenario {
        send_every: 1,
        server_rate: cap,
        ..Scenario::new(vec![Link::Slow { known: true }; 3], 8, 5)
    });
    print("server cap of 3.2 link rates, three known 1 Mbit/s clients", &r);
    for (i, c) in r.clients.iter().enumerate() {
        let rate = c.link.rate(r.rate);
        let charged = c.charged_quantile(1, 0.5) as f64;
        let counted_in_full = f64::from(rate) * f64::from(cap) / f64::from(3 * r.rate);
        assert!(
            charged >= f64::from(rate) * 0.97,
            "client {i}: charged {charged:.0} B/s under its link rate {rate} B/s (counted in full: {counted_in_full:.0})"
        );
        assert!(
            charged <= f64::from(rate) + burst_tolerance(rate, 1) as f64,
            "client {i}: charged {charged:.0} B/s over its link rate {rate} B/s"
        );
        assert_eq!(c.link_dropped, 0, "client {i}: its link dropped frames");
    }
    assert_within_budget(&r, 1);
}
