// SPDX-License-Identifier: MIT-0
//! The snapshot send puts the same bytes on the wire on the same tick whether the gather's
//! per-connection stages (walks, shared update records, commits) run on the calling thread or are
//! split over the compute pool's workers. Own test binary: the gather switches are process-wide.

use army_bench::order::DigestFile;
use army_bench::{ArmyConfig, Mode, run_headless};

/// The digest column of the datagrams the server sent (every byte, in send order, folded per tick).
const NET: usize = 8;

/// `workers`: `None` = the serial gather.
fn capture(workers: Option<usize>) -> DigestFile {
    regia_net::testing::set_serial_gather(workers.is_none());
    regia_net::testing::set_gather_workers(workers.unwrap_or(0));
    let mut config = ArmyConfig {
        mode: Mode::Headless,
        ..ArmyConfig::default()
    }
    .contract(200);
    config.warmup = 0;
    config.ticks = 600;
    config.digest = Some("unused".into());
    let outcome = run_headless(&config, |_, _| {});
    regia_net::testing::set_serial_gather(false);
    regia_net::testing::set_gather_workers(0);
    let outcome = outcome.expect("the bench runs");
    let text = outcome.digests.expect("the run records digests");
    DigestFile::parse(&text).expect("a digest file")
}

#[test]
fn army200_sends_the_same_bytes_on_the_same_ticks_serial_and_pooled() {
    let serial = capture(None);
    assert!(serial.ticks.len() >= 600, "{} ticks", serial.ticks.len());
    let first = serial.ticks.first().and_then(|t| t.rows[NET]);
    let last = serial.ticks.last().and_then(|t| t.rows[NET]);
    assert!(first.is_some() && first != last, "no datagrams were captured");
    for workers in [3, 8] {
        let pooled = capture(Some(workers));
        assert_eq!(
            serial.first_difference(&pooled, NET),
            None,
            "{workers} workers sent different bytes"
        );
        assert_eq!(serial.all[NET], pooled.all[NET], "{workers} workers");
    }
}
