// SPDX-License-Identifier: MPL-2.0
//! The 60 Hz frame count of the effect clocks (fire lights, debris, entry streaks), taken from
//! gameplay time, so that a second of an effect is a gameplay second at every update rate.

use std::time::Duration;

/// Effect frames in a gameplay second.
const FRAMES_PER_SECOND: u128 = 60;

/// Added to a time before it is cut to whole frames. A step of a sixtieth of a second is not a whole
/// number of nanoseconds; without this, a run at 60 updates a second would start with an empty frame.
const ROUNDING: Duration = Duration::from_micros(500);

/// Whole effect frames in `elapsed` gameplay time.
fn frames_in(elapsed: Duration) -> u128 {
    elapsed.saturating_add(ROUNDING).as_nanos() * FRAMES_PER_SECOND / 1_000_000_000
}

/// How many effect frames this update adds. None while gameplay time stands still: a pause, a
/// suspended app or a zero time scale. A world without [`regia_app::Time`] takes one per update.
///
/// The count comes from the total time and not from a kept remainder, so the clocks agree with each
/// other and a restored [`regia_app::Time`] needs nothing beside it.
pub(crate) fn frames_this_update(time: Option<&regia_app::Time>) -> u64 {
    let Some(time) = time else { return 1 };
    let before = time.elapsed().saturating_sub(time.delta());
    u64::try_from(frames_in(time.elapsed()) - frames_in(before)).unwrap_or(u64::MAX)
}

/// Runs `system` in `world` for `updates` updates of `1 / hz` seconds each.
#[cfg(test)]
pub(crate) fn run_at<M>(
    world: &mut regia_ecs::prelude::World,
    system: impl regia_ecs::prelude::IntoScheduleConfigs<regia_ecs::ecs::system::ScheduleSystem, M>,
    updates: u32,
    hz: f64,
) {
    let mut schedule = regia_ecs::prelude::Schedule::default();
    schedule.add_systems(system);
    for _ in 0..updates {
        world
            .resource_mut::<regia_app::Time>()
            .advance(Duration::from_secs_f64(1.0 / hz));
        schedule.run(world);
    }
}

/// The ways gameplay time stands still while updates run.
#[cfg(test)]
pub(crate) fn held_times() -> [regia_app::Time; 3] {
    let mut paused = regia_app::Time::default();
    paused.paused = true;
    let mut suspended = regia_app::Time::default();
    suspended.set_suspended(true);
    let mut stopped = regia_app::Time::default();
    stopped.time_scale = 0.0;
    [paused, suspended, stopped]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_at_60_updates_a_second_adds_one_frame_each() {
        for step in [
            Duration::from_secs(1) / 60,
            Duration::from_secs_f32(1.0 / 60.0),
            Duration::from_secs_f64(1.0 / 60.0),
        ] {
            let mut time = regia_app::Time::default();
            for update in 0..100_000 {
                time.advance(step);
                assert_eq!(frames_this_update(Some(&time)), 1, "update {update} of {step:?}");
            }
        }
    }
}
