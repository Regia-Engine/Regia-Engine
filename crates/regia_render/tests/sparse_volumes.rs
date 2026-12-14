// SPDX-License-Identifier: MPL-2.0
//! Sparse brick storage and traversal acceptance (ADR-11222); no golden images.
use regia_core::math::Vec3;
use regia_render::sparse_volumes::{SparseVolume, VolumeQuality, march};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn sparse_volume_roundtrip() -> TestResult {
    let n = 128usize;
    let mut dense = vec![[0.0; 4]; n * n * n];
    // 205 / 4096 occupied bricks = 5.005%, with all their interior samples nonzero.
    for brick in 0..205usize {
        let b = [brick % 16, brick / 16 % 16, brick / 256];
        for z in 0..8 {
            for y in 0..8 {
                for x in 0..8 {
                    let p = [b[0] * 8 + x, b[1] * 8 + y, b[2] * 8 + z];
                    dense[p[0] + n * (p[1] + n * p[2])] =
                        [((x + 3 * y + 5 * z) % 17 + 1) as f32 / 17.0, 0.2, 0.1, 0.0];
                }
            }
        }
    }
    let volume = SparseVolume::from_dense([128; 3], Vec3::ZERO, 1.0, &dense)?;
    assert_eq!(volume.brick_count(), 205);
    assert!(volume.bytes() as f64 <= 1.2 * 205.0 * 512.0 * 16.0);
    // Include brick seams, grid boundaries and empty-to-occupied transitions.
    for i in 0..12000usize {
        let p = Vec3::new(
            (i * 17 % 1280) as f32 / 10.0 - 0.4,
            (i * 71 % 1280) as f32 / 10.0 - 0.4,
            (i * 113 % 1280) as f32 / 10.0 - 0.4,
        );
        let base = p.floor().as_ivec3();
        let f = p - p.floor();
        let mut expected = [0.0; 4];
        for z in 0..2 {
            for y in 0..2 {
                for x in 0..2 {
                    let q = base + regia_core::math::IVec3::new(x, y, z);
                    if q.min_element() < 0 || q.max_element() >= 128 {
                        continue;
                    }
                    let w = if x == 0 { 1.0 - f.x } else { f.x }
                        * if y == 0 { 1.0 - f.y } else { f.y }
                        * if z == 0 { 1.0 - f.z } else { f.z };
                    let v = dense[q.x as usize + n * (q.y as usize + n * q.z as usize)];
                    for (out, value) in expected.iter_mut().zip(v) {
                        *out += w * value;
                    }
                }
            }
        }
        for (a, b) in volume.sample(p).into_iter().zip(expected) {
            assert!((a - b).abs() <= 1.0 / 1024.0, "{p:?}: {a} != {b}");
        }
    }
    Ok(())
}

#[test]
fn sparse_volume_empty_skip() -> TestResult {
    let mut dense = vec![[0.0; 4]; 128 * 8 * 8];
    for z in 0..8 {
        for y in 0..8 {
            for x in 64..72 {
                dense[x + 128 * (y + 8 * z)] = [0.1, 0.0, 0.0, 0.0];
            }
        }
    }
    let volume = SparseVolume::from_dense([128, 8, 8], Vec3::ZERO, 1.0, &dense)?;
    for (origin, dir) in [
        (Vec3::new(-1.0, 3.0, 3.0), Vec3::X),
        (Vec3::new(129.0, 3.0, 3.0), -Vec3::X),
    ] {
        let a = march(&volume, origin, dir, 200.0, VolumeQuality::default());
        assert_eq!(a.occupied_bricks, 1);
        assert_eq!(a.empty_bricks, 15);
        assert!(a.voxel_samples <= 32, "{}", a.voxel_samples);
        assert!(a.transmittance < 1.0);
    }
    Ok(())
}

#[test]
fn sparse_volume_off_is_identical() -> TestResult {
    let device = regia_render::RenderDevice::shared_headless()?;
    let scene = regia_render::LabScene {
        width: 32,
        height: 24,
        eye: [0.0, 0.0, 3.0],
        target: [0.0; 3],
        fov_y: 0.9,
        near: 0.1,
        far: 20.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 0.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(regia_render::PostSettings::golden_deterministic()),
        directional: regia_render::DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: vec![],
        materials: vec![],
        meshes: vec![],
    };
    let mut renderer = regia_render::FrameRenderer::new();
    let baseline = renderer
        .render_offscreen(&device, &scene.as_frame_scene())?
        .pixels;
    renderer.set_sparse_volumes(&[], VolumeQuality::default());
    let after = renderer
        .render_offscreen(&device, &scene.as_frame_scene())?
        .pixels;
    assert_eq!(baseline, after);
    renderer.set_sparse_volumes(
        &[],
        VolumeQuality {
            steps: 1,
            shadow_res: 1,
        },
    );
    let low_quality_off = renderer
        .render_offscreen(&device, &scene.as_frame_scene())?
        .pixels;
    assert_eq!(
        baseline, low_quality_off,
        "quality with no field must remain byte-identical"
    );
    let field = SparseVolume::from_dense(
        [8; 3],
        Vec3::splat(-0.5),
        0.125,
        &[[1.0, 100000.0, 0.0, 0.0]; 512],
    )?;
    let instance = regia_render::sparse_volumes::SparseVolumeInstance {
        field: std::sync::Arc::new(field),
        albedo: [0.0; 3],
        asymmetry: 0.0,
    };
    renderer.set_sparse_volumes(&[instance], VolumeQuality::default());
    let on = renderer
        .render_offscreen(&device, &scene.as_frame_scene())?
        .pixels;
    assert_ne!(
        on, baseline,
        "nonempty emissive volume must change the real frame"
    );
    renderer.set_sparse_volumes(&[], VolumeQuality::default());
    let removed = renderer
        .render_offscreen(&device, &scene.as_frame_scene())?
        .pixels;
    assert_eq!(
        removed, baseline,
        "removing the volume must restore the original frame"
    );
    let layer = |z: f32, color: [f32; 3]| -> Result<_, regia_render::sparse_volumes::VolumeError> {
        let field = SparseVolume::from_dense(
            [8; 3],
            Vec3::new(-0.5, -0.5, z),
            0.125,
            &[[1.0, color[0], color[1], color[2]]; 512],
        )?;
        Ok(regia_render::sparse_volumes::SparseVolumeInstance {
            field: std::sync::Arc::new(field),
            albedo: [0.0; 3],
            asymmetry: 0.0,
        })
    };
    let near = layer(0.5, [0.0, 0.0, 1.0])?;
    let far = layer(-1.5, [1.0, 0.0, 0.0])?;
    renderer.set_sparse_volumes(&[near.clone(), far.clone()], VolumeQuality::default());
    let first = renderer
        .render_offscreen(&device, &scene.as_frame_scene())?
        .pixels;
    let center = ((scene.height / 2 * scene.width + scene.width / 2) * 4) as usize;
    assert!(
        first[center + 2] > first[center],
        "near blue medium must dominate attenuated far red medium"
    );
    assert!(
        first[center] < 250 && first[center + 2] < 250,
        "ordering regression must compare unsaturated channels"
    );
    renderer.set_sparse_volumes(&[far, near], VolumeQuality::default());
    let reverse = renderer
        .render_offscreen(&device, &scene.as_frame_scene())?
        .pixels;
    assert_eq!(
        first, reverse,
        "disjoint volumes must draw back to front regardless of entity order"
    );
    Ok(())
}

#[test]
fn conservative_points_include_boundary_and_one_cell_axes() -> TestResult {
    for dims in [[1, 1, 1], [3, 2, 1], [9, 7, 5]] {
        let max = Vec3::from_array(dims.map(|d| d as f32));
        let points = [Vec3::ZERO, max, max * 0.5, Vec3::new(0.25, 0.5, 0.75)];
        let volume = SparseVolume::from_points(dims, Vec3::ZERO, 1.0, points, 0.125)?;
        assert!((volume.total_density() - 0.5).abs() < 1e-6);
        assert_eq!(volume.origin(), Vec3::splat(0.5));
    }
    assert!(SparseVolume::from_dense([0, 1, 1], Vec3::ZERO, 1.0, &[]).is_err());
    assert!(SparseVolume::from_dense([1; 3], Vec3::ZERO, 1.0, &[[f32::NAN; 4]]).is_err());
    assert!(SparseVolume::from_points([1; 3], Vec3::ZERO, 1.0, [Vec3::splat(2.0)], 1.0).is_err());
    Ok(())
}

#[test]
fn temperature_emission_is_sparse_and_cools_to_red() -> TestResult {
    let hot = regia_render::sparse_volumes::blackbody_emission(3500.0, 1.0)?;
    let cold = regia_render::sparse_volumes::blackbody_emission(900.0, 1.0)?;
    assert!(hot[1] > cold[1] && hot[2] > cold[2]);
    let volume = SparseVolume::from_temperature([8; 3], Vec3::ZERO, 1.0, &[0.0; 512], &[2000.0; 512], 10.0)?;
    assert_eq!(volume.brick_count(), 0);
    assert!(regia_render::sparse_volumes::blackbody_emission(f32::NAN, 1.0).is_err());
    Ok(())
}

#[test]
fn extraction_copies_volume_quality_and_clears_removed_entities() -> TestResult {
    use regia_app::prelude::*;
    let mut app = App::new();
    app.init_resource::<regia_render::ExtractedFrame>();
    let quality = VolumeQuality {
        steps: 128,
        shadow_res: 8,
    };
    app.insert_resource(quality);
    let field = std::sync::Arc::new(SparseVolume::from_dense(
        [8; 3],
        Vec3::ZERO,
        1.0,
        &[[0.1, 0.0, 0.0, 0.0]; 512],
    )?);
    let entity = app
        .world_mut()
        .spawn(regia_render::sparse_volumes::SparseVolumeInstance {
            field: field.clone(),
            albedo: [0.9; 3],
            asymmetry: 0.2,
        })
        .id();
    app.add_systems(Render, regia_render::extract_frame);
    app.update();
    let frame = app.world().resource::<regia_render::ExtractedFrame>();
    assert_eq!(frame.sparse_volumes.len(), 1);
    assert!(std::sync::Arc::ptr_eq(&frame.sparse_volumes[0].field, &field));
    assert_eq!(frame.volume_quality, quality);
    app.world_mut()
        .entity_mut(entity)
        .insert(regia_scene::components::InheritedVisibility(false));
    app.update();
    assert!(
        app.world()
            .resource::<regia_render::ExtractedFrame>()
            .sparse_volumes
            .is_empty()
    );
    app.world_mut()
        .entity_mut(entity)
        .remove::<regia_scene::components::InheritedVisibility>();
    app.update();
    assert_eq!(
        app.world()
            .resource::<regia_render::ExtractedFrame>()
            .sparse_volumes
            .len(),
        1
    );
    app.world_mut().despawn(entity);
    app.update();
    assert!(
        app.world()
            .resource::<regia_render::ExtractedFrame>()
            .sparse_volumes
            .is_empty()
    );
    Ok(())
}

/// Two instances sharing one `Arc` have the same bounds center, so the renderer's back-to-front
/// sort falls back to the extracted index: extraction must order by entity id, not by archetype
/// (query) order, or adding an unrelated component to one entity swaps the premultiplied blend.
#[test]
fn extraction_orders_equal_center_volumes_by_entity() -> TestResult {
    use regia_app::prelude::*;
    use regia_scene::components::InheritedVisibility;
    let mut app = App::new();
    app.init_resource::<regia_render::ExtractedFrame>();
    let field = std::sync::Arc::new(SparseVolume::from_dense(
        [8; 3],
        Vec3::ZERO,
        1.0,
        &[[0.1, 0.0, 0.0, 0.0]; 512],
    )?);
    let red = [1.0, 0.0, 0.0];
    let blue = [0.0, 0.0, 1.0];
    let first = app
        .world_mut()
        .spawn(regia_render::sparse_volumes::SparseVolumeInstance {
            field: field.clone(),
            albedo: red,
            asymmetry: 0.0,
        })
        .id();
    let second = app
        .world_mut()
        .spawn(regia_render::sparse_volumes::SparseVolumeInstance {
            field: field.clone(),
            albedo: blue,
            asymmetry: 0.0,
        })
        .id();
    // Bevy documents that `Entity::to_bits` has no guaranteed structure, so the entity
    // spawned second can sort first. Expect the id order, not the spawn order.
    assert_ne!(
        first.to_bits(),
        second.to_bits(),
        "two live entities must not share to_bits"
    );
    let (low, low_albedo, high, high_albedo) = if first.to_bits() < second.to_bits() {
        (first, red, second, blue)
    } else {
        (second, blue, first, red)
    };
    let expect = vec![low_albedo, high_albedo];
    app.add_systems(Render, regia_render::extract_frame);
    let order = |app: &App| -> Vec<[f32; 3]> {
        app.world()
            .resource::<regia_render::ExtractedFrame>()
            .sparse_volumes
            .iter()
            .map(|v| v.albedo)
            .collect()
    };
    app.update();
    assert_eq!(order(&app), expect, "same archetype");
    // A visible-but-unrelated component moves that entity into another archetype.
    // Query order follows the archetype; id order must not.
    app.world_mut().entity_mut(low).insert(InheritedVisibility(true));
    app.update();
    assert_eq!(order(&app), expect, "lower id moved to another archetype");
    app.world_mut().entity_mut(low).remove::<InheritedVisibility>();
    app.world_mut().entity_mut(high).insert(InheritedVisibility(true));
    app.update();
    assert_eq!(order(&app), expect, "higher id moved to another archetype");
    Ok(())
}

#[test]
fn sparse_volume_composites_over_outdoor_fog_and_clouds() -> TestResult {
    let device = regia_render::RenderDevice::shared_headless()?;
    let mut quality = regia_render::FrameQuality::from_profile(&regia_render::RenderProfile::from_preset(
        regia_render::RenderProfilePreset::DesktopHigh,
    ));
    quality.gpu_driven = false;
    quality.ssao = regia_render::SsaoMode::Off;
    quality.volumetric_fog = true;
    quality.volumetric_clouds = true;

    let post = regia_render::PostSettings {
        auto_exposure: false,
        exposure_ev: 12.0,
        bloom: false,
        ..regia_render::PostSettings::golden_deterministic()
    };
    let scene = regia_render::LabScene {
        width: 64,
        height: 48,
        eye: [0.0, 2.0, 3.0],
        target: [0.0, 2.2, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: regia_render::DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: vec![],
        materials: vec![],
        meshes: vec![],
    };

    // Nearly opaque (exp(-50) ~ 0) pure-red emissive smoke block ~2 m in front of the camera,
    // covering the center pixel while leaving the corners clear. Emission 50 000/m over extinction
    // 50/m leaves about 1000 radiance, so at EV12 red stays below the tonemapper's clip and its
    // highlight crosstalk keeps green and blue at zero. A clipped plume (red 255) would hide any fog
    // or re-blend added on top of it, and its crosstalk lifts green and blue past the red check.
    let field = std::sync::Arc::new(SparseVolume::from_dense(
        [8; 3],
        Vec3::new(-0.4, 1.7, 0.5),
        0.125,
        &[[50.0, 50_000.0, 0.0, 0.0]; 512],
    )?);
    let instance = regia_render::sparse_volumes::SparseVolumeInstance {
        field,
        albedo: [0.0; 3],
        asymmetry: 0.0,
    };

    let mut frame = scene.as_frame_scene_with_quality(quality);
    frame.post = Some(&post);

    let mut renderer = regia_render::FrameRenderer::new();
    renderer.set_sparse_volumes(std::slice::from_ref(&instance), VolumeQuality::default());
    renderer.set_outdoor(regia_render::OutdoorParams::default());
    let no_outdoor = renderer.render_offscreen(&device, &frame)?.pixels;

    renderer.set_outdoor(regia_render::OutdoorParams {
        time: Some(regia_render::TimeOfDay::noon()),
        fog: regia_render::VolumetricFogSettings {
            density: 0.08,
            height_falloff: 0.0,
            history_weight: 0.0,
            albedo: [0.2, 0.5, 1.0],
            ..regia_render::VolumetricFogSettings::default()
        },
        clouds: regia_render::CloudSettings {
            coverage: 0.9,
            density: 0.08,
            altitude_bottom: 20.0,
            altitude_top: 80.0,
            ..regia_render::CloudSettings::default()
        },
        ..regia_render::OutdoorParams::default()
    });
    let with_outdoor = renderer.render_offscreen(&device, &frame)?.pixels;

    let px = |buf: &[u8], x: u32, y: u32| -> [u8; 4] {
        let i = ((y * scene.width + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    };

    let corner_off = px(&no_outdoor, 2, 2);
    let corner_on = px(&with_outdoor, 2, 2);
    assert!(
        corner_on[2].abs_diff(corner_off[2]) > 20 || corner_on[1].abs_diff(corner_off[1]) > 20,
        "outdoor fog/clouds must visibly change the unoccluded corner: off={corner_off:?} on={corner_on:?}"
    );

    let center_off = px(&no_outdoor, scene.width / 2, scene.height / 2);
    let center_on = px(&with_outdoor, scene.width / 2, scene.height / 2);
    assert!(
        center_off[0] > 150 && center_off[1] < 40 && center_off[2] < 40,
        "plume baseline must be clearly red: {center_off:?}"
    );
    for c in 0..3 {
        let diff = center_on[c].abs_diff(center_off[c]);
        assert!(
            diff <= 4,
            "near opaque plume must composite over distant outdoor fog/clouds (channel {c}: off={center_off:?} on={center_on:?})"
        );
    }

    // Held static-screen frames without outdoor fog/clouds must not accumulate the volume.
    renderer.set_outdoor(regia_render::OutdoorParams::default());
    let held_first = px(
        &renderer.render_offscreen(&device, &frame)?.pixels,
        scene.width / 2,
        scene.height / 2,
    );
    let mut held_last = held_first;
    for _ in 0..10 {
        held_last = px(
            &renderer.render_offscreen(&device, &frame)?.pixels,
            scene.width / 2,
            scene.height / 2,
        );
    }
    for c in 0..3 {
        assert!(
            held_last[c].abs_diff(held_first[c]) <= 2,
            "held static-screen frames must not re-blend sparse volume (first={held_first:?} last={held_last:?})"
        );
    }
    Ok(())
}

#[test]
fn sparse_volume_caches_ambient_and_shadow_across_camera_motion() -> TestResult {
    let device = regia_render::RenderDevice::shared_headless()?;
    let post = regia_render::PostSettings {
        auto_exposure: false,
        exposure_ev: 12.0,
        bloom: false,
        ..regia_render::PostSettings::golden_deterministic()
    };
    let mut scene = regia_render::LabScene {
        width: 32,
        height: 24,
        eye: [0.0, 0.0, 3.0],
        target: [0.0; 3],
        fov_y: 0.9,
        near: 0.1,
        far: 20.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post),
        directional: regia_render::DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 1_000.0),
        local_lights: vec![],
        materials: vec![],
        meshes: vec![],
    };

    // Baseline upload bytes on a camera-moving frame with no sparse volumes.
    let mut base_renderer = regia_render::FrameRenderer::new();
    scene.eye = [0.0, 0.0, 3.0];
    let _ = base_renderer.render_offscreen(&device, &scene.as_frame_scene())?;
    scene.eye = [0.0, 0.0, 3.1];
    let _ = base_renderer.render_offscreen(&device, &scene.as_frame_scene())?;
    let base_before = regia_render::frame_path_counters();
    scene.eye = [0.05, 0.0, 3.2];
    let _ = base_renderer.render_offscreen(&device, &scene.as_frame_scene())?;
    let base_delta = regia_render::frame_path_counters().since(base_before);

    // Dense 16^3 smoke sphere with probe GI and sun illumination.
    let n = 16usize;
    let mut dense = vec![[0.0; 4]; n * n * n];
    for z in 0..n {
        for y in 0..n {
            for x in 0..n {
                let p = Vec3::new(x as f32, y as f32, z as f32) - Vec3::splat(7.5);
                dense[x + n * (y + n * z)][0] = (1.0 - p.length() / 6.5).max(0.0) * 2.5;
            }
        }
    }
    let field = std::sync::Arc::new(SparseVolume::from_dense([16; 3], Vec3::splat(-0.8), 0.1, &dense)?);
    let instance = regia_render::sparse_volumes::SparseVolumeInstance {
        field,
        albedo: [0.9; 3],
        asymmetry: 0.0,
    };

    let sdf = regia_render::SdfScene::default();
    let mut gi = regia_render::GiField::new([-2.0; 3], [2.0; 3], [3, 3, 3])?;
    regia_render::update_irradiance(
        &mut gi,
        &sdf,
        regia_render::ProbeSun {
            direction: [0.0, -1.0, 0.0],
            color: [1.0; 3],
            illuminance: 2.0,
        },
        16,
        0.0,
    );
    gi.intensity = 0.05;

    let mut renderer = regia_render::FrameRenderer::new();
    renderer.set_gi_field(Some(gi.clone()));
    renderer.set_sparse_volumes(&[instance], VolumeQuality::default());

    // Warm up two frames with moving camera.
    scene.eye = [0.0, 0.0, 3.0];
    let _ = renderer.render_offscreen(&device, &scene.as_frame_scene())?;
    scene.eye = [0.0, 0.0, 3.1];
    let _ = renderer.render_offscreen(&device, &scene.as_frame_scene())?;

    // Third frame: only the camera moves; sun, GI and volume are unchanged.
    regia_render::trace_frame_path(true);
    let _ = regia_render::take_frame_path_events();
    let before = regia_render::frame_path_counters();
    scene.eye = [0.05, 0.0, 3.2];
    let steady = renderer
        .render_offscreen(&device, &scene.as_frame_scene())?
        .pixels;
    let delta = regia_render::frame_path_counters().since(before);
    let events = regia_render::take_frame_path_events();
    regia_render::trace_frame_path(false);

    let volume_bgs: Vec<_> = events
        .iter()
        .filter(|e| e.kind == regia_render::FramePathKind::BindGroup && e.label.contains("sparse volume"))
        .map(|e| e.label.as_str())
        .collect();
    assert!(
        volume_bgs.is_empty(),
        "steady camera-move frame must not allocate sparse volume bind groups: {volume_bgs:?}"
    );
    // An 8^3 Rgba32Float ambient grid upload is 512 * 16 = 8192 bytes; cached frames upload only Params.
    assert!(
        delta.upload_bytes < base_delta.upload_bytes + 4096,
        "steady camera-move frame must not re-upload the 8^3 ambient texture: vol={} base={}",
        delta.upload_bytes,
        base_delta.upload_bytes
    );

    // Invalidating the GI field must update the rendered volume.
    let mut brighter_gi = gi;
    brighter_gi.intensity = 2.5;
    renderer.set_gi_field(Some(brighter_gi));
    let lit_gi = renderer
        .render_offscreen(&device, &scene.as_frame_scene())?
        .pixels;
    let center = ((scene.height / 2 * scene.width + scene.width / 2) * 4) as usize;
    assert!(
        lit_gi[center] > steady[center].saturating_add(10),
        "updating GI field must invalidate ambient cache: steady={} lit_gi={}",
        steady[center],
        lit_gi[center]
    );

    // Changing the sun direction must invalidate the coarse sun shadow cache.
    renderer.set_gi_field(None);
    scene.directional = regia_render::DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 25_000.0);
    let sun_top = renderer
        .render_offscreen(&device, &scene.as_frame_scene())?
        .pixels;
    scene.directional = regia_render::DirectionalLightUniform::new([0.0, 1.0, 0.0], [1.0; 3], 25_000.0);
    let sun_bottom = renderer
        .render_offscreen(&device, &scene.as_frame_scene())?
        .pixels;
    let top_px = ((scene.height / 3 * scene.width + scene.width / 2) * 4) as usize;
    let bot_px = (((scene.height * 2 / 3) * scene.width + scene.width / 2) * 4) as usize;
    assert!(
        sun_top[top_px] > sun_top[bot_px],
        "top-lit smoke ball must be brighter on top: top={} bot={}",
        sun_top[top_px],
        sun_top[bot_px]
    );
    assert!(
        sun_bottom[bot_px] > sun_bottom[top_px],
        "bottom-lit smoke ball must be brighter on bottom after shadow invalidation: top={} bot={}",
        sun_bottom[top_px],
        sun_bottom[bot_px]
    );
    Ok(())
}
