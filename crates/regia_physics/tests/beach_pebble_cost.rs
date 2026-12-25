// SPDX-License-Identifier: MPL-2.0
//! Pebble step cost at the beach-lab counts. Times are recorded, not asserted against a wall clock.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_physics::beach_pebbles::{PEBBLE_COST_COUNTS, pebble_step_cost, pebble_step_ok};

#[test]
fn pebble_step_cost_at_100_500_and_2000() {
    for count in PEBBLE_COST_COUNTS {
        let report = pebble_step_cost(count, 8).unwrap_or_else(|err| panic!("{count}: {err}"));
        let printed = report.count;
        let p50_ms = report.p50_ms;
        let p95_ms = report.p95_ms;
        println!("beach-lab pebble count={printed} p50_ms={p50_ms:.4} ms p95_ms={p95_ms:.4} ms");
        assert!(pebble_step_ok(&report), "{report:?}");
        assert_eq!(report.asleep_at_spawn, count);
        assert_eq!(report.awake_after_impulse, count);
    }
}
