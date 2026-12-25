// SPDX-License-Identifier: MIT-0
//! With items spawned and removed in bursts, the snapshot send puts the same bytes on the wire on
//! the same tick whether the gather's per-connection stages run on the calling thread alone or the
//! calling thread and compute-pool helpers claim the connections one at a time. Own test binary:
//! the gather switches and the pool size are process-wide.

use army_bench::config::{Churn, Workers};
use army_bench::order::DigestFile;
use army_bench::{ArmyConfig, Mode, run_headless};

/// The digest column of the datagrams the server sent (every byte, in send order, folded per tick).
const NET: usize = 8;

/// `claim`: false = the serial gather.
fn capture(claim: bool) -> DigestFile {
    regia_net::testing::set_serial_gather(!claim);
    let mut config = ArmyConfig {
        mode: Mode::Headless,
        // Several pool threads whatever the host, so the claimed split has helpers to start.
        workers: Workers::Threads(4),
        churn: Some(Churn::Burst),
        gather_claim: claim,
        ..ArmyConfig::default()
    }
    .contract(200);
    config.warmup = 0;
    // Two burst periods: two mass spawns and two mass removals.
    config.ticks = 2 * army_bench::churn::BURST_PERIOD as usize;
    config.digest = Some("unused".into());
    let outcome = run_headless(&config, |_, _| {});
    regia_net::testing::set_serial_gather(false);
    let outcome = outcome.expect("the bench runs");
    let text = outcome.digests.expect("the run records digests");
    DigestFile::parse(&text).expect("a digest file")
}

#[test]
fn burst_churn_sends_the_same_bytes_serial_and_claimed() {
    let serial = capture(false);
    assert!(serial.ticks.len() >= 240, "{} ticks", serial.ticks.len());
    let first = serial.ticks.first().and_then(|t| t.rows[NET]);
    let last = serial.ticks.last().and_then(|t| t.rows[NET]);
    assert!(first.is_some() && first != last, "no datagrams were captured");
    for round in 0..2 {
        let claimed = capture(true);
        assert_eq!(
            serial.first_difference(&claimed, NET),
            None,
            "claimed round {round} sent different bytes"
        );
        assert_eq!(serial.all[NET], claimed.all[NET], "claimed round {round}");
    }
}
