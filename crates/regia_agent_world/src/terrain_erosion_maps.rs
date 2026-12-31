// SPDX-License-Identifier: MPL-2.0
//! `terrain.erode_grid` and `terrain.erode_thermal_aniso` (ADR-15404).
//!
//! Both build the synthetic heightfield `terrain.build_report` uses (`synthetic_mountains` from
//! `resolution`, `seed`, `world_width` and `height_scale`), run one erosion pass with the memory
//! check of the named platform class, and save the flow, deposit and wear maps as 16-bit
//! grayscale mask PNGs under `out_dir` (project-relative). The paths they return are the asset
//! names the biome `Mask(asset, channel, min)` filter and the `in.mask` node read. A plan over
//! the budget is refused with `limit_exceeded` before the heightfield is allocated.

use regia_app::prelude::*;
use regia_terrain::erosion_maps::{
    AnisoThermalParams, ErosionMap, ErosionRun, GridErosionParams, grid_erode_checked,
    grid_erosion_peak_bytes, quantize_mask, thermal_aniso_peak_bytes, thermal_erode_aniso_checked,
};
use regia_terrain::synthetic_mountains;
use serde_json::{Value, json};

use crate::jobs::JobRegistry;
use crate::protocol::RpcError;
use crate::terrain_bake::{
    limit_exceeded, map_bake, opt_f32, opt_u32, platform_of, report_json, required_u32,
};

/// The source heightfield of a call.
struct Source {
    resolution: u32,
    seed: u64,
    world_width: f32,
    height_scale: f32,
}

fn source_of(params: &Value) -> Result<Source, RpcError> {
    let resolution = required_u32(params, "resolution")?;
    if !(3..=65_535).contains(&resolution) {
        return Err(RpcError::invalid_params("`resolution` must be in 3..=65535"));
    }
    let world_width = opt_f32(params, "world_width")?.unwrap_or(1_000.0);
    if !world_width.is_finite() || world_width <= 0.0 {
        return Err(RpcError::invalid_params(
            "`world_width` must be finite and positive",
        ));
    }
    let height_scale = opt_f32(params, "height_scale")?.unwrap_or(100.0);
    if !height_scale.is_finite() {
        return Err(RpcError::invalid_params("`height_scale` must be finite"));
    }
    Ok(Source {
        resolution,
        seed: crate::params::opt_u64(params, "seed")?.unwrap_or(1),
        world_width,
        height_scale,
    })
}

/// `out_dir` and `name`, checked before any work so a bad path costs nothing.
fn targets(world: &World, params: &Value, default_name: &str) -> Result<Vec<(ErosionMap, String)>, RpcError> {
    let dir = crate::params::opt_str(params, "out_dir")?.unwrap_or("terrain/erosion");
    let name = crate::params::opt_str(params, "name")?.unwrap_or(default_name);
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(RpcError::invalid_params(
            "`name` must be non-empty ASCII letters, digits, `_` or `-`",
        ));
    }
    if !dir.is_empty() {
        crate::req_path::project_path(world, "out_dir", dir)?;
    }
    let dir = dir.trim_end_matches('/');
    let mut out = Vec::with_capacity(3);
    for map in ErosionMap::ALL {
        let rel = if dir.is_empty() {
            format!("{name}_{}.png", map.id())
        } else {
            format!("{dir}/{name}_{}.png", map.id())
        };
        crate::req_path::project_path(world, "out_dir", &rel)?;
        out.push((map, rel));
    }
    Ok(out)
}

fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    static NEXT_TEMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = NEXT_TEMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("png.tmp{}-{serial}", std::process::id()));
    // ADR-10066: a symlink planted at the temp name is unlinked, never written through.
    crate::req_path::write_new_temp(&tmp, bytes)?;
    let result = crate::confined_fs::rename(&tmp, path);
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn write_failed(rel: &str, e: &std::io::Error) -> RpcError {
    RpcError::new(
        crate::protocol::INTERNAL_ERROR,
        "erosion_write_failed",
        format!("could not write `{rel}`: {e}"),
        "check that out_dir is writable",
    )
}

/// Saves the three maps and builds the result.
fn finish(
    world: &World,
    run: &ErosionRun,
    targets: &[(ErosionMap, String)],
    platform: &str,
    budget: u64,
) -> Result<Value, RpcError> {
    let mut maps = Vec::with_capacity(targets.len());
    for (map, rel) in targets {
        let q = quantize_mask(run.maps.get(*map), run.maps.size, map.curve()).map_err(map_bake)?;
        let png = q.encode_png().map_err(map_bake)?;
        let path = crate::req_path::project_path(world, "out_dir", rel)?;
        write_atomic(&path, &png).map_err(|e| write_failed(rel, &e))?;
        maps.push(json!({
            "map": map.id(),
            "asset": rel,
            "width": q.size[0],
            "height": q.size[1],
            "scale": q.scale,
            "curve": match map.curve() {
                regia_terrain::MaskCurve::Linear => "linear",
                regia_terrain::MaskCurve::Sqrt => "sqrt",
                regia_terrain::MaskCurve::Square => "square",
            },
            "content_hash": blake3::hash(&png).to_hex().to_string(),
        }));
    }
    Ok(json!({
        "maps": maps,
        "report": report_json(&run.report, platform, budget),
    }))
}

/// Refuses before the source heightfield is allocated: the source grid is counted in `estimate`.
fn precheck(estimate: u64, budget: u64) -> Result<(), RpcError> {
    if estimate > budget {
        return Err(limit_exceeded(estimate, budget));
    }
    Ok(())
}

/// Runs one bounded bake off the protocol thread. A single active job keeps concurrent calls
/// from multiplying the memory budget or writing the same mask paths at once.
fn start_job(
    world: &mut World,
    work: impl FnOnce() -> Result<Value, RpcError> + Send + 'static,
) -> Result<Value, RpcError> {
    let mut registry = world.get_resource_or_insert_with::<JobRegistry>(Default::default);
    if let Some(job) = registry.running("erosion") {
        return Err(RpcError::new(
            crate::protocol::INVALID_PARAMS,
            "erosion_busy",
            format!("{job} is still running"),
            "poll agent.job_status before starting another erosion pass",
        ));
    }
    let (job, handle) = registry.start("erosion", "Terrain erosion maps", false);
    let worker_handle = handle.clone();
    let worker = std::thread::Builder::new()
        .name("terrain-erosion".into())
        .spawn(move || {
            worker_handle.progress(Some(0.0), "eroding terrain and encoding masks");
            match work() {
                Ok(result) => worker_handle.finish_as(result, false),
                Err(error) => {
                    let code = error
                        .data
                        .as_ref()
                        .and_then(|d| d.get("code"))
                        .and_then(Value::as_str);
                    let reason = code.filter(|s| {
                        s.bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                    });
                    worker_handle.fail(reason.unwrap_or("erosion_failed"), error.message);
                }
            }
        });
    match worker {
        Ok(worker) => {
            #[cfg(any(test, feature = "test-support"))]
            world.insert_resource(TestWorker(worker));
            #[cfg(not(any(test, feature = "test-support")))]
            drop(worker);
        }
        Err(error) => handle.fail("erosion_spawn_failed", error.to_string()),
    }
    Ok(json!({"job": job}))
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
#[derive(Resource)]
pub struct TestWorker(pub std::thread::JoinHandle<()>);

/// The worker needs only the project root for repeated path validation before publishing.
fn worker_world(root: std::path::PathBuf) -> World {
    let mut world = World::new();
    world.insert_resource(crate::AgentSettings {
        project_dir: Some(root),
    });
    world
}

fn grid_params(params: &Value) -> Result<GridErosionParams, RpcError> {
    let d = GridErosionParams::default();
    Ok(GridErosionParams {
        iterations: opt_u32(params, "iterations")?.unwrap_or(d.iterations),
        dt: opt_f32(params, "dt")?.unwrap_or(d.dt),
        rain: opt_f32(params, "rain")?.unwrap_or(d.rain),
        rain_jitter: opt_f32(params, "rain_jitter")?.unwrap_or(d.rain_jitter),
        capacity: opt_f32(params, "capacity")?.unwrap_or(d.capacity),
        min_tilt: opt_f32(params, "min_tilt")?.unwrap_or(d.min_tilt),
        erode_rate: opt_f32(params, "erode_rate")?.unwrap_or(d.erode_rate),
        deposit_rate: opt_f32(params, "deposit_rate")?.unwrap_or(d.deposit_rate),
        evaporate: opt_f32(params, "evaporate")?.unwrap_or(d.evaporate),
        ..d
    })
}

/// `terrain.erode_grid`: pipe-model hydraulic erosion of the synthetic heightfield.
#[doc(hidden)]
pub fn erode_grid(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (_class, budget, platform) = platform_of(params)?;
    let src = source_of(params)?;
    let targets = targets(world, params, "grid")?;
    let n = src.resolution;
    let mut p = grid_params(params)?;
    p.cell_m = src.world_width / (n - 1) as f32;
    p.pipe_area = p.cell_m * p.cell_m;
    p.validate().map_err(map_bake)?;
    precheck(grid_erosion_peak_bytes([n, n]), budget)?;
    let root = crate::req_path::project_root(world);
    start_job(world, move || {
        let mut heights = synthetic_mountains(n, src.world_width, src.height_scale, src.seed);
        let run = grid_erode_checked(&mut heights, [n, n], &p, src.seed, budget).map_err(map_bake)?;
        finish(&worker_world(root), &run, &targets, platform, budget)
    })
}

/// `terrain.erode_thermal_aniso`: talus slumping with a strata dip on the synthetic heightfield.
#[doc(hidden)]
pub fn erode_thermal_aniso(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (_class, budget, platform) = platform_of(params)?;
    let src = source_of(params)?;
    let targets = targets(world, params, "thermal_aniso")?;
    let n = src.resolution;
    let dip = match crate::params::opt_array(params, "dip")? {
        None => [1.0, 0.0],
        Some(list) => {
            let v: Vec<f32> = list.iter().filter_map(Value::as_f64).map(|x| x as f32).collect();
            if list.len() != 2 || v.len() != 2 {
                return Err(RpcError::invalid_params("`dip` must be two numbers [x, z]"));
            }
            [v[0], v[1]]
        }
    };
    let p = AnisoThermalParams {
        dip,
        talus_dip: opt_f32(params, "talus_dip")?.unwrap_or(0.6),
        talus_scarp: opt_f32(params, "talus_scarp")?.unwrap_or(1.2),
        amount: opt_f32(params, "amount")?.unwrap_or(0.5),
        iterations: opt_u32(params, "iterations")?.unwrap_or(50),
        threads: 0,
    };
    p.validate().map_err(map_bake)?;
    precheck(thermal_aniso_peak_bytes([n, n]), budget)?;
    let root = crate::req_path::project_root(world);
    start_job(world, move || {
        let mut heights = synthetic_mountains(n, src.world_width, src.height_scale, src.seed);
        let mut run = thermal_erode_aniso_checked(&mut heights, [n, n], &p, budget).map_err(map_bake)?;
        run.report.seed = src.seed;
        finish(&worker_world(root), &run, &targets, platform, budget)
    })
}

#[cfg(test)]
mod tests {
    // A wrong fixture panics; the assertions are the check.
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn code(err: &RpcError) -> Option<&str> {
        err.data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
    }

    fn world_in(dir: &std::path::Path) -> World {
        let mut world = World::new();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(dir.to_path_buf()),
        });
        world
    }

    fn finished_job(world: &mut World, started: Value) -> Value {
        assert!(started["job"].as_str().unwrap().starts_with("erosion:"));
        // A job started through the dispatcher leaves its worker in the dispatcher's build of this module.
        let direct = world.remove_resource::<TestWorker>().map(|w| w.0);
        let dispatched = world
            .remove_resource::<regia_agent::internals::terrain_erosion_maps::TestWorker>()
            .map(|w| w.0);
        direct.or(dispatched).unwrap().join().unwrap();
        crate::dispatch::call_in_process(world, "agent.job_status", json!({"job": started["job"]}))
            .unwrap()
            .unwrap()
    }

    fn job_result(world: &mut World, started: Value) -> Value {
        let status = finished_job(world, started);
        assert_eq!(status["state"], "done", "{status}");
        status["result"].clone()
    }

    #[test]
    fn protocol_masks_decode_with_the_existing_mask_reader() {
        let dir = regia_test_utils::unique_temp_dir("erosion-protocol");
        let mut world = world_in(&dir);
        world.init_resource::<Time>();
        for method in ["terrain.erode_grid", "terrain.erode_thermal_aniso"] {
            let result = crate::dispatch::call_in_process(
                &mut world,
                method,
                json!({"resolution": 33, "iterations": 4, "out_dir": "masks"}),
            )
            .unwrap()
            .unwrap();
            let result = job_result(&mut world, result);
            for map in result["maps"].as_array().unwrap() {
                let bytes = std::fs::read(dir.join(map["asset"].as_str().unwrap())).unwrap();
                let decoded = regia_procgen::exec::MaskImage::from_png(&bytes).unwrap();
                assert_eq!((decoded.width, decoded.height), (33, 33));
                assert!(decoded.rgba.iter().all(|p| {
                    p[0].is_finite()
                        && (0.0..=1.0).contains(&p[0])
                        && p[0] == p[1]
                        && p[1] == p[2]
                        && p[3] == 1.0
                }));
                assert_eq!(map["content_hash"], blake3::hash(&bytes).to_hex().to_string());
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn erode_grid_writes_three_mask_pngs_and_a_report() {
        let dir = regia_test_utils::unique_temp_dir("erode-grid");
        let mut world = world_in(&dir);
        let value = erode_grid(
            &mut world,
            &json!({ "resolution": 33, "iterations": 6, "seed": 4, "platform": "desktop", "out_dir": "masks" }),
        )
        .unwrap();
        let value = job_result(&mut world, value);
        let maps = value["maps"].as_array().unwrap();
        assert_eq!(maps.len(), 3);
        assert_eq!(maps[0]["map"], "flow");
        assert_eq!(maps[0]["asset"], "masks/grid_flow.png");
        assert_eq!(maps[0]["curve"], "square");
        for m in maps {
            let bytes = std::fs::read(dir.join(m["asset"].as_str().unwrap())).unwrap();
            assert_eq!(&bytes[1..4], b"PNG");
            assert_eq!(m["width"], 33);
        }
        assert_eq!(value["report"]["steps"][0]["id"], "grid_hydraulic");
        assert_eq!(value["report"]["seed"], 4);
        // Same call, same bytes.
        let again = erode_grid(
            &mut world,
            &json!({ "resolution": 33, "iterations": 6, "seed": 4, "platform": "desktop", "out_dir": "masks" }),
        )
        .unwrap();
        let again = job_result(&mut world, again);
        assert_eq!(again["maps"], value["maps"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn erode_thermal_aniso_reports_its_step() {
        let dir = regia_test_utils::unique_temp_dir("erode-thermal");
        let mut world = world_in(&dir);
        let value = erode_thermal_aniso(
            &mut world,
            &json!({ "resolution": 17, "iterations": 4, "seed": 73, "dip": [0.0, 1.0], "talus_dip": 0.5, "talus_scarp": 2.0 }),
        )
        .unwrap();
        let value = job_result(&mut world, value);
        assert_eq!(value["report"]["steps"][0]["id"], "thermal_aniso");
        assert_eq!(value["report"]["seed"], 73);
        assert_eq!(
            value["maps"][2]["asset"],
            "terrain/erosion/thermal_aniso_wear.png"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn android_4097_is_refused_before_allocating() {
        let dir = regia_test_utils::unique_temp_dir("erode-limit");
        let mut world = world_in(&dir);
        let err = erode_grid(&mut world, &json!({ "resolution": 4097, "platform": "android" })).unwrap_err();
        assert_eq!(code(&err), Some("limit_exceeded"));
        assert!(!dir.join("terrain").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_running_erosion_job_refuses_another_before_allocating() {
        let dir = regia_test_utils::unique_temp_dir("erosion-busy");
        let mut world = world_in(&dir);
        let mut jobs = JobRegistry::default();
        let (_, handle) = jobs.start("erosion", "in progress", false);
        world.insert_resource(jobs);
        let error = erode_grid(&mut world, &json!({"resolution": 33})).unwrap_err();
        assert_eq!(code(&error), Some("erosion_busy"));
        assert!(!dir.join("terrain").exists());
        handle.finish(json!({}));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn write_failure_finishes_the_job_and_removes_the_temporary_file() {
        let dir = regia_test_utils::unique_temp_dir("erosion-write-failure");
        std::fs::create_dir_all(dir.join("masks/grid_flow.png")).unwrap();
        let mut world = world_in(&dir);
        let started = erode_grid(
            &mut world,
            &json!({"resolution": 9, "iterations": 1, "out_dir": "masks"}),
        )
        .unwrap();
        let status = finished_job(&mut world, started);
        assert_eq!(status["state"], "failed");
        assert_eq!(status["error"]["reason"], "erosion_write_failed");
        assert_eq!(std::fs::read_dir(dir.join("masks")).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn absolute_directory_roots_are_not_normalized_into_project_paths() {
        let dir = regia_test_utils::unique_temp_dir("erosion-absolute");
        let mut world = world_in(&dir);
        for out in ["/", "//"] {
            let error = erode_grid(
                &mut world,
                &json!({"resolution": 9, "iterations": 1, "out_dir": out}),
            )
            .unwrap_err();
            assert_eq!(error.data.as_ref().unwrap()["path_reason"], "path_absolute");
        }
        assert!(!world.contains_resource::<JobRegistry>());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bad_paths_and_names_are_refused_before_work() {
        let dir = regia_test_utils::unique_temp_dir("erode-paths");
        let mut world = world_in(&dir);
        let err = erode_grid(&mut world, &json!({ "resolution": 9, "out_dir": "../outside" })).unwrap_err();
        assert_eq!(code(&err), Some("F0002"));
        assert_eq!(
            err.data
                .as_ref()
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str),
            Some("path_outside_project")
        );
        let err = erode_grid(&mut world, &json!({ "resolution": 9, "name": "a/b" })).unwrap_err();
        assert_eq!(code(&err), Some("F0002"));
        let err = erode_thermal_aniso(&mut world, &json!({ "resolution": 9, "dip": [1.0] })).unwrap_err();
        assert_eq!(code(&err), Some("F0002"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
