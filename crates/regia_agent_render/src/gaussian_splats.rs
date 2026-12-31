// SPDX-License-Identifier: MPL-2.0
//! Asynchronous cooked capture loading and runtime splat controls.
use crate::{
    jobs::{JobHandle, JobRegistry},
    protocol::{INVALID_PARAMS, RpcError},
};
use regia_app::prelude::{Resource, World, bevy_ecs};
use regia_asset::gaussian_splats::{MAX_SPLAT_BYTES, MAX_SPLATS, SPLAT_TYPE_PATH, SplatAsset};
use regia_render::gaussian_splats::SplatScene;
use serde_json::{Value, json};
use std::{
    io::Read,
    sync::{Arc, Mutex, mpsc},
};

type LoadResult = Result<Arc<SplatAsset>, (&'static str, String)>;
#[doc(hidden)]
#[derive(Resource)]
pub struct Pending {
    pub receiver: Mutex<mpsc::Receiver<LoadResult>>,
    pub job: JobHandle,
}
fn error(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "see agents/gaussian-splats.md")
}
fn read_capture(path: &std::path::Path) -> LoadResult {
    let mut bytes = Vec::new();
    let limit = MAX_SPLAT_BYTES as u64 + 1024 * 1024;
    let file = std::fs::File::open(path).map_err(|e| ("splat_io", e.to_string()))?;
    if !file
        .metadata()
        .map_err(|e| ("splat_io", e.to_string()))?
        .is_file()
    {
        return Err(("splat_io", "capture must be a regular file".into()));
    }
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| ("splat_io", e.to_string()))?;
    if bytes.len() as u64 > limit {
        return Err(("splat_limit", "capture exceeds file limit".into()));
    }
    let payload = if bytes.starts_with(b"FCKD") {
        let (header, payload) =
            regia_asset::decode_cooked_file(&bytes).map_err(|e| ("splat_header", e.to_string()))?;
        if header.type_tag != regia_core::id::TypePathHash::of(SPLAT_TYPE_PATH) {
            return Err(("splat_type", "cooked payload is not a Gaussian capture".into()));
        }
        payload
    } else {
        &bytes
    };
    SplatAsset::decode(payload)
        .map(Arc::new)
        .map_err(|e| (e.0, e.to_string()))
}
/// `splat.load`: starts one bounded read/decode worker and publishes only a validated capture.
#[tracing::instrument(skip_all)]
pub fn load(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    advance(world);
    if world.contains_resource::<Pending>() {
        return Err(error("splat_busy", "a capture is already loading"));
    }
    let rel = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| error("splat_bad_param", "path must be a string"))?;
    let path = crate::req_path::project_file(world, "path", rel)?;
    let (id, job) = world
        .get_resource_or_insert_with::<JobRegistry>(Default::default)
        .start("splats", "Load Gaussian capture", true);
    let (sender, receiver) = mpsc::sync_channel(1);
    let worker_job = job.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("splat-load".into())
        .spawn(move || {
            worker_job.progress(Some(0.0), "Reading capture");
            let result = read_capture(&path);
            let _ = sender.send(result);
        })
    {
        job.fail("splat_thread", e.to_string());
        return Err(error("splat_thread", e.to_string()));
    }
    world.insert_resource(Pending {
        receiver: Mutex::new(receiver),
        job,
    });
    Ok(json!({"job": id}))
}
/// Publishes a completed load on the world thread; cancellation preserves the previous capture.
pub fn advance(world: &mut World) {
    let Some(pending) = world.get_resource::<Pending>() else {
        return;
    };
    let result = pending
        .receiver
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .try_recv();
    let result = match result {
        Ok(result) => result,
        Err(mpsc::TryRecvError::Empty) => return,
        Err(mpsc::TryRecvError::Disconnected) => Err(("splat_thread", "capture worker disconnected".into())),
    };
    let Some(pending) = world.remove_resource::<Pending>() else {
        return;
    };
    if pending.job.cancel_requested() {
        pending.job.finish_as(json!({}), true);
        return;
    }
    match result {
        Ok(asset) => {
            let result = json!({"count": asset.splats().len(), "degree": asset.degree()});
            world
                .get_resource_or_insert_with::<SplatScene>(Default::default)
                .asset = Some(asset);
            if let Some(mut hold) = world.get_resource_mut::<regia_render::scene_hold::SceneHold>() {
                hold.refresh();
            }
            pending.job.finish(result);
        }
        Err((code, message)) => pending.job.fail(code, message),
    }
}
/// `splat.inspect`: resident CPU data and completed GPU timestamps; no fabricated timing values.
pub fn inspect(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    advance(world);
    let scene = world.get_resource::<SplatScene>().cloned().unwrap_or_default();
    let stats = world
        .get_resource::<regia_render::RuntimeRenderer>()
        .map(|r| r.0.gaussian_splat_stats())
        .unwrap_or_default();
    Ok(
        json!({"count":scene.asset.as_ref().map_or(0, |a| a.splats().len()), "degree":scene.asset.as_ref().map(|a| a.degree()),
        "enabled":scene.settings.enabled,"max_splats":scene.settings.max_splats,"rendered_count":stats.count,
        "sort_ms":stats.sort_ms,"raster_ms":stats.raster_ms,"loading":world.contains_resource::<Pending>()}),
    )
}
/// `splat.set`: validates all fields before mutating runtime quality.
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut scene = world.get_resource::<SplatScene>().cloned().unwrap_or_default();
    if let Some(value) = params.get("enabled") {
        scene.settings.enabled = if value.is_null() {
            None
        } else {
            Some(
                value
                    .as_bool()
                    .ok_or_else(|| error("splat_bad_param", "enabled must be boolean or null"))?,
            )
        };
    }
    if let Some(value) = params.get("max_splats") {
        let count = value
            .as_u64()
            .filter(|n| *n <= MAX_SPLATS as u64)
            .ok_or_else(|| error("splat_bad_param", "max_splats must be 0..1000000"))?;
        scene.settings.max_splats = count as u32;
    }
    world.insert_resource(scene);
    if let Some(mut hold) = world.get_resource_mut::<regia_render::scene_hold::SceneHold>() {
        hold.refresh();
    }
    inspect(world, &Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_app::{App, MinimalPlugins};
    use regia_asset::gaussian_splats::GaussianSplat;
    // The dispatcher links its own build of this module, so its types are the ones to name.
    use regia_agent::internals::gaussian_splats::{Pending, advance};
    fn rpc(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        match crate::call_local(world, method, params, None) {
            crate::LocalReply::Done(result) => result,
            crate::LocalReply::Pending(_) => panic!("unexpected deferred reply"),
        }
    }
    fn complete(world: &mut World) {
        if let Some(pending) = world.get_resource_mut::<Pending>() {
            let result = pending
                .receiver
                .lock()
                .expect("valid test fixture")
                .recv()
                .expect("valid test fixture");
            let (tx, rx) = mpsc::sync_channel(1);
            tx.send(result).expect("valid test fixture");
            *pending.receiver.lock().expect("valid test fixture") = rx;
        }
        advance(world);
    }
    #[test]
    fn gaussian_agent_load_inspect_toggle_and_failed_replacement() {
        let root = regia_test_utils::unique_temp_dir("splat-agent");
        std::fs::create_dir_all(&root).expect("valid test fixture");
        let bytes = SplatAsset::new(0, vec![GaussianSplat::default(); 3])
            .expect("valid test fixture")
            .encode()
            .expect("valid test fixture");
        std::fs::write(root.join("capture.tmp"), &bytes).expect("valid test fixture");
        std::fs::rename(root.join("capture.tmp"), root.join("capture.gsplat")).expect("valid test fixture");
        let mut world = World::new();
        world.init_resource::<regia_app::Time>();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(root.clone()),
        });
        let loaded =
            rpc(&mut world, "splat.load", json!({"path":"capture.gsplat"})).expect("valid test fixture");
        assert!(
            loaded["job"]
                .as_str()
                .expect("valid test fixture")
                .starts_with("splats:")
        );
        complete(&mut world);
        let stats = rpc(&mut world, "splat.inspect", json!({})).expect("valid test fixture");
        assert_eq!(stats["count"], 3);
        assert_eq!(stats["degree"], 0);
        assert!(stats["sort_ms"].is_null());
        let before = rpc(&mut world, "splat.set", json!({"enabled":false,"max_splats":2}))
            .expect("valid test fixture");
        assert_eq!(before["enabled"], false);
        assert_eq!(before["max_splats"], 2);
        let error = rpc(
            &mut world,
            "splat.set",
            json!({"enabled":true,"max_splats":"invalid"}),
        )
        .expect_err("invalid test fixture");
        assert_eq!(error.data.expect("valid test fixture")["code"], "splat_bad_param");
        assert_eq!(
            rpc(&mut world, "splat.inspect", json!({})).expect("valid test fixture"),
            before
        );
        let reset =
            rpc(&mut world, "splat.set", json!({"enabled":null,"max_splats":0})).expect("valid test fixture");
        assert!(reset["enabled"].is_null());
        assert_eq!(reset["max_splats"], 0);
        std::fs::write(root.join("invalid.gsplat"), b"invalid").expect("valid test fixture");
        rpc(&mut world, "splat.load", json!({"path":"invalid.gsplat"})).expect("valid test fixture");
        complete(&mut world);
        assert_eq!(
            rpc(&mut world, "splat.inspect", json!({})).expect("valid test fixture")["count"],
            3
        );
        assert!(rpc(&mut world, "splat.load", json!({"path":"../escape.gsplat"})).is_err());
        std::fs::remove_dir_all(root).expect("valid test fixture");
    }
    #[test]
    fn gaussian_agent_cancel_preserves_capture() {
        let mut world = World::new();
        let (id, job) = world
            .get_resource_or_insert_with::<JobRegistry>(Default::default)
            .start("splats", "test", true);
        let (tx, rx) = mpsc::sync_channel(1);
        world.insert_resource(Pending {
            receiver: Mutex::new(rx),
            job,
        });
        rpc(&mut world, "agent.job_cancel", json!({"job":id})).expect("valid test fixture");
        tx.send(Ok(Arc::new(
            SplatAsset::new(0, vec![GaussianSplat::default()]).expect("valid test fixture"),
        )))
        .expect("valid test fixture");
        advance(&mut world);
        assert_eq!(
            rpc(&mut world, "splat.inspect", json!({})).expect("valid test fixture")["count"],
            0
        );
    }
    #[test]
    fn gaussian_agent_cooked_envelope_checks_type_and_payload() {
        let root = regia_test_utils::unique_temp_dir("splat-cooked-agent");
        std::fs::create_dir_all(&root).expect("project");
        let asset = SplatAsset::new(0, vec![GaussianSplat::default()]).expect("asset");
        let bytes = asset.encode().expect("payload");
        let mut header = regia_asset::CookedHeader {
            format_version: regia_asset::COOKED_FORMAT_VERSION,
            type_tag: regia_core::id::TypePathHash::of(SPLAT_TYPE_PATH),
            asset_id: regia_asset::AssetId(regia_core::id::Guid::from_u128(0x15477)),
            importer_version: regia_asset::pack_importer_version(1, 5, 0),
            dependencies: vec![],
            payload_len: bytes.len() as u64,
        };
        let path = root.join("capture.cooked");
        std::fs::write(
            &path,
            regia_asset::encode_cooked_file(&header, &bytes).expect("envelope"),
        )
        .expect("write");
        assert_eq!(*read_capture(&path).expect("typed capture"), asset);
        header.type_tag = regia_asset::AssetTypeTag::mesh().0;
        std::fs::write(
            &path,
            regia_asset::encode_cooked_file(&header, &bytes).expect("envelope"),
        )
        .expect("write");
        assert_eq!(read_capture(&path).expect_err("wrong type").0, "splat_type");
        header.type_tag = regia_core::id::TypePathHash::of(SPLAT_TYPE_PATH);
        let mut invalid = bytes;
        *invalid.last_mut().expect("record byte") ^= 1;
        std::fs::write(
            &path,
            regia_asset::encode_cooked_file(&header, &invalid).expect("envelope"),
        )
        .expect("write");
        assert_eq!(
            read_capture(&path).expect_err("corrupt record").0,
            "splat_checksum"
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }
    #[test]
    fn gaussian_runtime_format_fuzz_round_trips_accepted_mutations() {
        let target = crate::fuzz_targets::target("gaussian_splat_parse").expect("registered target");
        let report = crate::fuzz_targets::run(target, None, 0x15477, 1000).expect("valid fixture");
        assert!(report.is_clean(), "{report:?}");
        assert!(report.accepted + report.rejected > 0);
    }
    #[test]
    fn gaussian_agent_screenshot_expect_and_wait_use_the_rendered_capture() {
        use regia_core::math::Vec3;
        use regia_render::{
            AntiAliasing, Camera, PostSettings, RenderPlugin, RenderProfilePreset, RenderSettings,
        };
        use regia_scene::{GlobalTransform, Transform};
        let root = regia_test_utils::unique_temp_dir("splat-agent-render");
        std::fs::create_dir_all(&root).expect("project");
        let mut s = GaussianSplat {
            scale: [0.4; 3],
            opacity: 0.8,
            ..Default::default()
        };
        s.sh[0] = [100.0, 10.0, 2.0];
        let bytes = SplatAsset::new(0, vec![s])
            .expect("asset")
            .encode()
            .expect("bytes");
        std::fs::write(root.join("capture.tmp"), bytes).expect("write");
        std::fs::rename(root.join("capture.tmp"), root.join("capture.gsplat")).expect("publish");
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, RenderPlugin { headless: true }));
        let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopLow);
        settings.profile.anti_aliasing = AntiAliasing::None;
        settings.post = PostSettings::golden_deterministic();
        settings.post.exposure_ev = 0.0;
        settings.fog.enabled = false;
        app.insert_resource(settings);
        app.insert_resource(regia_render::Environment::new(false, 0.0));
        app.insert_resource(crate::AgentSettings {
            project_dir: Some(root.clone()),
        });
        let transform = Transform::from_translation(Vec3::new(0.0, 0.0, 3.0));
        app.world_mut().spawn((
            GlobalTransform(transform.compute_affine()),
            transform,
            Camera {
                exposure_ev: Some(0.0),
                ..Default::default()
            },
        ));
        app.finish_plugins();
        rpc(app.world_mut(), "splat.load", json!({"path":"capture.gsplat"})).expect("load request");
        complete(app.world_mut());
        app.update();
        assert!(
            app.world()
                .resource::<regia_render::ExtractedFrame>()
                .quality
                .render_scale_permille
                < 1000,
            "the screenshot must exercise the scaled HDR path"
        );
        let predicate = json!({"resource":"Splats","path":"count","op":"eq","value":1});
        let expected = rpc(
            app.world_mut(),
            "play.expect",
            json!({"assertions":[{"condition":predicate.clone()}]}),
        )
        .expect("expect");
        assert_eq!(expected["pass"], true);
        let waiting = crate::call_local(
            app.world_mut(),
            "play.wait_until",
            json!({"condition":predicate}),
            None,
        );
        let crate::LocalReply::Pending(receiver) = waiting else {
            panic!("wait must register a frame waiter");
        };
        crate::playtest::advance_waiters(app.world_mut());
        let response = receiver.recv().expect("condition response");
        assert_eq!(response.result.expect("wait result")["satisfied"], true);
        let view = &app.world().resource::<regia_render::ExtractedFrame>().views[0];
        assert_eq!(view.camera.eye, [0.0, 0.0, 3.0]);
        let direction = Vec3::from_array(view.camera.target) - Vec3::from_array(view.camera.eye);
        assert_eq!(direction.normalize(), Vec3::NEG_Z);
        app.world_mut()
            .resource_mut::<regia_render::RuntimeRenderer>()
            .0
            .request_hdr_capture();
        let shot = json!({"target":"offscreen", "width":32, "height":24, "hud":false});
        let on = rpc(app.world_mut(), "seeing.screenshot", shot.clone()).expect("on screenshot");
        let device = app.world().resource::<regia_render::RenderDevice>().clone();
        let mut runtime = app.world_mut().resource_mut::<regia_render::RuntimeRenderer>();
        let hdr = runtime
            .0
            .take_hdr_capture(&device)
            .expect("HDR readback")
            .expect("HDR capture");
        let hdr_max = hdr.rgb.iter().map(|rgb| rgb[0]).fold(0.0_f32, f32::max);
        let depth = runtime
            .0
            .read_scene_depth(&device, 24, 18)
            .expect("scaled scene depth");
        let depth_min = depth.into_iter().fold(1.0_f32, f32::min);
        assert!(hdr_max > 1.0, "capture radiance must reach the HDR frame");
        assert_eq!(
            depth_min, 1.0,
            "the mesh-free capture must keep opaque depth clear"
        );
        let stats = rpc(app.world_mut(), "splat.inspect", json!({})).expect("stats");
        assert_eq!(stats["rendered_count"], 1);
        rpc(app.world_mut(), "splat.set", json!({"enabled":false})).expect("off");
        app.update();
        let off = rpc(app.world_mut(), "seeing.screenshot", shot).expect("off screenshot");
        assert!(on["png_base64"].as_str().is_some_and(|s| !s.is_empty()));
        assert_ne!(
            on["png_base64"], off["png_base64"],
            "protocol screenshots must see the toggle; HDR red maximum {hdr_max}, depth minimum {depth_min}"
        );
        drop(app);
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}
