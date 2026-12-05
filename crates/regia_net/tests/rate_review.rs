// SPDX-License-Identifier: MPL-2.0
//! Regression tests of ADR-10867 and ADR-10889.

use regia_net::cc::{RateConfig, RateController};

/// ADR-10867 promises that a stated minimum is where the controller starts too, with only
/// the project maximum taking precedence. Combining it with the opt-in first flight must
/// preserve that promise, including before any feedback has arrived.
#[test]
fn a_stated_minimum_also_holds_during_the_first_flight() {
    let minimum = 100_000;
    for cap in [0, 60_000, 200_000] {
        let config = RateConfig {
            first_flight: true,
            min_target_bytes_per_second: minimum,
            max_bytes_per_second: cap,
            ..RateConfig::default()
        };
        let expected = if cap == 0 { minimum } else { minimum.min(cap) };
        let controller = RateController::new(config);
        assert!(controller.first_flight());
        assert!(
            controller.target_bytes_per_second() >= expected,
            "minimum {minimum}, cap {cap}: the first flight targets only {} bytes/s",
            controller.target_bytes_per_second()
        );
    }
}

/// A project maximum may take precedence over the stated minimum, but clearing that
/// maximum must restore the minimum immediately, without requiring another ack round.
#[test]
fn lifting_a_project_cap_restores_the_stated_minimum() {
    let minimum = 100_000;
    let mut controller = RateController::new(RateConfig {
        min_target_bytes_per_second: minimum,
        max_bytes_per_second: 60_000,
        ..RateConfig::default()
    });
    assert_eq!(controller.target_bytes_per_second(), 60_000);
    controller.set_max_bytes_per_second(0);
    assert!(
        controller.target_bytes_per_second() >= minimum,
        "the cap is gone but the target remains {} bytes/s, under the stated minimum {minimum}",
        controller.target_bytes_per_second()
    );
}
