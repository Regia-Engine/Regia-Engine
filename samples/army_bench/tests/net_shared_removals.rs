// SPDX-License-Identifier: MIT-0
//! With items spawned and removed in bursts, the removal wave puts the exact same bytes on the
//! wire on the same tick whether the shared despawn record cache is off or on, under both single
//! and claimed gathers, and reaches the exact same simulation state hash with zero mismatched
//! client ledger ticks. Own test binary: the record cache switch, gather switch and pool size are
//! process-wide.

use army_bench::config::{Churn, Workers};
use army_bench::order::DigestFile;
use army_bench::{ArmyConfig, Mode, run_headless};

/// The digest column of the datagrams the server sent (every byte, in send order, folded per tick).
const NET: usize = 8;

/// Captures per-tick net digests, state hash and removal burst counts for a burst-churn run.
fn capture(shared: bool, claim: bool) -> (DigestFile, u64, usize, u32) {
    regia_net::testing::set_record_cache(shared);
    let mut config = ArmyConfig {
        mode: Mode::Headless,
        workers: Workers::Threads(4),
        churn: Some(Churn::Burst),
        gather_claim: claim,
        ..ArmyConfig::default()
    }
    .contract(200);
    config.warmup = 0;
    // Two burst periods cover two mass spawns and two mass removals.
    config.ticks = 2 * army_bench::churn::BURST_PERIOD as usize;
    config.digest = Some("unused".into());
    let outcome = run_headless(&config, |_, _| {});
    regia_net::testing::set_record_cache(true);
    let outcome = outcome.expect("the bench runs");
    let hash = outcome.hash;
    let churn = outcome.churn.expect("churn recorded");
    let removal_ticks = churn
        .rows()
        .iter()
        .filter(|r| r.churn.removed as usize >= army_bench::churn::BURST_ITEMS)
        .count();
    let mismatched = churn.mismatched;
    let text = outcome.digests.expect("the run records digests");
    (
        DigestFile::parse(&text).expect("a digest file"),
        hash,
        removal_ticks,
        mismatched,
    )
}

#[test]
fn removal_wave_sends_identical_bytes_with_shared_despawns_on_and_off() {
    for claim in [false, true] {
        let (own, own_hash, own_removals, own_mismatch) = capture(false, claim);
        assert!(
            own_removals >= 2,
            "expected at least 2 removal bursts (claim={claim}), got {own_removals}"
        );
        assert_eq!(
            own_mismatch, 0,
            "client ledger mismatched (claim={claim}, shared=false)"
        );
        let (shared, shared_hash, shared_removals, shared_mismatch) = capture(true, claim);
        assert_eq!(own_removals, shared_removals);
        assert_eq!(
            shared_mismatch, 0,
            "client ledger mismatched (claim={claim}, shared=true)"
        );
        assert_eq!(
            own.first_difference(&shared, NET),
            None,
            "shared despawn path changed wire bytes (claim={claim})"
        );
        assert_eq!(own.all[NET], shared.all[NET]);
        assert_eq!(
            own_hash, shared_hash,
            "shared despawn path moved state hash (claim={claim})"
        );
    }
}
