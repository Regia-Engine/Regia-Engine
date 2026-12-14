// SPDX-License-Identifier: MPL-2.0
//! Browser foundation fixture: real App schedules, fixed steps, scoped work and a yielded task.
//! This is a CPU/runtime smoke fixture, not a rendered game or golden-image comparison.

use regia_app::prelude::*;

#[derive(Resource, Default)]
struct Counts {
    update: u32,
    fixed: u32,
}

fn probe(frames: u32) -> [u32; 4] {
    let mut app = App::new();
    let step = FixedTime::default().step();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(step));
    app.init_resource::<Counts>();
    app.add_systems(Update, |mut counts: ResMut<Counts>| counts.update += 1);
    app.add_systems(FixedUpdate, |mut counts: ResMut<Counts>| counts.fixed += 1);
    for _ in 0..frames {
        app.update();
    }
    let borrowed = [1u32, 2, 3];
    let results = regia_core::tasks::scope(|scope| {
        for &value in &borrowed {
            scope.spawn(async move { value });
        }
    });
    let counts = app.world().resource::<Counts>();
    [
        app.world().resource::<Time>().frame_count() as u32,
        counts.update,
        counts.fixed,
        results.into_iter().sum(),
    ]
}

/// Runs a bounded number of real ECS frames and awaits a cooperative browser task.
/// The returned counters are frame/update/fixed counts, a borrowed-scope sum and task output.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn run_browser_frames(frames: u32) -> Result<Vec<u32>, wasm_bindgen::JsValue> {
    if !(1..=10_000).contains(&frames) {
        return Err(wasm_bindgen::JsValue::from_str("bad_frame_count"));
    }
    let profiler = regia_core::profiling::FrameProfiler::new();
    let _log = regia_core::log::init(regia_core::log::LogConfig {
        profiler: Some(profiler),
        ..Default::default()
    })
    .map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))?;
    let task = regia_core::tasks::spawn(async { 42u32 });
    let completed = task.await;
    let mut results = probe(frames).to_vec();
    results.push(completed);
    Ok(results)
}

/// Verifies the fixture's counters and argument refusals in Rust, returning a native-driver result.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn verify_browser_frames() -> Result<String, wasm_bindgen::JsValue> {
    for frames in [0, 10_001] {
        match run_browser_frames(frames).await {
            Err(error) if error.as_string().as_deref() == Some("bad_frame_count") => {}
            _ => {
                return Err(wasm_bindgen::JsValue::from_str(
                    "browser_foundation_refusal_mismatch",
                ));
            }
        }
    }
    let counts = run_browser_frames(120).await?;
    if counts.as_slice() != [120, 120, 120, 6, 42] {
        return Err(wasm_bindgen::JsValue::from_str(&format!(
            "browser_foundation_mismatch: {counts:?}"
        )));
    }
    Ok(format!(
        "ok:{}",
        counts
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
    ))
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    println!("{:?}", probe(120));
}

#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_fixture_runs_the_same_fixed_frame_contract() {
        assert_eq!(probe(120), [120, 120, 120, 6]);
    }
}
