// SPDX-License-Identifier: MIT-0
//! The snapshot send puts the same bytes on the wire on the same tick whether each connection's
//! update records are encoded for it alone or shared with the connections holding the same copy.

use army_bench::order::DigestFile;
use army_bench::{ArmyConfig, Mode, run_headless};

/// The digest column of the datagrams the server sent (every byte, in send order, folded per tick).
const NET: usize = 8;

fn capture(shared: bool) -> DigestFile {
    regia_net::testing::set_record_cache(shared);
    let mut config = ArmyConfig {
        mode: Mode::Headless,
        ..ArmyConfig::default()
    }
    .contract(200);
    config.warmup = 0;
    config.ticks = 600;
    config.digest = Some("unused".into());
    let outcome = run_headless(&config, |_, _| {});
    regia_net::testing::set_record_cache(true);
    let outcome = outcome.expect("the bench runs");
    let text = outcome.digests.expect("the run records digests");
    DigestFile::parse(&text).expect("a digest file")
}

#[test]
fn army200_sends_the_same_bytes_on_the_same_ticks_with_shared_update_records() {
    let own = capture(false);
    let shared = capture(true);
    assert!(own.ticks.len() >= 600, "{} ticks", own.ticks.len());
    let first = own.ticks.first().and_then(|t| t.rows[NET]);
    let last = own.ticks.last().and_then(|t| t.rows[NET]);
    assert!(first.is_some() && first != last, "no datagrams were captured");
    assert_eq!(
        own.first_difference(&shared, NET),
        None,
        "the shared update records sent different bytes"
    );
    assert_eq!(own.all[NET], shared.all[NET]);
}
