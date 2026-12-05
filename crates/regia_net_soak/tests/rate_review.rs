// SPDX-License-Identifier: MPL-2.0
//! Acceptance gaps found while reviewing ADR-10889.

use regia_net_soak::profiles::Profile;
use regia_net_soak::report::{self, GATING_BARS};
use regia_net_soak::workload::{self, Scenario, ServerMode};

/// ADR-10889 (5): staleness (O-STALE) gates by default. A diagnostic test that merely prints a
/// failing bar would not enforce that.
#[test]
fn the_accepted_staleness_bar_is_gating_by_default() {
    assert!(
        GATING_BARS.contains(&"staleness_p99"),
        "ADR-10889 (5): O-STALE is accepted as gating but the default gate omits it"
    );
}

/// Spec 120 section 4.2 requires a listen server to hold its clients' rates under their
/// bottlenecks, including when their own queues coincide.
#[test]
fn coincident_client_queues_do_not_break_the_listen_rate_bar() {
    let mut failures = Vec::new();
    for seed in 1..=30 {
        let mut profile = Profile::named("congested").expect("built-in profile");
        profile.fit_to(60_000);
        let scenario = Scenario {
            profile,
            clients: 8,
            mode: ServerMode::Listen,
            seed,
            duration_ms: 60_000,
            wire: Default::default(),
        };
        let result = report::evaluate(&workload::run(&scenario).expect("virtual-time run"), 0);
        let downlinks: Vec<_> = result
            .measures
            .as_ref()
            .expect("rate measurements")
            .rates
            .iter()
            .filter(|r| r.link.ends_with(" down"))
            .collect();
        assert_eq!(downlinks.len(), scenario.clients, "seed {seed}");
        assert!(
            downlinks
                .iter()
                .all(|r| r.cap_bps == 256_000 && r.seconds_checked > 0),
            "seed {seed}"
        );
        let seconds: u64 = downlinks.iter().map(|r| r.seconds_checked).sum();
        let over: u64 = downlinks.iter().map(|r| r.seconds_over).sum();
        let peak = downlinks
            .iter()
            .map(|r| r.worst_bps)
            .max()
            .expect("eight downlinks");
        println!("seed {seed:2}: {over}/{seconds} downlink seconds over, peak {peak} bit/s");
        let bar = result
            .bars
            .iter()
            .find(|bar| bar.id == "rate_vs_bottleneck")
            .expect("rate bar");
        assert!(bar.skipped.is_none(), "seed {seed}: rate bar was skipped");
        if !bar.passed {
            failures.push((seed, bar.detail.clone()));
        }
    }
    assert!(
        failures.is_empty(),
        "PO-271 remains on deterministic non-gate seeds: {failures:?}"
    );
}
