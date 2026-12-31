// SPDX-License-Identifier: MPL-2.0
//! Present timing's CPU timeline, estimate and bounds (ADR-14604).

use super::*;

fn cpu(frame: u64, at: Instant) -> PresentStamp {
    PresentStamp {
        frame,
        at,
        source: PresentTimeSource::Cpu,
    }
}

#[test]
fn take_drains_monotonic_cpu_stamps_in_order() {
    let base = Instant::now();
    let mut times = PresentTimes::default();
    assert_eq!(times.source(), None, "no stamp yet");
    for frame in 0..5 {
        assert!(times.record(cpu(frame, base + Duration::from_millis(16 * frame))));
    }
    let stamps = times.take();
    assert_eq!(stamps.len(), 5);
    assert!(
        stamps
            .windows(2)
            .all(|w| w[0].at <= w[1].at && w[0].frame < w[1].frame)
    );
    assert!(stamps.iter().all(|s| s.source == PresentTimeSource::Cpu));
    assert_eq!(times.source(), Some(PresentTimeSource::Cpu));
    assert!(times.take().is_empty(), "take drains");
    assert_eq!(times.recent().len(), 5, "recent survives take");
    assert_eq!(times.recorded(), 5);
}

#[test]
fn an_earlier_stamp_is_dropped_and_counted() {
    let base = Instant::now() + Duration::from_secs(1);
    let mut times = PresentTimes::default();
    assert!(times.record(cpu(1, base)));
    assert!(!times.record(cpu(2, base - Duration::from_millis(1))));
    assert!(times.record(cpu(3, base)), "an equal time keeps the order");
    assert_eq!(times.out_of_order(), 1);
    assert_eq!(times.take().iter().map(|s| s.frame).collect::<Vec<_>>(), [1, 3]);
}

#[test]
fn undrained_stamps_are_bounded() {
    let base = Instant::now();
    let mut times = PresentTimes::default();
    let total = PENDING_CAPACITY as u64 + 10;
    for frame in 0..total {
        times.record(cpu(frame, base + Duration::from_micros(frame)));
    }
    assert_eq!(times.pending_len(), PENDING_CAPACITY);
    assert_eq!(times.overflowed(), 10);
    assert_eq!(times.recent().len(), RECENT_CAPACITY);
    assert_eq!(
        times.take().first().map(|s| s.frame),
        Some(10),
        "the oldest went first"
    );
}

#[test]
fn the_next_present_is_the_first_refresh_not_before_now() {
    let last = Instant::now();
    let period = Duration::from_micros(16_667);
    let at = |d: Duration| estimate_next_present(last, period, last + d);
    assert_eq!(
        at(Duration::ZERO),
        Some(last + period),
        "the refresh after the last present"
    );
    assert_eq!(at(Duration::from_millis(5)), Some(last + period));
    assert_eq!(
        at(period),
        Some(last + period),
        "now on a refresh is that refresh"
    );
    assert_eq!(
        at(period + Duration::from_nanos(1)),
        Some(last + period * 2),
        "a missed refresh moves on"
    );
    assert_eq!(at(Duration::from_millis(100)), Some(last + period * 6));
    assert_eq!(estimate_next_present(last, Duration::ZERO, last), None);
    // `now` before `last` (a driver stamp a little ahead of the CPU read).
    assert_eq!(
        estimate_next_present(last + period, period, last),
        Some(last + period * 2)
    );
}

#[test]
fn the_driver_period_wins_over_the_monitor_mode() {
    let mut times = PresentTimes::default();
    assert_eq!(times.refresh_period(), None);
    assert_eq!(
        times.next_present_estimate(Instant::now()),
        None,
        "no stamp, no period"
    );
    times.set_monitor_refresh_period(Some(Duration::from_nanos(16_683_350)));
    assert_eq!(times.refresh_period_source(), Some(RefreshPeriodSource::Monitor));
    times.driver_period = Some(Duration::from_nanos(16_666_666));
    assert_eq!(times.refresh_period(), Some(Duration::from_nanos(16_666_666)));
    assert_eq!(times.refresh_period_source(), Some(RefreshPeriodSource::Driver));
    times.driver_period = None;
    times.set_monitor_refresh_period(Some(Duration::ZERO));
    assert_eq!(times.refresh_period(), None, "a zero period is no period");

    let last = Instant::now();
    times.set_monitor_refresh_period(Some(Duration::from_millis(10)));
    times.record(cpu(0, last));
    assert_eq!(
        times.next_present_estimate(last + Duration::from_millis(25)),
        Some(last + Duration::from_millis(30))
    );
}

#[test]
fn a_replaced_surface_drops_the_driver_period_and_keeps_the_stamps() {
    let mut times = PresentTimes::default();
    times.set_monitor_refresh_period(Some(Duration::from_nanos(16_683_350)));
    times.driver_period = Some(Duration::from_nanos(16_666_666));
    let at = Instant::now();
    times.record(cpu(0, at));
    times.surface_replaced();
    assert_eq!(times.refresh_period_source(), Some(RefreshPeriodSource::Monitor));
    assert_eq!(times.refresh_period(), Some(Duration::from_nanos(16_683_350)));
    assert!(!times.driver_timing_active());
    assert_eq!(
        times.last(),
        Some(cpu(0, at)),
        "stamps are the window's, not the swapchain's"
    );
    assert_eq!(times.pending_len(), 1);
}

#[test]
fn mean_interval_spans_the_recent_stamps() {
    let base = Instant::now();
    let mut times = PresentTimes::default();
    times.record(cpu(0, base));
    assert_eq!(times.mean_interval(), None);
    for frame in 1..=4 {
        times.record(cpu(frame, base + Duration::from_millis(10 * frame)));
    }
    assert_eq!(times.mean_interval(), Some(Duration::from_millis(10)));
}

#[test]
fn cpu_can_be_forced_by_environment_value() {
    assert!(cpu_forced(Some("cpu")));
    assert!(cpu_forced(Some(" CPU\n")));
    assert!(!cpu_forced(Some("driver")));
    assert!(!cpu_forced(None));
}

#[test]
fn source_names_are_lowercase() {
    assert_eq!(PresentTimeSource::Cpu.as_str(), "cpu");
    assert_eq!(PresentTimeSource::Vulkan.as_str(), "vulkan");
    assert_eq!(RefreshPeriodSource::Driver.as_str(), "driver");
    assert_eq!(RefreshPeriodSource::Monitor.as_str(), "monitor");
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "android"))]
#[test]
fn driver_times_are_placed_on_the_instant_timeline() {
    let now = Instant::now() + Duration::from_secs(10);
    let now_ns = 50_000_000_000;
    assert_eq!(
        vulkan::to_instant(now_ns - 4_000_000, now_ns, now),
        Some(now - Duration::from_millis(4))
    );
    assert_eq!(
        vulkan::to_instant(now_ns + 1_000, now_ns, now),
        Some(now + Duration::from_micros(1))
    );
    assert_eq!(
        vulkan::to_instant(now_ns - 3_000_000_000, now_ns, now),
        None,
        "another clock domain"
    );
    assert_eq!(vulkan::to_instant(now_ns + 3_000_000_000, now_ns, now), None);
    let clock = crate::platform::monotonic_clock_ns();
    assert!(clock.is_some_and(|ns| ns > 0), "CLOCK_MONOTONIC reads");
}
