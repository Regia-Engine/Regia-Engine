// SPDX-License-Identifier: MPL-2.0
//! `regia prepare` — headless warm of the shipped pipeline units, then a stamp.
//!
//! Stdout is one JSON object per line ([`regia_render::prepare::PrepareProgress::to_json`])
//! so a launcher can draw a progress bar. Human text goes to stderr. Exit `0` when the stamp
//! is current (a warm that finished, a skip, or `--check` that matched). Exit `2` from
//! `--check` when a prepare is still needed. Exit `1` on error, with one `failed` JSON line
//! if the warm had not already printed one.
//!
//! `--scene <level>` (repeatable, ADR-8453) adds a game's maps: each level (`.level.ron` or
//! `.level.d`) is spawned headless, its `MeshSource` entities get a stand-in quad with their
//! material (`.material.ron`, `.matgraph.ron` or `.matinst.ron`; textures are 1×1 stand-ins:
//! a pipeline depends on the material's kind and graph, not on its pixels), and the extracted
//! frame is warmed like the game-frame warm warms it. The map list (names and a hash of each
//! level's files and the material files it names) is in the stamp, so `--check` exits 2 when it
//! changes. `--target <format>[xN]` adds a render target the game draws into besides the window.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::Args;
use regia_render::RenderProfilePreset;
use regia_render::pipeline_warm::WarmTargetKey;
use regia_render::prepare::{self, PrepareMap, PrepareProgress, PrepareRequest, PrepareState};

mod scene;

/// Arguments of `regia prepare`.
#[derive(Debug, Clone, Args)]
pub struct PrepareArgs {
    /// Pipeline-cache directory of the game (its `cache://pipelines`), not this tool's cache.
    ///
    /// `REGIA_PIPELINE_CACHE_DIR`, when set and non-empty, wins over this flag.
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,

    /// Shipped `.fpc` directory (`content/pipelines` in a package).
    #[arg(long, value_name = "DIR")]
    pub shipped_dir: Option<PathBuf>,

    /// Content salt folded into the cache key. A game update with new materials passes a new one.
    #[arg(long, default_value = "")]
    pub salt: String,

    /// Extra map-tier frames for this preset (`DesktopHigh`, `mobile-high`, …).
    #[arg(long, value_parser = parse_profile, value_name = "NAME")]
    pub profile: Option<RenderProfilePreset>,

    /// Warm workers. The default is the Boot budget (cores − 2, clamped to 1..=12).
    #[arg(long, value_parser = parse_threads)]
    pub threads: Option<usize>,

    /// Do not lower this thread or the warm workers to background priority.
    #[arg(long)]
    pub no_nice: bool,

    /// Warm even when the stamp matches. The stamp is deleted before the warm starts.
    #[arg(long, conflicts_with = "check")]
    pub force: bool,

    /// Print whether the stamp is current and exit. Does not warm. Exit 2 when a prepare is needed.
    #[arg(long, conflicts_with = "status")]
    pub check: bool,

    /// Print the status file, applying the stale-heartbeat rule. Does not open a device.
    #[arg(long, conflicts_with_all = ["check", "force"])]
    pub status: bool,

    /// Stop the warm after this many seconds, deferred variants included.
    #[arg(long, default_value_t = 480, value_parser = parse_timeout)]
    pub timeout_secs: u64,

    /// A map to prepare: a level source (`.level.ron` or `.level.d`). Repeatable, in order.
    #[arg(long = "scene", value_name = "LEVEL")]
    pub scenes: Vec<PathBuf>,

    /// Replay a runtime scene prepare at its recorded formats and quality settings. Repeatable.
    #[arg(long = "record", value_name = "FILE")]
    pub records: Vec<PathBuf>,

    /// Project root the levels' asset paths resolve under.
    #[arg(long, value_name = "DIR", default_value = ".")]
    pub project: PathBuf,

    /// A render target the game draws into besides the window: `<format>[x<samples>]`
    /// (`rgba8-srgb`, `bgra8-srgb`, `rgba8`, `bgra8`, `rgba16f`, `rgb10a2`; `rgba16fx4`).
    /// Repeatable.
    #[arg(long = "target", value_parser = parse_target, value_name = "FORMAT[xN]")]
    pub targets: Vec<WarmTargetKey>,
}

/// Run `regia prepare`.
pub fn run(args: &PrepareArgs) -> ExitCode {
    let cache_dir = match cache_dir_of(args) {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("error: {err}");
            println!("{}", failed_line(&err));
            return ExitCode::FAILURE;
        }
    };
    if args.status {
        return print_status(&cache_dir);
    }
    let mut request = request_from(args, cache_dir);
    // A check needs each map's name and fingerprint only; a warm needs its frames too.
    match maps_of(args, !args.check) {
        Ok(maps) => request.maps = maps,
        Err(err) => {
            eprintln!("error: {err}");
            println!("{}", failed_line(&err));
            return ExitCode::FAILURE;
        }
    }
    let mut records = Vec::with_capacity(args.records.len());
    for path in &args.records {
        match prepare::PrepareRecord::read(path) {
            Ok(record) => records.push(record),
            Err(err) => {
                eprintln!("error: {err}");
                println!("{}", failed_line(&err.to_string()));
                return ExitCode::FAILURE;
            }
        }
    }
    if args.check {
        return check(&request, &records);
    }
    let mut saw_failed = false;
    let result = prepare::run_with_records(&request, &records, |progress| {
        if progress.state == PrepareState::Failed {
            saw_failed = true;
        }
        println!("{}", progress.to_json());
    });
    match result {
        Ok(report) => {
            eprintln!(
                "prepare: {} ({} workers, {}, {} pipelines, {} ms, worker time {} ms)",
                if report.skipped { "current" } else { "ready" },
                report.threads,
                report.backend,
                report.pipelines,
                report.elapsed_ms,
                report.worker_ms
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            if !saw_failed {
                println!("{}", failed_line(&err.to_string()));
            }
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn request_from(args: &PrepareArgs, cache_dir: PathBuf) -> PrepareRequest {
    PrepareRequest {
        cache_dir,
        shipped_dir: args.shipped_dir.clone(),
        content_salt: args.salt.clone(),
        profile: args.profile,
        threads: args.threads,
        nice: !args.no_nice && !args.check,
        skip_if_current: !args.force,
        timeout: Duration::from_secs(args.timeout_secs),
        maps: Vec::new(),
        targets: args.targets.clone(),
    }
}

/// The `--scene` maps (or automatically discovered project maps + uncatalogued content when
/// `--scene` is omitted on a project with `Regia.toml` or `build_info.json`), in order. With
/// `frames`, each level is loaded and extracted and terrain/effects warm jobs are attached;
/// without, only names and fingerprints are read (no device, no spawn).
fn maps_of(args: &PrepareArgs, frames: bool) -> Result<Vec<PrepareMap>, String> {
    let scene_paths: Vec<PathBuf> = if args.scenes.is_empty() {
        scene::discover_project_scenes(&args.project)?
    } else {
        args.scenes
            .iter()
            .map(|path| {
                if path.is_absolute() || path.exists() {
                    path.clone()
                } else {
                    args.project.join(path)
                }
            })
            .collect()
    };

    let mut maps = Vec::with_capacity(scene_paths.len());
    for path in &scene_paths {
        let name = scene::map_name(&args.project, path);
        let fingerprint = scene::fingerprint(&args.project, path)?;
        let mut map = PrepareMap::new(name, fingerprint);
        if frames {
            println!(
                "{}",
                progress_line(
                    PrepareState::Starting,
                    &format!("load:{}", map.name),
                    false,
                    &path.display().to_string(),
                    0,
                    "",
                    None,
                )
            );
            let prepared = scene::load_scene(&args.project, path)?;
            map = attach_scene_jobs(map, prepared, args.profile);
        }
        maps.push(map);
    }

    if args.scenes.is_empty()
        && let Some((name, fingerprint, prepared)) = scene::uncatalogued_project_map(&args.project, frames)?
    {
        let mut map = PrepareMap::new(name, fingerprint);
        if let Some(prepared) = prepared {
            map = attach_scene_jobs(map, prepared, args.profile);
        }
        maps.push(map);
    }

    Ok(maps)
}

fn attach_scene_jobs(
    mut map: PrepareMap,
    prepared: scene::PreparedScene,
    profile: Option<RenderProfilePreset>,
) -> PrepareMap {
    map.frames.push(prepared.frame);
    if prepared.has_terrain {
        map = map.with_job("terrain", move |device, format| {
            let mut formats = vec![format, wgpu::TextureFormat::Rgba16Float];
            if device.capabilities.rg11b10_renderable {
                formats.push(wgpu::TextureFormat::Rg11b10Ufloat);
            }
            for registered in regia_render::pipeline_warm::registered_warm_formats() {
                if !formats.contains(&registered) {
                    formats.push(registered);
                }
            }
            regia_terrain::warm_terrain_pipelines(device, &formats).map(drop)
        });
    }
    if prepared.has_effects {
        let vfx_profile = match profile {
            Some(
                RenderProfilePreset::MobileLow | RenderProfilePreset::MobileHigh | RenderProfilePreset::Deck,
            ) => regia_vfx::VfxProfile::mobile_high(),
            Some(RenderProfilePreset::DesktopUltra) => regia_vfx::VfxProfile::desktop_ultra(),
            _ => regia_vfx::VfxProfile::desktop_high(),
        };
        map = map.with_job("vfx", move |device, format| {
            let formats = regia_vfx::VfxGpu::warm_formats(format);
            regia_vfx::VfxGpu::new_warmed(device, vfx_profile, &formats)
                .map_err(|err| format!("vfx warm: {err}"))?;
            regia_render::pipeline_warm::warm_decal_receiver(device)
                .map_err(|err| format!("decal receiver warm: {err}"))?;
            Ok(())
        });
    }
    map
}

fn cache_dir_of(args: &PrepareArgs) -> Result<PathBuf, String> {
    let from_env =
        regia_core::brand::env_var_os("REGIA_PIPELINE_CACHE_DIR").filter(|value| !value.is_empty());
    if let Some(env) = from_env {
        let env = PathBuf::from(env);
        if let Some(flag) = &args.cache_dir
            && flag != &env
        {
            eprintln!(
                "warning: --cache-dir {} ignored; REGIA_PIPELINE_CACHE_DIR is {}",
                flag.display(),
                env.display()
            );
        }
        return Ok(env);
    }
    args.cache_dir.clone().ok_or_else(|| {
        "pass --cache-dir, the game's pipeline-cache directory (REGIA_PIPELINE_CACHE_DIR also works)"
            .to_string()
    })
}

fn print_status(dir: &Path) -> ExitCode {
    let path = prepare::status_path(dir);
    match prepare::read_status(&path) {
        Ok(None) => {
            println!(
                "{}",
                serde_json::json!({
                    "event": "prepare",
                    "state": "absent",
                    "path": path.display().to_string(),
                })
            );
            ExitCode::SUCCESS
        }
        Ok(Some(status)) => {
            println!(
                "{}",
                serde_json::json!({
                    "event": "prepare",
                    "state": status.state.name(),
                    "phase": status.phase,
                    "done": status.done,
                    "total": status.total,
                    "fraction": status.fraction,
                    "pipelines": status.pipelines,
                    "threads": status.threads,
                    "backend": status.backend,
                    "error": status.error,
                    "pid": status.pid,
                    "started_unix": status.started_unix,
                    "updated_unix": status.updated_unix,
                    "path": path.display().to_string(),
                })
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err:#}");
            println!("{}", failed_line(&err.to_string()));
            ExitCode::FAILURE
        }
    }
}

fn check(request: &PrepareRequest, records: &[prepare::PrepareRecord]) -> ExitCode {
    match prepare::stamp_is_current_with_records(request, records) {
        Ok(current) => {
            let stamp = prepare::read_stamp(&prepare::stamp_path(&request.cache_dir))
                .ok()
                .flatten();
            let threads = stamp.as_ref().map_or(0, |stamp| stamp.threads);
            let backend = stamp.map_or(String::new(), |stamp| stamp.backend);
            let (state, phase, message) = if current {
                (
                    PrepareState::Ready,
                    "current",
                    "stamp matches this GPU, driver, unit list and map list",
                )
            } else {
                (PrepareState::Starting, "check", "stamp is not current")
            };
            println!(
                "{}",
                progress_line(state, phase, current, message, threads, &backend, None)
            );
            if current {
                eprintln!("prepare: current");
                ExitCode::SUCCESS
            } else {
                eprintln!("prepare: needs prepare");
                ExitCode::from(2)
            }
        }
        Err(err) => {
            eprintln!("error: {err:#}");
            println!("{}", failed_line(&err.to_string()));
            ExitCode::FAILURE
        }
    }
}

fn failed_line(message: &str) -> String {
    progress_line(
        PrepareState::Failed,
        "failed",
        false,
        message,
        0,
        "",
        Some(message.to_string()),
    )
}

fn progress_line(
    state: PrepareState,
    phase: &str,
    skipped: bool,
    message: &str,
    threads: usize,
    backend: &str,
    error: Option<String>,
) -> String {
    PrepareProgress {
        state,
        phase: phase.to_string(),
        done: u32::from(skipped),
        total: u32::from(skipped),
        fraction: if skipped { 1.0 } else { 0.0 },
        pipelines: 0,
        threads,
        backend: backend.to_string(),
        message: message.to_string(),
        error,
        skipped,
    }
    .to_json()
}

fn parse_profile(name: &str) -> Result<RenderProfilePreset, String> {
    RenderProfilePreset::from_name(name).ok_or_else(|| {
        format!("unknown profile {name} (MobileLow, MobileHigh, DesktopLow, DesktopHigh, DesktopUltra, Deck)")
    })
}

fn parse_target(raw: &str) -> Result<WarmTargetKey, String> {
    let lower = raw.to_ascii_lowercase();
    let (name, samples) = match lower.rsplit_once('x') {
        Some((name, count)) if !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()) => {
            let samples: u32 = count
                .parse()
                .map_err(|_| format!("target samples must be a number, got {count}"))?;
            (name.to_string(), samples)
        }
        _ => (lower.clone(), 1),
    };
    if !matches!(samples, 1 | 2 | 4 | 8) {
        return Err(format!("target samples must be 1, 2, 4 or 8, got {samples}"));
    }
    let format = match name.as_str() {
        "rgba8-srgb" => wgpu::TextureFormat::Rgba8UnormSrgb,
        "bgra8-srgb" => wgpu::TextureFormat::Bgra8UnormSrgb,
        "rgba8" => wgpu::TextureFormat::Rgba8Unorm,
        "bgra8" => wgpu::TextureFormat::Bgra8Unorm,
        "rgba16f" => wgpu::TextureFormat::Rgba16Float,
        "rgb10a2" => wgpu::TextureFormat::Rgb10a2Unorm,
        _ => {
            return Err(format!(
                "unknown target format {name} (rgba8-srgb, bgra8-srgb, rgba8, bgra8, rgba16f, rgb10a2)"
            ));
        }
    };
    Ok(WarmTargetKey { format, samples })
}

fn parse_threads(raw: &str) -> Result<usize, String> {
    let count: usize = raw
        .parse()
        .map_err(|_| format!("threads must be a number, got {raw}"))?;
    if count == 0 {
        return Err("threads must be at least 1".to_string());
    }
    Ok(count)
}

fn parse_timeout(raw: &str) -> Result<u64, String> {
    let seconds: u64 = raw
        .parse()
        .map_err(|_| format!("timeout-secs must be a number, got {raw}"))?;
    if seconds == 0 {
        return Err("timeout-secs must be at least 1".to_string());
    }
    Ok(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: PrepareArgs,
    }

    fn args(extra: &[&str]) -> PrepareArgs {
        let mut argv = vec!["prepare", "--cache-dir", "/nowhere"];
        argv.extend_from_slice(extra);
        Cli::parse_from(argv).args
    }

    fn level(guid: u128, material: &str) -> String {
        format!(
            r#"(format_version: 13, entities: [
    (guid: "{}", name: "Prop", components: {{
        "regia_scene::transform::Transform": (translation: (0.0, 0.0, 0.0)),
        "regia_render::runtime::MeshSource": (mesh: "builtin:cube", material: "{material}"),
    }}),
])"#,
            regia_core::id::Guid::from_u128(guid)
        )
    }

    /// A two-level project: `a` with the standard material, `b` with a blended double-sided one.
    fn project() -> PathBuf {
        let dir = regia_test_utils::unique_temp_dir("prepare-scenes");
        std::fs::create_dir_all(dir.join("levels")).expect("dirs");
        std::fs::create_dir_all(dir.join("assets")).expect("dirs");
        let standard = regia_asset::MaterialAssetRon::default_standard();
        let mut blended = regia_asset::MaterialAssetRon::default_standard();
        blended.render_state.alpha_mode = regia_asset::AlphaMode::Blend;
        blended.render_state.cull_mode = Some(regia_asset::CullMode::None);
        for (name, asset) in [("stone", &standard), ("glass", &blended)] {
            regia_test_utils::write_atomic(
                &dir.join(format!("assets/{name}.material.ron")),
                asset.to_ron_string().expect("ron").as_bytes(),
            )
            .expect("material");
        }
        regia_test_utils::write_atomic(
            &dir.join("levels/a.level.ron"),
            level(0xa, "assets/stone.material.ron").as_bytes(),
        )
        .expect("level a");
        regia_test_utils::write_atomic(
            &dir.join("levels/b.level.ron"),
            level(0xb, "assets/glass.material.ron").as_bytes(),
        )
        .expect("level b");
        dir
    }

    /// (b) at the CLI: what `--check` compares follows the `--scene` list and the levels'
    /// files, including the materials they name.
    #[test]
    fn the_checked_map_list_follows_the_scenes_and_their_files() {
        let dir = project();
        let root = dir.display().to_string();
        let both = args(&[
            "--project",
            &root,
            "--scene",
            "levels/a.level.ron",
            "--scene",
            "levels/b.level.ron",
        ]);
        let request = |args: &PrepareArgs| {
            let mut request = request_from(args, PathBuf::from("/nowhere"));
            request.maps = maps_of(args, false).expect("maps");
            request
        };
        let first = request(&both);
        assert_eq!(
            first.maps.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["levels/a", "levels/b"]
        );
        assert!(
            first.maps.iter().all(|m| m.frames.is_empty()),
            "a check loads no frames"
        );
        let units = first.units();
        assert!(
            units.contains("map:levels/b:rgba8-srgb") && units.contains(",maps:"),
            "{units}"
        );
        assert_eq!(request(&both).units(), units, "the same files give the same list");

        let only_a = args(&["--project", &root, "--scene", "levels/a.level.ron"]);
        assert_ne!(request(&only_a).units(), units, "a map left out");

        // The material level b names changes: b's fingerprint and the list change.
        let mut changed = regia_asset::MaterialAssetRon::default_standard();
        changed.render_state.cull_mode = Some(regia_asset::CullMode::None);
        regia_test_utils::write_atomic(
            &dir.join("assets/glass.material.ron"),
            changed.to_ron_string().expect("ron").as_bytes(),
        )
        .expect("material");
        let after = request(&both);
        assert_eq!(after.maps[0].fingerprint, first.maps[0].fingerprint);
        assert_ne!(after.maps[1].fingerprint, first.maps[1].fingerprint);
        assert_ne!(after.units(), units, "a changed material makes the stamp stale");

        let missing = args(&["--project", &root, "--scene", "levels/none.level.ron"]);
        assert!(maps_of(&missing, false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each level becomes a frame with its materials (no device needed to load).
    #[test]
    fn a_scene_loads_into_a_frame_with_its_materials() {
        let dir = project();
        let frame = scene::frame_of(&dir, &dir.join("levels/b.level.ron")).expect("level b");
        assert_eq!(frame.window_views().len(), 1, "a level without a camera gets one");
        let material = &frame.meshes.first().expect("the level's mesh").material;
        assert_eq!(material.alpha_mode, regia_render::ALPHA_BLEND);
        assert!(material.double_sided);
        let a = scene::frame_of(&dir, &dir.join("levels/a.level.ron")).expect("level a");
        assert_eq!(a.meshes.len(), 1);
        assert_eq!(a.meshes[0].material.alpha_mode, regia_render::ALPHA_OPAQUE);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KI-RN-020: a level whose mesh source is a skinned and morphed glTF warms the skinned and
    /// morphed draws of its material too: the frame holds a skinned stand-in (a joint palette) and a
    /// morphed one (a morph instance) beside the rigid quad, for the plain JSON and the binary glTF
    /// alike, not the rigid quad only (no joints, no morphs).
    #[test]
    fn a_skinned_and_morphed_gltf_source_warms_its_skinned_and_morphed_draws() {
        let dir = project();
        let json = br#"{"asset":{"version":"2.0"},"skins":[{"joints":[0]}],"nodes":[{}],
            "meshes":[{"primitives":[{"attributes":{"POSITION":0},"targets":[{"POSITION":1}]}]}]}"#;
        regia_test_utils::write_atomic(&dir.join("assets/hero.gltf"), json).expect("gltf");
        // The same document as a binary glTF: header, JSON chunk (padded to 4 bytes), no buffers.
        let mut chunk = json.to_vec();
        while !chunk.len().is_multiple_of(4) {
            chunk.push(b' ');
        }
        let mut glb = Vec::new();
        glb.extend_from_slice(b"glTF");
        glb.extend_from_slice(&2u32.to_le_bytes());
        glb.extend_from_slice(&(u32::try_from(20 + chunk.len()).expect("small")).to_le_bytes());
        glb.extend_from_slice(&(u32::try_from(chunk.len()).expect("small")).to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(&chunk);
        regia_test_utils::write_atomic(&dir.join("assets/hero.glb"), &glb).expect("glb");
        for mesh in ["assets/hero.gltf", "assets/hero.glb"] {
            let level = level(0xc, "assets/stone.material.ron").replace("builtin:cube", mesh);
            regia_test_utils::write_atomic(&dir.join("levels/c.level.ron"), level.as_bytes())
                .expect("level c");
            let frame = scene::frame_of(&dir, &dir.join("levels/c.level.ron")).expect("level c");
            assert_eq!(
                frame.meshes.len(),
                3,
                "{mesh}: rigid, skinned and morphed stand-ins"
            );
            assert_eq!(
                frame.meshes.iter().filter(|m| !m.joints.is_empty()).count(),
                1,
                "{mesh}: one skinned stand-in"
            );
            assert_eq!(frame.morphs.len(), 1, "{mesh}: one morphed stand-in");
            assert!(
                frame
                    .meshes
                    .iter()
                    .all(|m| m.material.alpha_mode == regia_render::ALPHA_OPAQUE),
                "{mesh}: every stand-in has the source's material"
            );
        }
        // A rigid source adds nothing (level a: a built-in cube).
        let a = scene::frame_of(&dir, &dir.join("levels/a.level.ron")).expect("level a");
        assert_eq!((a.meshes.len(), a.morphs.len()), (1, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn targets_parse_format_and_samples() {
        let key = parse_target("rgba16fx4").expect("target");
        assert_eq!(key.format, wgpu::TextureFormat::Rgba16Float);
        assert_eq!(key.samples, 4);
        assert_eq!(parse_target("BGRA8-SRGB").expect("target").samples, 1);
        assert!(parse_target("rgba16fx3").is_err());
        assert!(parse_target("r8").is_err());
    }

    /// KI-RN-020: `regia prepare --scene` enumerates a glTF's own materials (blend/double-sided,
    /// unlit, transmission, thin-film, skinned), hashes the glTF JSON into the fingerprint, and
    /// warms terrain, effects and registered/prefab spawned content.
    #[test]
    fn kib_scene_prewarm_content_ki_rn_020_scene_enumerates_gltf_materials_terrain_and_effects() {
        let dir = regia_test_utils::unique_temp_dir("kib-prepare-gltf-mats");
        std::fs::create_dir_all(dir.join("levels")).expect("levels");
        std::fs::create_dir_all(dir.join("assets")).expect("assets");

        let gltf_json = br#"{
            "asset": {"version": "2.0"},
            "materials": [
                {
                    "name": "CanopyGlass",
                    "alphaMode": "BLEND",
                    "doubleSided": true,
                    "pbrMetallicRoughness": {"baseColorFactor": [0.9, 0.95, 1.0, 0.4], "roughnessFactor": 0.1},
                    "extensions": {
                        "KHR_materials_transmission": {"transmissionFactor": 0.85},
                        "KHR_materials_ior": {"ior": 1.5}
                    }
                },
                {
                    "name": "BeaconUnlit",
                    "extensions": {
                        "KHR_materials_unlit": {}
                    }
                },
                {
                    "name": "OilFilm",
                    "pbrMetallicRoughness": {"metallicFactor": 0.9, "roughnessFactor": 0.2},
                    "extensions": {
                        "KHR_materials_iridescence": {"iridescenceFactor": 1.0, "iridescenceIor": 1.3, "iridescenceThicknessMaximum": 400.0}
                    }
                }
            ],
            "skins": [{"joints": [0]}],
            "nodes": [{}],
            "meshes": [{
                "primitives": [
                    {"attributes": {"POSITION": 0}, "material": 0},
                    {"attributes": {"POSITION": 0}, "material": 1},
                    {"attributes": {"POSITION": 0}, "material": 2}
                ]
            }]
        }"#;
        regia_test_utils::write_atomic(&dir.join("assets/props.gltf"), gltf_json).expect("gltf");
        // Non-level effect and terrain assets plus a prefab referencing a code-spawned material.
        regia_test_utils::write_atomic(&dir.join("assets/sparks.vfx.ron"), b"()").expect("vfx");
        regia_test_utils::write_atomic(&dir.join("assets/ground.terrain.ron"), b"()").expect("terrain");
        let mut spawned_mat = regia_asset::MaterialAssetRon::default_standard();
        spawned_mat.render_state.alpha_mode = regia_asset::AlphaMode::Mask;
        spawned_mat.render_state.cull_mode = Some(regia_asset::CullMode::None);
        regia_test_utils::write_atomic(
            &dir.join("assets/foliage_spawned.material.ron"),
            spawned_mat.to_ron_string().expect("ron").as_bytes(),
        )
        .expect("spawned mat");
        let prefab = format!(
            r#"(format_version: 13, entities: [
    (guid: "{}", name: "SpawnedFoliage", components: {{
        "regia_scene::transform::Transform": (translation: (0.0, 0.0, 0.0)),
        "regia_render::runtime::MeshSource": (mesh: "builtin:cube", material: "assets/foliage_spawned.material.ron"),
    }}),
])"#,
            regia_core::id::Guid::from_u128(0x501)
        );
        regia_test_utils::write_atomic(&dir.join("assets/foliage.prefab.ron"), prefab.as_bytes())
            .expect("prefab");

        // Level with empty `material: ""` (uses the glTF's own materials).
        let level_ron = format!(
            r#"(format_version: 13, entities: [
    (guid: "{}", name: "MultiMatProp", components: {{
        "regia_scene::transform::Transform": (translation: (0.0, 0.0, 0.0)),
        "regia_render::runtime::MeshSource": (mesh: "assets/props.gltf", material: ""),
    }}),
])"#,
            regia_core::id::Guid::from_u128(0x502)
        );
        regia_test_utils::write_atomic(&dir.join("levels/main.level.ron"), level_ron.as_bytes())
            .expect("level");

        let root = dir.display().to_string();
        let cli = args(&["--project", &root, "--scene", "levels/main.level.ron"]);
        let maps = maps_of(&cli, true).expect("maps_of");
        assert_eq!(maps.len(), 1);
        let frame = maps[0].frames.first().expect("frame");
        assert!(
            frame
                .meshes
                .iter()
                .any(|m| m.material.alpha_mode == regia_render::ALPHA_BLEND && m.material.double_sided),
            "expected glTF's own double-sided blended material in warm frame"
        );
        assert!(
            frame.meshes.iter().any(|m| m.material.transmission > 0.0),
            "expected glTF's own transmissive material in warm frame"
        );
        assert!(
            frame.meshes.iter().any(|m| m.material.unlit),
            "expected glTF's own unlit material in warm frame"
        );
        assert!(
            frame.meshes.iter().any(|m| m.material.thin_film.is_on()),
            "expected glTF's own iridescence/thin-film material in warm frame"
        );
        assert!(
            frame
                .meshes
                .iter()
                .any(|m| m.material.alpha_mode == regia_render::ALPHA_MASK && m.material.double_sided),
            "expected prefab/spawned material in warm frame"
        );
        assert!(
            maps[0].jobs.iter().any(|(label, _)| label.contains("terrain")),
            "expected terrain warm job on prepared map; got {:?}",
            maps[0].jobs.iter().map(|(l, _)| l).collect::<Vec<_>>()
        );
        assert!(
            maps[0].jobs.iter().any(|(label, _)| label.contains("vfx")),
            "expected vfx/effects warm job on prepared map; got {:?}",
            maps[0].jobs.iter().map(|(l, _)| l).collect::<Vec<_>>()
        );

        // Changing a glTF material must invalidate the scene fingerprint.
        let fp_before = scene::fingerprint(&dir, &dir.join("levels/main.level.ron")).expect("fp");
        let mutated = String::from_utf8_lossy(gltf_json).replace("\"BLEND\"", "\"MASK\"");
        regia_test_utils::write_atomic(&dir.join("assets/props.gltf"), mutated.as_bytes())
            .expect("mutated gltf");
        let fp_after = scene::fingerprint(&dir, &dir.join("levels/main.level.ron")).expect("fp2");
        assert_ne!(
            fp_before, fp_after,
            "mutating a glTF's own material must invalidate the map fingerprint"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KI-RN-019: `regia prepare --project DIR` discovers uncatalogued game maps and uncatalogued
    /// project materials even when `--scene` is omitted.
    #[test]
    fn kib_scene_prewarm_content_ki_rn_019_project_discovers_uncatalogued_maps_and_materials() {
        let dir = project();
        regia_test_utils::write_atomic(
            &dir.join("Regia.toml"),
            b"[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .expect("manifest");
        let mut extra = regia_asset::MaterialAssetRon::default_standard();
        extra.render_state.alpha_mode = regia_asset::AlphaMode::Mask;
        extra.render_state.cull_mode = Some(regia_asset::CullMode::None);
        regia_test_utils::write_atomic(
            &dir.join("assets/uncatalogued_mask.material.ron"),
            extra.to_ron_string().expect("ron").as_bytes(),
        )
        .expect("extra mat");

        let root = dir.display().to_string();
        let cli = args(&["--project", &root]);
        let maps = maps_of(&cli, true).expect("project discovery");
        assert!(
            maps.len() >= 2,
            "expected project discovery to enumerate both levels/a and levels/b, got {}",
            maps.len()
        );
        let saw_uncatalogued = maps.iter().flat_map(|m| &m.frames).any(|frame| {
            frame.meshes.iter().any(|mesh| {
                mesh.material.alpha_mode == regia_render::ALPHA_MASK && mesh.material.double_sided
            })
        });
        assert!(
            saw_uncatalogued,
            "expected uncatalogued project material to be warmed"
        );

        // Refusal: a malformed or missing-file prepare-content.ron must fail explicitly.
        regia_test_utils::write_atomic(
            &dir.join("prepare-content.ron"),
            b"(materials: [\"assets/does_not_exist.material.ron\"])",
        )
        .expect("bad manifest");
        let err = maps_of(&cli, true).expect_err("missing manifest material must be refused");
        assert!(err.contains("missing material"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
