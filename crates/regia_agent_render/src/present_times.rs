// SPDX-License-Identifier: MPL-2.0
//! `render.present_times`: the primary window's present timestamps, their source, the refresh
//! period and the next-present estimate (book/agents/present-timing.md, ADR-14604).

use std::time::Instant;

use regia_app::prelude::*;
use regia_render::present_timing::{PresentStamp, PresentTimes};
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// Milliseconds from `from` to `to`, negative when `to` is earlier.
fn signed_ms(from: Instant, to: Instant) -> f64 {
    match to.checked_duration_since(from) {
        Some(ahead) => ahead.as_secs_f64() * 1000.0,
        None => -(from.saturating_duration_since(to).as_secs_f64() * 1000.0),
    }
}

fn stamp_json(stamp: PresentStamp, previous: Option<PresentStamp>, now: Instant) -> Value {
    json!({
        "frame": stamp.frame,
        "source": stamp.source.as_str(),
        "age_ms": signed_ms(stamp.at, now),
        "interval_ms": previous.map(|p| signed_ms(p.at, stamp.at)),
    })
}

/// `render.present_times`: reads [`PresentTimes`] without draining it (the host's
/// `PresentTimes::take` still sees every stamp). `present: false` without the renderer.
#[doc(hidden)]
pub fn get(world: &mut World) -> Result<Value, RpcError> {
    let Some(times) = world.get_resource::<PresentTimes>() else {
        return Ok(json!({ "present": false }));
    };
    let now = Instant::now();
    let mut previous = None;
    let stamps: Vec<Value> = times
        .recent()
        .map(|stamp| {
            let value = stamp_json(stamp, previous, now);
            previous = Some(stamp);
            value
        })
        .collect();
    let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
    Ok(json!({
        "present": true,
        "source": times.source().map(|s| s.as_str()),
        "driver_timing": times.driver_timing_active(),
        "refresh_period_ms": times.refresh_period().map(ms),
        "refresh_period_source": times.refresh_period_source().map(|s| s.as_str()),
        "next_present_in_ms": times.next_present_estimate(now).map(|at| signed_ms(now, at)),
        "mean_interval_ms": times.mean_interval().map(ms),
        "presents": times.presents(),
        "recorded": times.recorded(),
        "pending": times.pending_len(),
        "overflowed": times.overflowed(),
        "out_of_order": times.out_of_order(),
        "unreported": times.unreported(),
        "stamps": stamps,
    }))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use regia_render::present_timing::PresentTimeSource;

    use super::*;

    #[test]
    fn absent_without_the_renderer() {
        let mut world = World::new();
        assert_eq!(get(&mut world).ok(), Some(json!({ "present": false })));
    }

    #[test]
    fn reports_cpu_stamps_without_draining_them() {
        let mut world = World::new();
        let mut times = PresentTimes::default();
        let base = Instant::now();
        for frame in 0..3 {
            times.record(PresentStamp {
                frame: 10 + frame,
                at: base + Duration::from_millis(16 * frame),
                source: PresentTimeSource::Cpu,
            });
        }
        times.set_monitor_refresh_period(Some(Duration::from_millis(16)));
        world.insert_resource(times);
        let Ok(got) = get(&mut world) else {
            panic!("render.present_times failed");
        };
        assert_eq!(got["present"], true);
        assert_eq!(got["source"], "cpu");
        assert_eq!(got["driver_timing"], false);
        assert_eq!(got["refresh_period_ms"], 16.0);
        assert_eq!(got["refresh_period_source"], "monitor");
        assert_eq!(got["recorded"], 3);
        assert_eq!(got["pending"], 3, "the agent read leaves the stamps for take");
        assert_eq!(got["mean_interval_ms"], 16.0);
        let stamps = got["stamps"].as_array().map(Vec::as_slice).unwrap_or_default();
        assert_eq!(stamps.len(), 3);
        assert_eq!(stamps[0]["frame"], 10);
        assert!(stamps[0]["interval_ms"].is_null());
        assert_eq!(stamps[2]["interval_ms"], 16.0);
        assert!(got["next_present_in_ms"].as_f64().is_some_and(|ms| ms >= 0.0));
        assert_eq!(world.resource_mut::<PresentTimes>().take().len(), 3);
    }
}
