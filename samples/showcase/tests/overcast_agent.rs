// SPDX-License-Identifier: MIT-0
//! Fixed-step clear/overcast acceptance through the actual agent dispatcher.

use regia::prelude::*;
use regia_agent::{LocalReply, call_local};
use regia_render::{QualityTier, RuntimeRenderer};
use regia_test_utils::unique_temp_dir;
use serde_json::{Value, json};
use showcase::app::Options;
use showcase::demo::{DemoOptions, build_headless_demo};
use std::path::Path;
use std::sync::Arc;

fn call(app: &mut App, method: &str, params: Value) -> Value {
    let mut reply = call_local(app.world_mut(), method, params.clone(), None);
    if matches!(&reply, LocalReply::Done(Err(e)) if e.code == regia_agent::protocol::RATE_LIMITED) {
        // The dispatcher refused the call before dispatch. Let its one-second window expire
        // without advancing the fixed-step simulation, then submit the same call once.
        std::thread::sleep(std::time::Duration::from_secs(1));
        reply = call_local(app.world_mut(), method, params, None);
    }
    match reply {
        LocalReply::Done(result) => result.unwrap_or_else(|e| panic!("{method}: {e:?}")),
        LocalReply::Pending(reply) => {
            for _ in 0..128 {
                app.update();
                if let Ok(response) = reply.try_recv() {
                    assert!(response.error.is_none(), "{method}: {:?}", response.error);
                    return response.result.expect("agent result");
                }
            }
            panic!("{method} did not answer within 128 fixed frames");
        }
    }
}

#[test]
fn noon_overcast_settles_and_attenuates_both_sun_routes() {
    capture_noon(true);
}

#[test]
#[ignore = "baseline evidence capture, without acceptance assertions"]
fn noon_overcast_baseline_captures() {
    capture_noon(false);
}

fn capture_noon(verify: bool) {
    let project = unique_temp_dir("showcase-overcast-agent");
    let scene = showcase::scene::load_scene(&Path::new(env!("CARGO_MANIFEST_DIR")).join("example_scene"))
        .expect("example scene");
    let mut app = build_headless_demo(
        Arc::new(scene),
        Options {
            size: (320, 180),
            plain: true,
            scatter_lod: 2,
            ..Options::default()
        },
        Some(project.clone()),
        DemoOptions {
            tier: Some(QualityTier::Low),
            ui: false,
            out_dir: project.join("out"),
            ..DemoOptions::default()
        },
    )
    .expect("required headless adapter");
    let adapter = app
        .world()
        .resource::<regia_render::RenderDevice>()
        .adapter
        .get_info();
    eprintln!(
        "overcast agent adapter={} backend={:?} capture=320x180 fixed_exposure",
        adapter.name, adapter.backend
    );
    app.world_mut()
        .resource_mut::<RuntimeRenderer>()
        .0
        .set_async_sky(false);
    app.finish_plugins();
    app.update();
    call(&mut app, "play.pause", json!({}));
    call(
        &mut app,
        "demo.set_time_of_day",
        json!({"hour":12,"day_of_year":80,"latitude_deg":46}),
    );
    let mut rows = Vec::new();
    for tier in ["Low", "High"] {
        call(&mut app, "demo.set_quality", json!({"tier":tier}));
        let camera = call(&mut app, "demo.state", json!({}))["camera"].clone();
        assert!(camera.is_object(), "fixture must have a fixed demo camera");
        eprintln!(
            "overcast agent tier={tier} camera={camera} hour=12 day=80 latitude=46 rendered_steps={}",
            regia_render::CLOUD_SHADOW_REFRESH_FRAMES
        );
        for (preset, coverage) in [("clear", 0.0), ("overcast", 1.0)] {
            let previous_frame = app.world().resource::<RuntimeRenderer>().0.frame_index();
            call(
                &mut app,
                "demo.set_weather",
                json!({"preset":preset,"coverage":coverage,"precipitation":0,"wind_m_per_s":0,"transition_s":0}),
            );
            for _ in 0..regia_render::CLOUD_SHADOW_REFRESH_FRAMES {
                call(&mut app, "play.step", json!({"frames":1}));
                call(
                    &mut app,
                    "seeing.screenshot",
                    json!({"target":"offscreen","size":[320,180],"calibration":"neutral"}),
                );
            }
            let rendered = app.world().resource::<RuntimeRenderer>().0.frame_index();
            assert!(
                rendered.saturating_sub(previous_frame)
                    >= u64::from(regia_render::CLOUD_SHADOW_REFRESH_FRAMES),
                "fixed captures must draw a complete cloud-map refresh"
            );
            if verify {
                let settled = json!({"all":[
                    {"resource":"Weather","path":"transitioning","op":"eq","value":false},
                    {"resource":"Clouds","path":"coverage","op":"eq","value":coverage},
                    {"resource":"Clouds","path":"direct_sun.renderer_settled","op":"eq","value":true},
                    {"resource":"Clouds","path":"direct_sun.renderer_frame","op":"gt","value":previous_frame}
                ]});
                let waited = call(&mut app, "play.wait_until", json!({"condition":settled}));
                assert_eq!(waited["satisfied"], true);
                let expected = call(
                    &mut app,
                    "play.expect",
                    json!({"assertions":[{"name":"weather and renderer settled","condition":settled}]}),
                );
                assert_eq!(expected["pass"], true);
            }
            let weather = call(&mut app, "render.get_weather", json!({}));
            let lights = call(&mut app, "render.lights", json!({}));
            let shot = call(
                &mut app,
                "seeing.screenshot",
                json!({"target":"offscreen","size":[320,180],"calibration":"neutral"}),
            );
            let clouds = call(&mut app, "render.get_clouds", json!({}));
            if verify {
                let shadow_map = clouds["shadow_map"]["enabled"].as_bool().expect("map switch");
                call(&mut app, "render.set_clouds", json!({"shadow_map":!shadow_map}));
                let dirty = call(&mut app, "render.get_clouds", json!({}));
                assert_eq!(
                    dirty["direct_sun"]["renderer_frame"], clouds["direct_sun"]["renderer_frame"],
                    "the dirty-state query must not draw a replacement frame"
                );
                assert_eq!(
                    dirty["direct_sun"]["renderer_settled"], false,
                    "an unextracted agent edit must invalidate the renderer's settled state"
                );
                call(&mut app, "render.set_clouds", json!({"shadow_map":shadow_map}));
            }
            assert_eq!(call(&mut app, "demo.state", json!({}))["camera"], camera);
            assert_eq!(shot["width"], 320);
            assert_eq!(shot["height"], 180);
            assert!(!shot["png_base64"].as_str().expect("encoded PNG").is_empty());
            if let Ok(dir) = std::env::var("REGIA_DUMP_DIR") {
                let dir = std::path::PathBuf::from(dir);
                std::fs::create_dir_all(&dir).expect("capture directory");
                regia_test_utils::write_atomic(
                    &dir.join(format!("{tier}-{preset}.json")),
                    &serde_json::to_vec(&shot).expect("capture response"),
                )
                .expect("publish encoded capture");
            }
            eprintln!("{tier} {preset}: weather={weather} clouds={clouds} lights={lights}");
            rows.push((tier, coverage, clouds));
        }
    }
    if verify {
        for (tier, coverage, clouds) in &rows {
            assert!(
                clouds["direct_sun"].is_object(),
                "{tier} cover {coverage}: missing direct-sun diagnostic"
            );
            assert_eq!(
                clouds["direct_sun"]["map_active"],
                *tier == "High" && *coverage > 0.0
            );
            let beam = clouds["direct_sun"]["mean_transmittance_estimate"]
                .as_f64()
                .expect("beam estimate");
            if *coverage == 0.0 {
                assert_eq!(beam, 1.0, "clear beam compatibility");
            } else {
                assert!(beam <= 0.03, "opaque deck estimate retained {beam}");
            }
        }
        let clear_lux = rows[0].2["direct_sun"]["authored_illuminance_lux"]
            .as_f64()
            .expect("clear plain sun");
        let overcast_lux = rows[1].2["direct_sun"]["authored_illuminance_lux"]
            .as_f64()
            .expect("overcast plain sun");
        assert!(clear_lux > 0.0, "fixture must have a clear noon sun");
        assert_eq!(
            overcast_lux, 0.0,
            "plain tier must remove the opaque deck's direct beam"
        );
    }
    drop(app);
    std::fs::remove_dir_all(project).expect("remove fixture");
}
