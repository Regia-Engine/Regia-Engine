// SPDX-License-Identifier: MPL-2.0
//! The schedule executor on the agent protocol (ADR-4933, book `agents/schedule-executor.md`):
//! `executor.get` reports which executor the schedules run on, `executor.set` asks for another one
//! (`multi_threaded`, `single_threaded`, or `deterministic_parallel`, ADR-16078, book
//! `agents/deterministic-parallel.md`). Desktop apps start on `deterministic_parallel` (ADR-16525).
//! The app installs a change before the next frame's first schedule.

use regia_app::prelude::*;
use regia_app::{ScheduleExecutor, ScheduleExecutorSetting};
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// The `deterministic_parallel` block: thread setting, per-schedule plans and refused schedules.
fn deterministic_json(s: &ScheduleExecutorSetting) -> Value {
    let schedules: Vec<Value> = s
        .deterministic_schedules()
        .into_iter()
        .map(|r| {
            json!({
                "schedule": r.schedule,
                "mode": r.status.mode.as_str(),
                "systems": r.status.systems,
                "waves": r.status.waves,
                "widest_wave": r.status.widest_wave,
                "pool_systems": r.status.pool_systems,
                "work_us": r.status.work_ns / 1_000,
                "wait_us": r.status.wait_ns / 1_000,
                "commit_us": r.status.commit_ns / 1_000,
                "parallel_jobs": r.status.parallel_jobs,
            })
        })
        .collect();
    let jobs: Vec<Value> = s
        .deterministic_jobs()
        .into_iter()
        .map(|job| {
            json!({
                "schedule": job.schedule,
                "name": job.name,
                "work_us": job.work_ns / 1_000,
                "wait_us": job.wait_ns / 1_000,
                "pooled": job.pooled,
            })
        })
        .collect();
    let rejected: Vec<Value> = s
        .deterministic_rejections()
        .into_iter()
        .map(|r| {
            json!({
                "schedule": r.schedule,
                "reason": r.reason,
                "pairs": r.pairs.iter().map(|pair| json!({
                    "a": pair.a,
                    "b": pair.b,
                    "conflicts": pair.conflicts,
                    "exclusive": pair.exclusive,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "threads": s.deterministic_threads,
        "applied_threads": s.applied_deterministic_threads(),
        "schedules": schedules,
        "jobs": jobs,
        "rejected": rejected,
    })
}

fn executor_json(world: &World) -> Value {
    let default = ScheduleExecutor::resolved_default();
    match world.get_resource::<ScheduleExecutorSetting>() {
        Some(s) => json!({
            "executor": s.applied().as_str(),
            "requested": s.requested.as_str(),
            "pending": s.pending(),
            "platform_default": default.as_str(),
            "switched_schedules": s.switched_schedules(),
            "switches": s.switches(),
            "deterministic_parallel": deterministic_json(s),
        }),
        None => json!({
            "executor": ScheduleExecutor::MultiThreaded.as_str(),
            "requested": ScheduleExecutor::MultiThreaded.as_str(),
            "pending": false,
            "platform_default": default.as_str(),
            "switched_schedules": 0,
            "switches": 0,
            "deterministic_parallel": json!({
                "threads": 0, "applied_threads": 0, "schedules": [], "jobs": [], "rejected": [],
            }),
        }),
    }
}

/// `executor.get`.
#[doc(hidden)]
pub fn executor_get(world: &mut World) -> Result<Value, RpcError> {
    Ok(executor_json(world))
}

/// Executor names `executor.set` accepts, for error messages.
const NAMES: &str = "multi_threaded | single_threaded | deterministic_parallel | default";

/// Largest `threads` `executor.set` accepts.
const MAX_THREADS: u64 = 256;

/// `executor.set`: `executor` is `multi_threaded`, `single_threaded`, `deterministic_parallel` or
/// `default` ([`ScheduleExecutor::resolved_default`]). The optional `threads` sets the deterministic
/// executor's width. `default` with no `threads` restores [`ScheduleExecutor::desktop_deterministic_threads`].
#[doc(hidden)]
pub fn executor_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = params
        .get("executor")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params(format!("`executor` is required: {NAMES}")))?;
    let kind = if name == "default" {
        ScheduleExecutor::resolved_default()
    } else {
        ScheduleExecutor::parse(name)
            .ok_or_else(|| RpcError::invalid_params(format!("unknown executor {name:?}: {NAMES}")))?
    };
    let restore_desktop_threads = name == "default";
    let threads = match params.get("threads") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64() {
            Some(n) if n <= MAX_THREADS => usize::try_from(n).ok(),
            _ => None,
        }
        .map(Some)
        .ok_or_else(|| {
            RpcError::invalid_params(format!(
                "`threads` is an integer 0..={MAX_THREADS} (0 = the compute pool, 1 = the calling thread only)"
            ))
        })?,
    };
    {
        let mut setting = world.get_resource_or_insert_with(ScheduleExecutorSetting::default);
        setting.requested = kind;
        if let Some(threads) = threads {
            setting.deterministic_threads = threads;
        } else if restore_desktop_threads {
            setting.deterministic_threads = ScheduleExecutor::desktop_deterministic_threads();
        }
    }
    Ok(executor_json(world))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        let mut app = App::new();
        app.add_systems(Update, || {});
        app
    }

    #[test]
    fn set_switches_every_schedule_on_the_next_update() {
        let mut app = app();
        app.set_schedule_executor(ScheduleExecutor::MultiThreaded);
        app.update();
        let r = executor_set(app.world_mut(), &json!({ "executor": "single_threaded" })).expect("answers");
        assert_eq!(r["requested"], "single_threaded");
        assert_eq!(r["pending"], true);
        app.update();
        let r = executor_get(app.world_mut()).expect("answers");
        assert_eq!(r["executor"], "single_threaded");
        assert_eq!(r["pending"], false);
        assert_eq!(r["switches"], 1);
        assert!(r["switched_schedules"].as_u64().expect("a count") > 5, "{r}");
        // Back to multi-threaded, and `default` names the platform default.
        executor_set(app.world_mut(), &json!({ "executor": "multi_threaded" })).expect("answers");
        app.update();
        assert_eq!(
            executor_get(app.world_mut()).expect("answers")["executor"],
            "multi_threaded"
        );
        let r = executor_set(app.world_mut(), &json!({ "executor": "default" })).expect("answers");
        assert_eq!(r["requested"], ScheduleExecutor::resolved_default().as_str());
        assert_eq!(
            r["deterministic_parallel"]["threads"].as_u64(),
            Some(u64::try_from(ScheduleExecutor::desktop_deterministic_threads()).unwrap_or(0))
        );
    }

    #[test]
    fn set_rejects_unknown_and_missing_names() {
        let mut app = app();
        for params in [
            json!({}),
            json!({ "executor": "parallel" }),
            json!({ "executor": 3 }),
            json!({ "executor": "deterministic_parallel", "threads": -1 }),
            json!({ "executor": "deterministic_parallel", "threads": 1000 }),
            json!({ "executor": "deterministic_parallel", "threads": "4" }),
        ] {
            let err = executor_set(app.world_mut(), &params).expect_err("rejected");
            assert_eq!(err.code, crate::protocol::INVALID_PARAMS, "{params}");
        }
    }

    #[test]
    fn deterministic_parallel_installs_and_reports_plans() {
        let mut app = app();
        app.update();
        let current = app
            .world()
            .resource::<ScheduleExecutorSetting>()
            .applied_deterministic_threads();
        let threads = if current == 2 { 3 } else { 2 };
        let r = executor_set(
            app.world_mut(),
            &json!({ "executor": "deterministic_parallel", "threads": threads }),
        )
        .expect("answers");
        assert_eq!(r["requested"], "deterministic_parallel");
        assert_eq!(r["pending"], true);
        assert_eq!(r["deterministic_parallel"]["threads"], threads);
        app.update();
        app.update();
        let r = executor_get(app.world_mut()).expect("answers");
        assert_eq!(r["executor"], "deterministic_parallel", "{r}");
        assert_eq!(r["pending"], false);
        let det = &r["deterministic_parallel"];
        assert_eq!(det["applied_threads"], 2);
        let schedules = det["schedules"].as_array().expect("a list");
        let update = schedules
            .iter()
            .find(|s| s["schedule"] == "Update")
            .unwrap_or_else(|| panic!("Update is listed: {r}"));
        assert_eq!(update["mode"], "parallel", "{r}");
        assert!(update.get("work_us").is_some(), "{r}");
        assert!(update.get("parallel_jobs").is_some(), "{r}");
        assert!(det["jobs"].is_array(), "{r}");
        // A thread change alone is a pending request too.
        let r = executor_set(
            app.world_mut(),
            &json!({ "executor": "deterministic_parallel", "threads": 1 }),
        )
        .expect("answers");
        assert_eq!(r["pending"], true);
        app.update();
        let r = executor_get(app.world_mut()).expect("answers");
        assert_eq!(r["deterministic_parallel"]["applied_threads"], 1);
    }

    #[test]
    fn deterministic_parallel_lists_refused_schedules_with_their_pairs() {
        #[derive(Resource, Default)]
        struct Shared(u32);
        fn bump_a(mut s: ResMut<Shared>) {
            s.0 += 1;
        }
        fn bump_b(mut s: ResMut<Shared>) {
            s.0 *= 2;
        }
        let mut app = App::new();
        app.init_resource::<Shared>();
        app.add_systems(Update, (bump_a, bump_b));
        executor_set(app.world_mut(), &json!({ "executor": "deterministic_parallel" })).expect("answers");
        app.update();
        let r = executor_get(app.world_mut()).expect("answers");
        let rejected = r["deterministic_parallel"]["rejected"]
            .as_array()
            .expect("a list");
        let update = rejected
            .iter()
            .find(|s| s["schedule"] == "Update")
            .unwrap_or_else(|| panic!("Update is refused: {r}"));
        assert_eq!(update["reason"], "ambiguous");
        let pairs = update["pairs"].as_array().expect("pairs");
        assert_eq!(pairs.len(), 1, "{r}");
        assert_eq!(pairs[0]["a"], "bump_a");
        assert_eq!(pairs[0]["b"], "bump_b");
        assert_eq!(pairs[0]["exclusive"], false);
        let conflicts = pairs[0]["conflicts"].as_array().expect("conflicts");
        assert!(
            conflicts
                .iter()
                .any(|c| c.as_str().is_some_and(|s| s.contains("Shared"))),
            "{r}"
        );
    }
}
