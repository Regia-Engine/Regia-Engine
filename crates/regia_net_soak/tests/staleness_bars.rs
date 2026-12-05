// SPDX-License-Identifier: MPL-2.0
//! ADR-10914 (O-STALE): `staleness_p99` judges each group's settled samples beyond the physical
//! floor of the way to the client (its one-way latency plus a queue another flow keeps standing).
//! It gates (ADR-10948 (3)); `asym-bufferbloat` passes it since the server spreads a tick's
//! datagrams on that path (ADR-12283). Seeded virtual-time runs of the merge-gate plan's own rows.

use regia_net_soak::profiles::Profile;
use regia_net_soak::report::{self, Bar, ScenarioResult, StalenessGroup};
use regia_net_soak::workload::{
    self, Knobs, RunRecord, STALENESS_SETTLE_MS, Scenario, ServerMode, Silence, TICK_HZ,
};
use regia_net_soak::{DEFAULT_SEED, gate_plan};

/// The gate plan's rows whose label starts with one of `names` (`profile/clients/mode`).
fn gate_rows(names: &[&str]) -> Vec<Scenario> {
    gate_plan(DEFAULT_SEED)
        .into_iter()
        .filter(|s| names.iter().any(|n| s.label().starts_with(n)))
        .collect()
}

fn diag(rec: &RunRecord, r: &ScenarioResult) -> String {
    let mut out = String::new();
    let m = r.measures.as_ref().expect("measures");
    for g in &m.staleness {
        out += &format!(
            "  group limit {}: p99 {} (all link-up), judged settled p99 {} over {} settled samples\n",
            g.limit_ticks, g.p99_ticks, g.judged_p99_ticks, g.settled_samples
        );
    }
    for g in &m.staleness_stages {
        let tail: Vec<String> = g
            .tail
            .named()
            .iter()
            .map(|(n, v)| format!("{n} {v:.2}"))
            .collect();
        let mean: Vec<String> = g
            .mean
            .named()
            .iter()
            .map(|(n, v)| format!("{n} {v:.2}"))
            .collect();
        out += &format!(
            "  stages limit {}: settled p99 {} | mean [{}] | tail of {} [{}]\n",
            g.limit_ticks,
            g.settled_p99_ticks,
            mean.join(", "),
            g.tail_samples,
            tail.join(", ")
        );
    }
    let mut w: Vec<u64> = rec
        .clients
        .iter()
        .flat_map(|c| c.world_after_connect_ms.iter().copied())
        .collect();
    w.sort_unstable();
    let q = |f: f64| w.get(((w.len() as f64 * f).ceil() as usize).clamp(1, w.len().max(1)) - 1);
    out += &format!(
        "  world_after_connect_ms: {} joins, median {:?}, p99 {:?}, max {:?}\n",
        w.len(),
        q(0.5),
        q(0.99),
        w.last()
    );
    let (mut down_drops, mut recv) = ([0u64; 7], 0u64);
    for n in &rec.client_net {
        for (a, b) in down_drops.iter_mut().zip(n.drops) {
            *a += b;
        }
        recv += n.received;
    }
    let parts: u64 = rec.clients.iter().map(|c| c.snapshot_parts).sum();
    out += &format!(
        "  client endpoints: received {recv}, drops [random, burst, queue, mtu, outage, noroute, inbox] {down_drops:?}; snapshot parts {parts}; server sent {} send errors {:?}; world {} min budget {:?}; spread releases {}\n",
        rec.server_net.sent,
        rec.server.snapshot_send_errors,
        rec.server.world_entities,
        rec.server.min_entity_budget,
        rec.server.spread_releases
    );
    for c in rec.clients.iter().take(3) {
        out += &format!(
            "  client {}: judged settled p99 {} max {} | settled p99 {} | link-up p99 {}\n",
            c.client,
            c.staleness_judged_settled.quantile(0.99),
            c.staleness_judged_settled.max,
            c.staleness_ticks_settled.quantile(0.99),
            c.staleness_ticks_link_up.quantile(0.99)
        );
    }
    out
}

/// A diagnostic aid, a no-op unless `STALE_BARS_ROWS` names gate rows (comma-separated label
/// prefixes such as `asym-bufferbloat/8,high-rtt`): runs them at the gate seed and prints the
/// judged numbers, the stages and the losses (`--nocapture`).
#[test]
fn staleness_bars_diag() {
    let Ok(rows) = std::env::var("STALE_BARS_ROWS") else {
        return;
    };
    let names: Vec<&str> = rows.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    for s in gate_rows(&names) {
        let rec = workload::run(&s).expect("run");
        let r = report::evaluate(&rec, 0);
        let b = r.bars.iter().find(|b| b.id == "staleness_p99").expect("bar");
        println!(
            "{} ({} ms): staleness_p99 {} ({})\n{}",
            r.label,
            s.duration_ms,
            b.passed,
            b.detail,
            diag(&rec, &r)
        );
    }
    println!("one tick is {} ms", 1_000 / TICK_HZ);
}

fn run(s: &Scenario, knobs: &Knobs) -> (RunRecord, ScenarioResult) {
    let rec = workload::run_with(s, knobs).expect("run");
    let r = report::evaluate(&rec, 0);
    (rec, r)
}

fn stale_bar(r: &ScenarioResult) -> &Bar {
    r.bars
        .iter()
        .find(|b| b.id == "staleness_p99")
        .expect("staleness_p99")
}

fn groups(r: &ScenarioResult) -> &[StalenessGroup] {
    &r.measures.as_ref().expect("measures").staleness
}

/// The gate's path-latency rows (high-rtt, rtt-step, wifi-to-cell, rtt-extreme at 8 and 32
/// clients) pass the bar beyond their floor. Their one-way latency (225-325 ms, 125 ms, 60 ms,
/// 1,500 ms: 9, 3, 1 and 45 whole ticks at 30 Hz) is in every sample, and a sender that adds
/// nothing reads a p99 of those ticks plus two (ADR-10096). On high-rtt, rtt-step and rtt-extreme
/// that alone is over the limit of 4: they read 6 to 47 ticks as the client counts, and only the
/// floor lets them pass. On wifi-to-cell it is 3: the row reads 4 or 5 as read depending on how
/// often its cell leg's 3 % loss takes a tick's whole snapshot (any change to the send path can
/// move that), so it is held to the bar beyond the floor like every row and not to a reading over
/// the limit. Beyond the floor every row reads 2 to 4: the bar passes.
#[test]
fn the_path_rows_pass_beyond_their_floor() {
    /// The profiles whose latency floor alone is over the limit.
    const OVER_AS_READ: [&str; 3] = ["high-rtt/", "rtt-step/", "rtt-extreme/"];
    let rows = gate_rows(&["high-rtt/", "rtt-step/", "wifi-to-cell/", "rtt-extreme/"]);
    assert_eq!(rows.len(), 8, "four profiles at 8 and 32 clients");
    let mut raw_over = 0;
    for s in &rows {
        let (_, r) = run(s, &Knobs::default());
        let b = stale_bar(&r);
        println!("{}: {} ({})", r.label, b.passed, b.detail);
        assert!(b.passed && b.skipped.is_none(), "{}: {}", r.label, b.detail);
        let latency_bound = OVER_AS_READ.iter().any(|p| r.label.starts_with(p));
        for g in groups(&r) {
            assert!(g.settled_samples > 0, "{}: settled samples", r.label);
            assert!(g.judged_p99_ticks <= g.limit_ticks, "{}: {g:?}", r.label);
            if latency_bound {
                assert!(
                    g.p99_ticks > g.limit_ticks,
                    "{}: over the limit as read, the floor is what it needs: {g:?}",
                    r.label
                );
                raw_over += 1;
            }
        }
    }
    assert_eq!(raw_over, 6, "one group on each latency-bound row");
}

/// No cross traffic stands on `congested`'s link, so nothing but its 20 ms (under a tick) comes
/// off: its settled samples are judged as read, or a tick higher where the client's estimate ran
/// behind the server (3 to 4 ticks, limit 8). The join transient (14 ticks as
/// read) is the first 5 s of each connect, which the bar leaves to `world_after_connect_ms`.
#[test]
fn congested_rows_are_judged_settled_with_nothing_but_the_path_taken_off() {
    let rows = gate_rows(&["congested/8/", "congested+bulk/8/"]);
    assert_eq!(rows.len(), 3, "dedicated, listen, +bulk");
    for s in &rows {
        let (rec, r) = run(s, &Knobs::default());
        let b = stale_bar(&r);
        println!("{}: {} ({})", r.label, b.passed, b.detail);
        assert!(b.passed, "{}: {}", r.label, b.detail);
        let g = groups(&r)
            .iter()
            .find(|g| g.limit_ticks == 8)
            .expect("congested group");
        assert!(
            g.p99_ticks > 8,
            "{}: the join transient is still there as read: {g:?}",
            r.label
        );
        for c in &rec.clients {
            // 20 ms one way is under a tick: the floor takes nothing off a settled sample, so each
            // is judged as read or, where the client's estimate ran behind, at its true age.
            let (judged, read) = (&c.staleness_judged_settled, &c.staleness_ticks_settled);
            assert_eq!(judged.count(), read.count(), "{} client {}", r.label, c.client);
            let (mut at_most_j, mut at_most_r) = (0u64, 0u64);
            for (j, k) in judged.buckets.iter().zip(&read.buckets) {
                (at_most_j, at_most_r) = (at_most_j + j, at_most_r + k);
                assert!(
                    at_most_j <= at_most_r,
                    "{} client {}: a judged sample below its reading: {:?} against {:?}",
                    r.label,
                    c.client,
                    &judged.buckets[..8],
                    &read.buckets[..8]
                );
            }
            assert!(
                judged.quantile(0.99) <= read.quantile(0.99) + 1,
                "{} client {}: the true age adds at most a tick at the p99",
                r.label,
                c.client
            );
        }
    }
}

/// `asym-bufferbloat`: cross traffic offered at 4.4 Mbit/s keeps the 500,000-byte queue of the
/// 4 Mbit/s downlink full, so every datagram that gets in waits at least 994 ms
/// (`Direction::standing_queue_ms`), and the client's estimate runs half of that behind. The bar
/// counts the snapshot's true age (31 and more whole ticks, not the 19 the client reads) and takes
/// off 29 whole ticks of floor (4 ms + 994 ms). The server's two snapshot datagrams of a tick
/// used to leave back to back, the second into the room the first had just taken: a fifth of the
/// ticks delivered nothing, in runs of up to four, and the row read 5 against 4. The transport now
/// sees that the tail of its bursts loses far more than their head and releases the second
/// datagram half a tick later (ADR-12283): the row passes, with no known blocker.
#[test]
fn asym_bufferbloat_passes_beyond_its_standing_queue() {
    for s in gate_rows(&["asym-bufferbloat/"]) {
        let (rec, r) = run(&s, &Knobs::default());
        let b = stale_bar(&r);
        println!("{}: {} ({}) {:?}", r.label, b.passed, b.detail, b.known_blockers);
        let g = &groups(&r)[0];
        assert!(b.passed, "{}: {}", r.label, b.detail);
        assert!(b.known_blockers.is_empty(), "{}", r.label);
        assert!(g.judged_p99_ticks <= g.limit_ticks, "{}: {g:?}", r.label);
        assert!(
            rec.server.spread_releases > 0,
            "{}: the server spread its bursts",
            r.label
        );
        // The client reads 19-20 ticks, under the 29 of floor: what the bar judges is the true age.
        let settled_as_read: u64 = rec
            .clients
            .iter()
            .map(|c| c.staleness_ticks_settled.quantile(0.99))
            .max()
            .unwrap_or(0);
        assert!(settled_as_read < 29, "{}: as read {settled_as_read}", r.label);
        assert!(
            g.judged_p99_ticks >= 2,
            "{}: the true age, not the estimate: {g:?}",
            r.label
        );
        let down = &s.profile.down;
        assert_eq!(down.standing_queue_ms(), 994, "{}", r.label);
    }
}

/// The floor takes off what the way costs, never what the sender holds back: a high-rtt client
/// whose snapshots the server withholds from 10 s to 40 s (the knob of ADR-8887) fails the bar,
/// and not as a known blocker.
#[test]
fn a_floor_never_hides_a_withheld_snapshot() {
    let s = gate_rows(&["high-rtt/8/"]).remove(0);
    let knobs = Knobs {
        silent_snapshots: Some(Silence {
            client: 1,
            from_ms: 10_000,
            until_ms: 40_000,
        }),
        ..Knobs::default()
    };
    let (_, r) = run(&s, &knobs);
    let b = stale_bar(&r);
    println!("{}: {} ({})", r.label, b.passed, b.detail);
    assert!(!b.passed && b.known_blockers.is_empty(), "{}", b.detail);
}

/// A run too short to settle (no sample 5 s after its connect) is held to its link-up p99 as read:
/// the bar never passes for want of settled samples.
#[test]
fn a_run_without_settled_samples_is_judged_as_read() {
    let mut p = Profile::named("high-rtt").expect("profile");
    p.fit_to(STALENESS_SETTLE_MS - 1_000);
    let s = Scenario {
        profile: p,
        clients: 2,
        mode: ServerMode::Dedicated,
        seed: DEFAULT_SEED,
        duration_ms: STALENESS_SETTLE_MS - 1_000,
        wire: Default::default(),
    };
    let (_, r) = run(&s, &Knobs::default());
    let g = &groups(&r)[0];
    assert_eq!(g.settled_samples, 0, "{g:?}");
    assert_eq!(g.judged_p99_ticks, g.p99_ticks, "{g:?}");
    assert!(
        !stale_bar(&r).passed,
        "high-rtt as read is over 4: {}",
        stale_bar(&r).detail
    );
}
