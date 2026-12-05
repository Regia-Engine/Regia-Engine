// SPDX-License-Identifier: MPL-2.0
//! ADR-11022: thin access links are playable, with the engine's defaults and with a game's stated
//! minimum target (`min_target_bytes_per_second = 256 KiB/s` on the server), and one slow client
//! never degrades the others. Every run is the soak's seeded virtual-time workload; the verdict is
//! `regia_net_soak::thin` (snapshot age p95, stalls over 250 ms, order round trip p95, inputs in
//! time, seconds over the link's rate).
//!
//! If the server's target ignored the downlink, that minimum would hold it at 256 KiB/s on a 16 kB/s
//! downlink: the snapshot budget would follow it, the queue would stand full, and every thin client
//! would miss the age, stall and overrun bars.

use regia_net_soak::profiles::Profile;
use regia_net_soak::thin::ThinVerdict;
use regia_net_soak::workload::{self, Knobs, RunRecord, Scenario, ServerMode};

/// A game's server minimum target: `opts.link.rate.min_target_bytes_per_second = 256 * 1024`.
const PARTNER_MIN_TARGET: u32 = 256 * 1024;
/// Seconds of virtual time per row: the 5 s settle plus 25 s judged.
const ROW_SECONDS: u64 = 30;

fn record(profile: &str, clients: usize, mode: ServerMode, knobs: &Knobs, seed: u64) -> RunRecord {
    let mut p = Profile::named(profile).expect("known profile");
    p.fit_to(ROW_SECONDS * 1000);
    let s = Scenario {
        profile: p,
        clients,
        mode,
        seed,
        duration_ms: ROW_SECONDS * 1000,
        wire: Default::default(),
    };
    workload::run_with(&s, knobs).expect("run")
}

fn partner() -> Knobs {
    Knobs {
        server_min_target_bytes_per_second: Some(PARTNER_MIN_TARGET),
        ..Knobs::default()
    }
}

fn verdict(profile: &str, clients: usize, mode: ServerMode, knobs: &Knobs, seed: u64) -> ThinVerdict {
    let v = ThinVerdict::of(&record(profile, clients, mode, knobs, seed));
    let config = match knobs.server_min_target_bytes_per_second {
        Some(_) => "partner",
        None => "default",
    };
    // One print per row, every line labelled: the rows run on parallel test threads.
    let row = format!("{profile} x{clients} {mode:?} {config} seed {seed}");
    let lines: Vec<String> = v
        .clients
        .iter()
        .map(|c| format!("ROW {row} | {}", c.line()))
        .collect();
    println!("{}", lines.join("\n"));
    v
}

/// The unplayable clients of a row, one line each, prefixed with the row.
fn unplayable(v: &ThinVerdict, row: &str) -> Vec<String> {
    v.clients
        .iter()
        .filter(|c| !c.playable())
        .map(|c| format!("{row}: {}", c.line()))
        .collect()
}

fn assert_none(bad: &[String]) {
    assert!(bad.is_empty(), "unplayable clients:\n{}", bad.join("\n"));
}

/// The single-profile rows, four clients each, both server modes, the engine's defaults and
/// a partner game's minimum target. Every row runs before the verdict, so a failure lists them all.
fn single_rows(profile: &str) {
    let mut bad = Vec::new();
    for mode in [ServerMode::Dedicated, ServerMode::Listen] {
        for (name, knobs) in [("default", Knobs::default()), ("partner", partner())] {
            let v = verdict(profile, 4, mode, &knobs, 7);
            bad.extend(unplayable(&v, &format!("{profile} {mode:?} {name}")));
        }
    }
    assert_none(&bad);
}

/// 64 kbit/s up, 128 kbit/s down: a partner game's unplayable row.
#[test]
fn thin_64k_up_128k_down_is_playable() {
    single_rows("thin-64k-128k");
}

/// 256 kbit/s each way.
#[test]
fn thin_256k_is_playable() {
    single_rows("thin-256k");
}

/// Asymmetric: 64 kbit/s up, 2 Mbit/s down.
#[test]
fn thin_asymmetric_is_playable() {
    single_rows("thin-asym");
}

/// The thin link behind 2 s queues: the minimum target must not fill them.
#[test]
fn thin_bufferbloat_is_playable() {
    single_rows("thin-bloat");
}

/// The thin link with 2 % random loss each way.
#[test]
fn thin_two_percent_loss_is_playable() {
    single_rows("thin-loss-2");
}

/// The thin link with 10 % random loss each way.
#[test]
fn thin_ten_percent_loss_is_playable() {
    single_rows("thin-loss-10");
}

/// 8 and 16 clients on mixed links (half good-wifi, the rest four kinds of thin link), both
/// modes, a partner game's minimum target: every client playable.
#[test]
fn mixed_links_with_8_and_16_clients_are_playable() {
    let mut bad = Vec::new();
    for clients in [8, 16] {
        for mode in [ServerMode::Dedicated, ServerMode::Listen] {
            let v = verdict("thin-mixed", clients, mode, &partner(), 3);
            bad.extend(unplayable(&v, &format!("thin-mixed x{clients} {mode:?} partner")));
        }
    }
    assert_none(&bad);
}

/// Fairness: one client in eight on the thin link does not move the good-wifi clients' numbers.
/// The same seed on `good-wifi` (no thin client) is the reference: each good client's snapshot
/// age p95 stays within one tick of it and its inputs within half a percent, and the thin client
/// itself is playable.
#[test]
fn one_slow_client_never_degrades_the_others() {
    let mut bad = Vec::new();
    for mode in [ServerMode::Dedicated, ServerMode::Listen] {
        let knobs = partner();
        let mixed = verdict("thin-one-slow", 8, mode, &knobs, 5);
        let alone = verdict("good-wifi", 8, mode, &knobs, 5);
        bad.extend(unplayable(&mixed, &format!("thin-one-slow {mode:?}")));
        for c in mixed.of_profile("good-wifi") {
            let reference = alone
                .clients
                .iter()
                .find(|r| r.client == c.client)
                .expect("same client index");
            if c.snapshot_age_p95_ms > reference.snapshot_age_p95_ms + 34
                || c.input_arrived + 0.005 < reference.input_arrived
                || !c.playable()
            {
                bad.push(format!(
                    "{mode:?} degraded: {} against {}",
                    c.line(),
                    reference.line()
                ));
            }
        }
    }
    assert_none(&bad);
}

/// Determinism: the same row twice gives the same numbers (virtual time only, no wall clock).
#[test]
fn a_thin_row_replays_to_the_same_numbers() {
    let a = ThinVerdict::of(&record("thin-loss-10", 4, ServerMode::Dedicated, &partner(), 11));
    let b = ThinVerdict::of(&record("thin-loss-10", 4, ServerMode::Dedicated, &partner(), 11));
    assert_eq!(a, b);
}
