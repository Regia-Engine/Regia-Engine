// SPDX-License-Identifier: MPL-2.0
//! `<profile>+bulk` and `<profile>+hostile` are the profile with one thing added: its schedule,
//! addresses, resume grace, limits and bars stay the profile's own.

use regia_net_soak::profiles::{
    BULK_SUFFIX, CONGESTED_DOWN_BPS, HOSTILE_SUFFIX, LOCKSTEP_MIX, PROFILE_NAMES, Profile, THIN_PROFILE_NAMES,
};
use regia_net_soak::report;
use regia_net_soak::workload::{self, Scenario, ServerMode};

#[test]
fn a_variant_keeps_the_links_addresses_and_grace_of_its_profile() {
    const RUN_MS: u64 = 180_000;
    for name in PROFILE_NAMES.iter().chain(&THIN_PROFILE_NAMES) {
        let base = Profile::named(name).expect("known profile");
        for suffix in [BULK_SUFFIX, HOSTILE_SUFFIX] {
            let Some(variant) = Profile::named(&format!("{name}{suffix}")) else {
                continue;
            };
            let v = &variant.name;
            assert_eq!(
                variant.server_resume_grace_ms(),
                base.server_resume_grace_ms(),
                "{v}"
            );
            for i in 0..24 {
                assert_eq!(variant.client_addr(i), base.client_addr(i), "{v} client {i}");
                assert_eq!(
                    variant.client_link(i, RUN_MS),
                    base.client_link(i, RUN_MS),
                    "{v} client {i}"
                );
                assert_eq!(variant.thin_game_for(i), base.thin_game_for(i), "{v} client {i}");
            }
        }
    }
}

/// Only the four lockstep suffixes make a lockstep variant.
#[test]
fn a_lockstep_profile_takes_no_hostile_peer() {
    for suffix in [BULK_SUFFIX, HOSTILE_SUFFIX] {
        assert!(
            Profile::named(&format!("{LOCKSTEP_MIX}{suffix}")).is_none(),
            "{suffix}"
        );
    }
}

#[test]
fn a_congested_variant_is_held_to_the_congested_budget() {
    for suffix in ["", BULK_SUFFIX, HOSTILE_SUFFIX] {
        let mut profile = Profile::named(&format!("congested{suffix}")).expect("known profile");
        profile.fit_to(12_000);
        let r = workload::run(&Scenario {
            profile,
            clients: 2,
            mode: ServerMode::Dedicated,
            seed: 1,
            duration_ms: 12_000,
            wire: Default::default(),
        })
        .expect("run");
        let res = report::evaluate(&r, 0);
        assert_eq!(res.metrics.down_budget_bps, CONGESTED_DOWN_BPS, "{}", res.label);
        assert!(
            res.bars.iter().any(|b| b.id == "bandwidth_within_budget"),
            "{}: no bandwidth bar",
            res.label
        );
        let groups = &res.measures.as_ref().expect("measures").staleness;
        assert!(
            groups.iter().all(|g| g.limit_ticks == 8),
            "{}: {groups:?}",
            res.label
        );
    }
}
