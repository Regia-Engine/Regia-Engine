// SPDX-License-Identifier: MIT-0
//! With items spawned and removed in bursts, the snapshot send puts the same bytes on the wire on
//! the same tick whether each connection's spawn and update records are encoded for it alone or
//! shared with every connection that gets the same record, with the gather's per-connection
//! stages claimed by the calling thread and compute-pool helpers. Own test binary: the record
//! cache switch, the gather switches and the pool size are process-wide.

use army_bench::config::{Churn, Workers};
use army_bench::order::DigestFile;
use army_bench::{ArmyConfig, Mode, run_headless};

/// The digest column of the datagrams the server sent (every byte, in send order, folded per tick).
const NET: usize = 8;

/// `shared`: false = every connection encodes its own records.
fn capture(shared: bool) -> (DigestFile, u64) {
    regia_net::testing::set_record_cache(shared);
    let mut config = ArmyConfig {
        mode: Mode::Headless,
        // Several pool threads whatever the host, so the claimed split has helpers to start.
        workers: Workers::Threads(4),
        churn: Some(Churn::Burst),
        gather_claim: true,
        ..ArmyConfig::default()
    }
    .contract(200);
    config.warmup = 0;
    // Two burst periods: two mass spawns and two mass removals.
    config.ticks = 2 * army_bench::churn::BURST_PERIOD as usize;
    config.digest = Some("unused".into());
    let outcome = run_headless(&config, |_, _| {});
    regia_net::testing::set_record_cache(true);
    let outcome = outcome.expect("the bench runs");
    let hash = outcome.hash;
    let text = outcome.digests.expect("the run records digests");
    (DigestFile::parse(&text).expect("a digest file"), hash)
}

#[test]
fn burst_churn_sends_the_same_bytes_with_shared_spawn_records() {
    let (own, own_hash) = capture(false);
    assert!(own.ticks.len() >= 240, "{} ticks", own.ticks.len());
    let first = own.ticks.first().and_then(|t| t.rows[NET]);
    let last = own.ticks.last().and_then(|t| t.rows[NET]);
    assert!(first.is_some() && first != last, "no datagrams were captured");
    let (shared, shared_hash) = capture(true);
    assert_eq!(
        own.first_difference(&shared, NET),
        None,
        "the shared spawn records sent different bytes"
    );
    assert_eq!(own.all[NET], shared.all[NET]);
    assert_eq!(own_hash, shared_hash, "the shared records moved the state hash");
}
