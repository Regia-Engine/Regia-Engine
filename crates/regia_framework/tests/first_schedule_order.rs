// SPDX-License-Identifier: MPL-2.0
//! Where `extension_schedule_boundary` sits in `First` (ADR-16559).
//!
//! The three core systems are already chained. This records the boundary's place in that
//! executable order. `REGIA_CENSUS_OUT` writes the names and the ambiguous pairs.

use regia_app::prelude::*;
use regia_framework::extension::{ExtensionPlugin, LinkedExtensions};

#[test]
fn first_keeps_the_core_chain_around_the_extension_boundary() {
    let mut app = App::new();
    app.add_plugins(ExtensionPlugin::for_game(None, LinkedExtensions::default()));
    let report = app.ambiguity_report();
    let mut names = Vec::new();
    let schedules = app.world().resource::<Schedules>();
    let schedule = schedules.get(First).expect("First");
    for (_, system) in schedule.systems().expect("First is built") {
        names.push(system.name().shortname().to_string());
    }
    let core = ["message_update_system", "enforce_freeze_pause", "update_time"];
    let mut at = [0usize; 3];
    for (i, want) in core.iter().enumerate() {
        at[i] = names.iter().position(|name| name == *want).unwrap_or_else(|| {
            panic!("{want} missing from First: {names:?}");
        });
    }
    assert!(at[0] < at[1] && at[1] < at[2], "core chain moved: {names:?}");
    assert!(
        names.iter().any(|name| name == "extension_schedule_boundary"),
        "boundary missing: {names:?}"
    );
    if let Ok(path) = std::env::var("REGIA_CENSUS_OUT") {
        let pairs = report
            .schedules
            .iter()
            .find(|schedule| schedule.schedule == "First")
            .map(|schedule| schedule.pairs.len())
            .unwrap_or(0);
        let mut text = format!("order={names:?}\npairs={pairs}\n");
        if let Some(schedule) = report.schedules.iter().find(|s| s.schedule == "First") {
            for pair in &schedule.pairs {
                let shared = if pair.exclusive {
                    "whole world".to_owned()
                } else {
                    pair.conflicts.join(", ")
                };
                text.push_str(&format!("{} <-> {} ({shared})\n", pair.a, pair.b));
            }
        }
        let tmp = format!("{path}.tmp");
        std::fs::write(&tmp, text).unwrap_or_else(|err| panic!("write {tmp}: {err}"));
        std::fs::rename(&tmp, &path).unwrap_or_else(|err| panic!("rename {path}: {err}"));
    }
}
