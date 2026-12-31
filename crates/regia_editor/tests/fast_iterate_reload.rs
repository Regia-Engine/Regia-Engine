// SPDX-License-Identifier: MPL-2.0
//! Fast iterate end to end (P-300 part 1, ADR-10223), with a headless desktop game standing in for
//! the device: the game draws a quad with a counted cooked texture from its own data dir; the
//! editor's cooked cache gets a new cook of that texture; one fast-iterate push sends only that file
//! over the game's agent connection (`assets.push`), the game hot-reloads it, and the next
//! `seeing.screenshot` through `regia_agent` shows the new color.
//!
//! Needs a GPU adapter (lavapipe in CI); without one it prints SKIP. No wall-clock assert: the
//! deadline only bounds a hung run.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use regia_agent::client::Client;
use regia_app::prelude::*;
use regia_asset::{AssetId, AssetServer, AssetServerSettings, CookedImage};
use regia_editor::fast_iterate::{CookedManifest, FastIterateJob, scan_cooked};
use regia_editor::launch::LaunchTarget;
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, Environment, LabVertex, MeshRenderer,
    PostSettings, RenderProfilePreset, RenderSettings,
};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

const SCRIPT_TIMEOUT: Duration = Duration::from_secs(120);
const CALL_TIMEOUT_MS: u64 = 60_000;
const RED: [u8; 4] = [220, 30, 30, 255];
const GREEN: [u8; 4] = [30, 210, 40, 255];

/// The cooked file bytes of a 4 x 4 image of one color.
fn cooked_image(id: AssetId, rgba: [u8; 4]) -> Vec<u8> {
    let payload = CookedImage {
        width: 4,
        height: 4,
        rgba8: rgba.repeat(16),
    }
    .to_postcard()
    .expect("postcard");
    let header = regia_asset::CookedHeader {
        format_version: regia_asset::COOKED_FORMAT_VERSION,
        type_tag: regia_asset::AssetTypeTag::image().0,
        asset_id: id,
        importer_version: regia_asset::pack_importer_version(1, 0, 0),
        dependencies: vec![],
        payload_len: payload.len() as u64,
    };
    regia_asset::encode_cooked_file(&header, &payload).expect("encode")
}

/// Writes `bytes` as `id`'s cooked file in `cache` (temporary file, then rename).
fn put(cache: &Path, id: AssetId, bytes: &[u8]) {
    std::fs::create_dir_all(cache).expect("cache");
    let path = cache.join(regia_asset::cooked_file_name(id));
    let tmp = cache.join(format!(".{id}.tmp"));
    std::fs::write(&tmp, bytes).expect("write");
    std::fs::rename(&tmp, &path).expect("rename");
}

fn quad() -> Arc<CpuMesh> {
    Arc::new(CpuMesh {
        vertices: vec![
            LabVertex::from_pos_normal_uv([-0.9, -0.9, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0]),
            LabVertex::from_pos_normal_uv([0.9, -0.9, 0.0], [0.0, 0.0, 1.0], [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([0.9, 0.9, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([-0.9, 0.9, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0]),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
    })
}

fn settings() -> RenderSettings {
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopLow);
    settings.post = PostSettings::golden_deterministic();
    settings.profile.anti_aliasing = AntiAliasing::None;
    settings.profile.auto_exposure = false;
    settings.profile.bloom = false;
    settings.profile.visibility_buffer = false;
    settings
}

/// The game: a headless app with the asset server over `game_root` (its data dir), the counted
/// texture uploads, the agent server, and an unlit quad whose base color is the counted image `id`.
fn game_app(device: &regia_render::RenderDevice, game_root: &Path, id: AssetId) -> App {
    let mut app = App::new();
    app.insert_resource(device.clone());
    app.add_plugins((
        MinimalPlugins,
        regia_render::RenderPlugin { headless: true },
        regia_scene::ScenePlugin,
        regia_asset::AssetPlugin {
            settings: AssetServerSettings {
                project_root: game_root.to_path_buf(),
                platform: regia_asset::current_platform(),
                content_dir: None,
            },
        },
        regia_render::CountedMeshPlugin,
        regia_agent::AgentPlugin,
    ))
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(game_root.to_path_buf()),
    })
    .insert_resource(settings())
    .insert_resource(Environment::new(false, 18_000.0).with_double_sided(true));
    app.finish_plugins();
    app.update(); // wires the uploaders
    let textures = app
        .world()
        .resource::<regia_render::CountedAssetUploads>()
        .textures
        .clone();
    textures.set_srgb(id, true);
    let handle = {
        let mut server = app.world_mut().resource_mut::<AssetServer>();
        let handle = server
            .load::<CookedImage>(id)
            .expect("the game loads its texture");
        server.wait_for_loads();
        handle
    };
    let material = CpuMaterial {
        unlit: true,
        images: regia_render::MaterialImages {
            albedo: Some(regia_render::MaterialImage::Asset(
                regia_render::AssetImage::image(handle, &textures),
            )),
            ..Default::default()
        },
        ..CpuMaterial::default()
    };
    let camera = Transform::from_translation(regia_core::math::Vec3::new(0.0, 0.0, 2.6));
    app.world_mut().spawn((
        camera,
        GlobalTransform(camera.compute_affine()),
        Camera {
            exposure_ev: Some(14.0),
            fov_y: 0.9,
            clear: ClearMode::Color([0.0, 0.0, 0.0, 1.0]),
            ..Camera::default()
        },
    ));
    let at = Transform::default();
    app.world_mut().spawn((
        at,
        GlobalTransform(at.compute_affine()),
        MeshRenderer {
            gi_proxy: false,
            ..MeshRenderer::new(quad(), Arc::new(material))
        },
    ));
    app
}

fn call(client: &mut Client, method: &str, params: Value) -> Value {
    client
        .call(method, params)
        .unwrap_or_else(|e| panic!("{method} failed: {e:?}"))
}

/// The center pixel of the game's next offscreen screenshot.
fn center_pixel(client: &mut Client) -> [u8; 4] {
    let shot = call(
        client,
        "seeing.screenshot",
        json!({ "target": "offscreen", "width": 64, "height": 64, "timeout_ms": CALL_TIMEOUT_MS }),
    );
    let b64 = shot["png_base64"].as_str().expect("png_base64");
    let bytes = regia_editor::reference::base64_decode(b64).expect("base64");
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().expect("png header");
    let mut buf = vec![0; reader.output_buffer_size().expect("png size")];
    let info = reader.next_frame(&mut buf).expect("png frame");
    let channels = info.color_type.samples();
    let at = ((info.height as usize / 2) * info.width as usize + info.width as usize / 2) * channels;
    let px = &buf[at..at + channels];
    [px[0], px[1], px[2], if channels == 4 { px[3] } else { 255 }]
}

#[test]
fn game_reloads_pushed_asset() {
    let device = match regia_render::RenderDevice::headless() {
        Ok(device) => device,
        Err(e) => {
            eprintln!("SKIP game_reloads_pushed_asset: no adapter ({e})");
            return;
        }
    };
    let root = regia_test_utils::unique_temp_dir("fast-iterate-reload");
    let game_root = root.join("game");
    // The editor starts a real game with a run grant. This one runs in the test process without a
    // grant, so the project's drive seat lets the push through.
    regia_test_utils::drive_seat(&game_root);
    let editor_root = root.join("editor");
    let platform = regia_asset::current_platform();
    let texture = AssetId::new_random();
    let other = AssetId::new_random();
    // The game was built from the editor's cook: both data dirs hold the red texture and one other
    // cooked file.
    let game_cache = regia_asset::cooked_cache_dir(&game_root, &platform);
    let editor_cache = regia_asset::cooked_cache_dir(&editor_root, &platform);
    for cache in [&game_cache, &editor_cache] {
        put(cache, texture, &cooked_image(texture, RED));
        put(cache, other, &cooked_image(other, [9, 9, 9, 255]));
    }
    let (baseline, _) = scan_cooked(&editor_cache, &CookedManifest::default()).expect("baseline");

    let mut app = game_app(&device, &game_root, texture);
    let agent_dir = regia_agent::endpoint::agent_dir(&game_root);
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let editor_cache_for_script = editor_cache;
    let script = std::thread::Builder::new()
        .name("fast-iterate-editor".into())
        .spawn(move || {
            let deadline = Instant::now() + SCRIPT_TIMEOUT;
            let mut client = None;
            while Instant::now() < deadline {
                if let Ok((endpoint, token)) = regia_agent::endpoint::read(&agent_dir)
                    && let Ok(connected) = Client::connect(&endpoint.url, &token)
                {
                    client = Some(connected);
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let mut client = client.expect("the game's agent endpoint");
            let before = center_pixel(&mut client);
            assert!(
                before[0] > before[1] + 40,
                "before the push the quad draws the red texture: {before:?}"
            );

            // The editor cooks the edited texture (green) into its cache; one fast-iterate push.
            put(&editor_cache_for_script, texture, &cooked_image(texture, GREEN));
            let job = FastIterateJob {
                run: 1,
                launch: 1,
                target: LaunchTarget::Standalone,
                project: editor_root.clone(),
                platform: regia_asset::current_platform(),
                agent_dir: agent_dir.clone(),
                cooker: None,
                connector: regia_editor::fast_iterate::agent_connector(),
            };
            let mut known: CookedManifest = baseline;
            let report = job.run(&mut known);
            assert!(report.ok(), "the push succeeded: {:#}", report.to_json());
            assert_eq!(
                report.delta.sent,
                vec![texture],
                "only the changed texture is sent"
            );
            assert_eq!(report.delta.unchanged, 1, "{:#}", report.to_json());
            let timing = report.to_json()["timing_ms"].clone();
            for part in ["cook", "hash", "transfer", "reload", "total"] {
                assert!(timing[part].is_f64(), "timing_ms.{part}: {timing}");
            }
            eprintln!("fast iterate (desktop stand-in): {}", report.summary());

            let after = center_pixel(&mut client);
            assert!(
                after[1] > after[0] + 40,
                "the next screenshot after the push draws the green texture: {after:?} (before {before:?})"
            );
            flag.store(true, Ordering::Relaxed);
        })
        .expect("spawn the editor script");

    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    while !done.load(Ordering::Relaxed) && !script.is_finished() && Instant::now() < deadline {
        app.update();
    }
    script.join().expect("the editor script passed");
    assert!(done.load(Ordering::Relaxed), "the editor script did not finish");
    // The game's data dir now holds the pushed bytes.
    assert_eq!(
        std::fs::read(game_cache.join(regia_asset::cooked_file_name(texture))).expect("pushed file"),
        cooked_image(texture, GREEN)
    );
    drop(app);
    let _ = std::fs::remove_dir_all(&root);
}

/// The on-device round (ADR-10223 § 4): skipped unless
/// `REGIA_FAST_ITERATE_PROJECT` (a project already cooked for android and installed on the device),
/// `REGIA_FAST_ITERATE_AGENT_DIR` (an agent directory whose endpoint reaches the device game, e.g.
/// through `adb forward`), `REGIA_FAST_ITERATE_EDIT` (a source file under the project),
/// `REGIA_FAST_ITERATE_FROM` and `REGIA_FAST_ITERATE_TO` (the text replaced in it, e.g. a material's
/// base color) are set. It edits the source, runs one fast-iterate push with the real android cook,
/// then takes window screenshots of the device game until the center pixel changes, and prints the
/// measured timings as one JSON line. It asserts the push itself, never a time.
#[test]
fn device_material_change_round() {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let (Some(project), Some(agent_dir), Some(edit), Some(from), Some(to)) = (
        var("REGIA_FAST_ITERATE_PROJECT"),
        var("REGIA_FAST_ITERATE_AGENT_DIR"),
        var("REGIA_FAST_ITERATE_EDIT"),
        var("REGIA_FAST_ITERATE_FROM"),
        var("REGIA_FAST_ITERATE_TO"),
    ) else {
        eprintln!("skip device_material_change_round: set the REGIA_FAST_ITERATE_* variables");
        return;
    };
    let project = std::path::PathBuf::from(project);
    let agent_dir = std::path::PathBuf::from(agent_dir);
    let cache = regia_asset::cooked_cache_dir(&project, "android");
    let (mut known, _) = scan_cooked(&cache, &CookedManifest::default()).expect("baseline");
    let (endpoint, token) = regia_agent::endpoint::read(&agent_dir).expect("device endpoint");
    let mut client = Client::connect(&endpoint.url, &token).expect("device agent");
    let shot = |client: &mut Client| {
        let shot = call(
            client,
            "seeing.screenshot",
            json!({ "target": "window", "timeout_ms": CALL_TIMEOUT_MS }),
        );
        let bytes = regia_editor::reference::base64_decode(shot["png_base64"].as_str().expect("png"))
            .expect("base64");
        let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        let mut reader = decoder.read_info().expect("png header");
        let mut buf = vec![0; reader.output_buffer_size().expect("png size")];
        let info = reader.next_frame(&mut buf).expect("png frame");
        let channels = info.color_type.samples();
        let at = ((info.height as usize / 2) * info.width as usize + info.width as usize / 2) * channels;
        [buf[at], buf[at + 1], buf[at + 2]]
    };
    let before = shot(&mut client);
    let source = std::fs::read_to_string(&edit).expect("source");
    assert!(source.contains(&from), "{edit} contains {from:?}");
    let pressed = Instant::now();
    regia_test_utils::write_atomic(Path::new(&edit), source.replacen(&from, &to, 1).as_bytes())
        .expect("atomic edit");
    let job = FastIterateJob {
        run: 1,
        launch: 1,
        target: LaunchTarget::Android,
        project: project.clone(),
        platform: "android".into(),
        agent_dir,
        cooker: Some(Arc::new(|project: &Path, platform: &str| {
            let report = regia_asset_pipeline::cook_project(regia_asset_pipeline::CookOptions {
                project_root: project.to_path_buf(),
                platform: platform.to_owned(),
                incremental: true,
            })
            .map_err(|e| e.to_string())?;
            match report
                .errors
                .iter()
                .find(|(_, error)| !error.starts_with("unsupported source extension"))
            {
                Some((path, error)) => Err(format!("{path}: {error}")),
                None => Ok(()),
            }
        })),
        connector: regia_editor::fast_iterate::agent_connector(),
    };
    let report = job.run(&mut known);
    let pushed = pressed.elapsed();
    let mut after = shot(&mut client);
    let mut shots = 1;
    while after == before && shots < 100 {
        after = shot(&mut client);
        shots += 1;
    }
    let visible = pressed.elapsed();
    println!(
        "{}",
        json!({
            "device_round": report.to_json(),
            "pushed_s": pushed.as_secs_f64(),
            "visible_s": visible.as_secs_f64(),
            "screenshots_after_push": shots,
            "before": before,
            "after": after,
        })
    );
    // Put the source back for the next round.
    regia_test_utils::write_atomic(Path::new(&edit), source.as_bytes()).expect("restore source");
    assert!(report.ok(), "{:#}", report.to_json());
    assert!(!report.delta.sent.is_empty(), "the edit cooked to a changed file");
    assert_ne!(
        after, before,
        "the device must visibly reload the edited material"
    );
}
