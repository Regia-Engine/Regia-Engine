// SPDX-License-Identifier: MIT-0
//! `--spawn-templates off|on` changes only the bytes of the spawn records on the wire: the battle and its
//! items end the same, and the datagrams differ from the first burst tick on. Without the switch the
//! negotiation follows the engine's default offer, which is on (ADR-16214): full records until the
//! client's first acknowledgment names protocol 5, references after it.

use army_bench::config::Churn;
use army_bench::order::DigestFile;
use army_bench::{ArmyConfig, Mode, run_headless};

/// The digest column of the datagrams the server sent (every byte, in send order, folded per tick).
const NET: usize = 8;

fn run(templates: Option<bool>) -> (u64, DigestFile) {
    let mut config = ArmyConfig {
        mode: Mode::Headless,
        churn: Some(Churn::Burst),
        spawn_templates: templates,
        ..ArmyConfig::default()
    }
    .contract(200);
    config.warmup = 0;
    config.ticks = 130;
    config.digest = Some("unused".into());
    let outcome = run_headless(&config, |_, _| {}).expect("the bench runs");
    let text = outcome.digests.expect("the run records digests");
    (outcome.hash, DigestFile::parse(&text).expect("a digest file"))
}

#[test]
fn templates_change_the_burst_bytes_and_nothing_else() {
    let (off_hash, off) = run(Some(false));
    let (on_hash, on) = run(Some(true));
    assert_eq!(off_hash, on_hash, "the state hash moved with the spawn form");
    let first = off.first_difference(&on, NET);
    assert!(
        first.is_some(),
        "templates on sent the same bytes as templates off"
    );
    assert_ne!(off.all[NET], on.all[NET]);
}

#[test]
fn without_the_switch_the_bench_sends_references() {
    let (off_hash, off) = run(Some(false));
    let (on_hash, on) = run(Some(true));
    let (default_hash, default) = run(None);
    assert_eq!(on_hash, default_hash, "the state hash moved with the spawn form");
    assert_eq!(off_hash, default_hash, "the state hash moved with the spawn form");
    // The net digest is cumulative, so the first differing tick is where two runs' bytes part.
    let from_on = default
        .first_difference(&on, NET)
        .expect("templates fixed on reference spawns before the first acknowledgment");
    let from_off = default
        .first_difference(&off, NET)
        .expect("the negotiated default never sent a reference");
    assert!(
        from_on < from_off,
        "the negotiated default parted from templates on at tick {from_on} and from templates off at \
         tick {from_off}: it should send full records first and references after the acknowledgment"
    );
}
