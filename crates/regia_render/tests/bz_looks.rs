// SPDX-License-Identifier: MPL-2.0
//! Blend ordering and local-light look regressions (ADR-11038); no golden blessing required.
use regia_render::{
    ALPHA_ADDITIVE, ALPHA_BLEND, DirectionalLightUniform, FogSettings, FrameQuality, FrameRenderer,
    LabMaterial, LabMesh, LabScene, LabVertex, RenderDevice, RenderOverride,
};

// Keep lavapipe device work serial inside this test binary on the shared build host.
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn device() -> (std::sync::MutexGuard<'static, ()>, RenderDevice) {
    let guard = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (guard, RenderDevice::shared_headless().expect("headless device"))
}

fn quad(z: f32, material: usize) -> LabMesh {
    LabMesh {
        vertices: [
            ([-2.0, -2.0, z], [0.0, 1.0]),
            ([2.0, -2.0, z], [1.0, 1.0]),
            ([2.0, 2.0, z], [1.0, 0.0]),
            ([-2.0, 2.0, z], [0.0, 0.0]),
        ]
        .map(|(p, uv)| LabVertex::from_pos_normal_uv(p, [0.0, 0.0, 1.0], uv))
        .to_vec(),
        indices: vec![0, 1, 2, 0, 2, 3],
        material,
        ..LabMesh::unskinned()
    }
}
fn scene() -> LabScene {
    LabScene {
        width: 48,
        height: 48,
        eye: [0.0, 0.0, 5.0],
        target: [0.0; 3],
        fov_y: 0.8,
        near: 0.1,
        far: 100.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 0.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.0, 0.0, -1.0], [0.0; 3], 0.0),
        local_lights: vec![],
        materials: vec![],
        meshes: vec![],
    }
}
fn centre(pixels: &[u8]) -> [u8; 3] {
    let offset = (24 * 48 + 24) * 4;
    [pixels[offset], pixels[offset + 1], pixels[offset + 2]]
}
#[test]
fn blend_order_overrides_depth_on_both_submission_paths() {
    let (_gpu, device) = device();
    let mut lab = scene();
    lab.materials = vec![
        LabMaterial {
            base_color: [1.0, 0.0, 0.0, 0.6],
            unlit: true,
            alpha_mode: ALPHA_BLEND,
            fog: false,
            ..LabMaterial::default()
        },
        LabMaterial {
            base_color: [0.0, 1.0, 0.0, 0.6],
            unlit: true,
            alpha_mode: ALPHA_BLEND,
            fog: false,
            ..LabMaterial::default()
        },
    ];
    // Red is nearer; default depth sorting puts it on top.
    lab.meshes = vec![quad(1.0, 0), quad(0.0, 1)];
    let mut results = Vec::new();
    for gpu_driven in [false, true] {
        let frame = lab.as_frame_scene_with_quality(FrameQuality {
            gpu_driven,
            ..FrameQuality::LAB
        });
        let mut renderer = FrameRenderer::new();
        let base = renderer
            .render_offscreen(&device, &frame)
            .expect("default sort")
            .pixels;
        assert!(centre(&base)[0] > centre(&base)[1]);
        renderer.set_render_overrides([(
            frame.meshes[0].object_key,
            RenderOverride {
                sort_bias: -1,
                ..RenderOverride::default()
            },
        )]);
        let biased = renderer
            .render_offscreen(&device, &frame)
            .expect("ordered sort")
            .pixels;
        assert!(centre(&biased)[1] > centre(&biased)[0]);
        renderer.set_render_overrides([]);
        assert_eq!(
            base,
            renderer.render_offscreen(&device, &frame).expect("clear").pixels
        );
        results.push(biased);
    }
    assert_eq!(results[0], results[1]);
}
#[test]
fn black_additive_surface_adds_no_fog_radiance() {
    let (_gpu, device) = device();
    let mut lab = scene();
    lab.materials.push(LabMaterial {
        alpha_mode: ALPHA_ADDITIVE,
        base_color: [0.0; 4],
        ..LabMaterial::default()
    });
    for aerial in [false, true] {
        for gpu_driven in [false, true] {
            let mut renderer = FrameRenderer::new();
            let quality = FrameQuality {
                gpu_driven,
                ..FrameQuality::LAB
            };
            let mut frame = lab.as_frame_scene_with_quality(quality);
            frame.fog = FogSettings {
                enabled: true,
                sky_inscatter: aerial,
                density: 0.2,
                height_falloff: 0.0,
                color: [0.1, 0.6, 0.9],
                ..FogSettings::default()
            };
            let base = renderer
                .render_offscreen(&device, &frame)
                .expect("background")
                .pixels;
            lab.meshes.push(quad(0.0, 0));
            let mut frame = lab.as_frame_scene_with_quality(quality);
            frame.fog = FogSettings {
                enabled: true,
                sky_inscatter: aerial,
                density: 0.2,
                height_falloff: 0.0,
                color: [0.1, 0.6, 0.9],
                ..FogSettings::default()
            };
            let additive = renderer
                .render_offscreen(&device, &frame)
                .expect("additive")
                .pixels;
            assert_eq!(
                centre(&base),
                centre(&additive),
                "aerial={aerial}, gpu={gpu_driven}"
            );
            lab.meshes.clear();
        }
    }
}

#[test]
fn spotlight_lobes_and_cone_reach_both_submission_paths() {
    use regia_render::{LabLocalLight, LabSpotLight, SpotLightLobes, light_profiles::LightExtras};
    let (_gpu, device) = device();
    let mut lab = scene();
    lab.materials.push(LabMaterial {
        base_color: [1.0; 4],
        roughness: 0.45,
        fog: false,
        ..LabMaterial::default()
    });
    lab.meshes.push(quad(0.0, 0));
    lab.local_lights.push(LabLocalLight::Spot(LabSpotLight {
        position: [0.0, 0.0, 3.0],
        direction: [0.0, 0.0, -1.0],
        color: [1.0; 3],
        intensity: 4.0,
        range: 20.0,
        inner_angle: 0.05,
        outer_angle: 0.6,
        cast_shadows: false,
        source_radius: None,
    }));
    let styles = [
        SpotLightLobes {
            diffuse_color: [1.0, 0.0, 0.0],
            specular_color: [0.0; 3],
            cone_falloff: 1.0,
        },
        SpotLightLobes {
            diffuse_color: [0.0; 3],
            specular_color: [0.0, 0.0, 1.0],
            cone_falloff: 1.0,
        },
        SpotLightLobes {
            diffuse_color: [1.0, 0.0, 0.0],
            specular_color: [0.0; 3],
            cone_falloff: 4.0,
        },
        SpotLightLobes {
            diffuse_color: [1.0, 0.0, 0.0],
            specular_color: [0.0; 3],
            cone_falloff: 0.0,
        },
    ];
    use regia_render::forward_lite::ForwardLite;
    for tier in [ForwardLite::Off, ForwardLite::Low, ForwardLite::High] {
        let mut paths = Vec::new();
        for gpu_driven in [false, true] {
            let frame = lab.as_frame_scene_with_quality(FrameQuality {
                gpu_driven,
                ..FrameQuality::LAB
            });
            let mut renderer = FrameRenderer::new();
            renderer.set_forward_lite(Some(tier));
            let mut images = Vec::new();
            for style in styles {
                let mut extras = LightExtras::default();
                extras.spot_lobes.push(Some(style));
                renderer.set_light_extras(extras);
                images.push(
                    renderer
                        .render_offscreen(&device, &frame)
                        .expect("styled spot")
                        .pixels,
                );
            }
            let diffuse = centre(&images[0]);
            let specular = centre(&images[1]);
            assert!(
                diffuse[0] > 10 && diffuse[0] > diffuse[2] + 10,
                "diffuse {diffuse:?}"
            );
            assert!(
                specular[2] > 10 && specular[2] > specular[0] + 10,
                "specular {specular:?}"
            );
            let shoulder = ((24 * 48 + 36) * 4) as usize;
            assert!(
                images[0][shoulder] > images[2][shoulder] + 5,
                "cone exponent changes shoulder"
            );
            assert!(
                images[3][shoulder] > images[0][shoulder] + 5,
                "zero exponent gives a hard cone"
            );
            let outside = ((45 * 48 + 45) * 4) as usize;
            assert_eq!(
                images[3][outside], images[0][outside],
                "zero exponent does not light outside the outer cone"
            );
            paths.push(images);
        }
        assert_eq!(paths[0], paths[1], "CPU/GPU submission parity at {tier:?}");
    }
}

#[test]
fn polynomial_point_falloff_changes_pixels_and_keeps_cutoff() {
    use regia_render::{LabLocalLight, LabPointLight, PointLightFalloff, light_profiles::LightExtras};
    let (_gpu, device) = device();
    let mut lab = scene();
    lab.materials.push(LabMaterial {
        base_color: [1.0; 4],
        roughness: 1.0,
        fog: false,
        ..LabMaterial::default()
    });
    lab.meshes.push(quad(0.0, 0));
    lab.local_lights.push(LabLocalLight::Point(LabPointLight {
        position: [0.0, 0.0, 4.0],
        color: [1.0; 3],
        intensity: 4.0 * std::f32::consts::PI,
        radius: 20.0,
        cast_shadows: false,
        source_radius: None,
    }));
    use regia_render::forward_lite::ForwardLite;
    for tier in [ForwardLite::Off, ForwardLite::Low, ForwardLite::High] {
        let mut paths = Vec::new();
        for gpu_driven in [false, true] {
            let frame = lab.as_frame_scene_with_quality(FrameQuality {
                gpu_driven,
                ..FrameQuality::LAB
            });
            let mut renderer = FrameRenderer::new();
            renderer.set_forward_lite(Some(tier));
            let physical = renderer
                .render_offscreen(&device, &frame)
                .expect("physical")
                .pixels;
            let mut extras = LightExtras::default();
            extras.point_falloff.push(PointLightFalloff::Polynomial {
                coefficients: [0.0, 1.0, 0.0],
                reference_distance: 1.0,
            });
            renderer.set_light_extras(extras);
            let linear = renderer.render_offscreen(&device, &frame).expect("linear").pixels;
            assert!(centre(&linear)[0] > centre(&physical)[0] + 10);
            let mut clipped_lights = lab.local_lights.clone();
            if let LabLocalLight::Point(light) = &mut clipped_lights[0] {
                light.radius = 2.0; // The whole receiver is at least four meters away.
            }
            let mut outside = frame.clone();
            outside.local_lights = &clipped_lights;
            let clipped = renderer
                .render_offscreen(&device, &outside)
                .expect("outside radius")
                .pixels;
            outside.local_lights = &[];
            let unlit = renderer
                .render_offscreen(&device, &outside)
                .expect("no light")
                .pixels;
            assert_eq!(clipped, unlit, "polynomial retains the radius cutoff at {tier:?}");
            paths.push(linear);
        }
        assert_eq!(paths[0], paths[1], "CPU/GPU submission parity at {tier:?}");
    }
}

#[test]
fn runtime_light_styles_extract_reset_and_follow_budget_reordering() {
    use regia_app::prelude::*;
    use regia_render::{Camera, ExtractedFrame, PointLight, PointLightFalloff, SpotLight, SpotLightLobes};
    use regia_scene::{GlobalTransform, Transform};
    let mut app = App::new();
    app.init_resource::<ExtractedFrame>();
    app.add_systems(Render, regia_render::extract_frame);
    app.world_mut()
        .spawn((Camera::default(), Transform::default(), GlobalTransform::IDENTITY));
    let law = PointLightFalloff::Polynomial {
        coefficients: [0.0, 1.0, 0.0],
        reference_distance: 2.0,
    };
    let spot_style = SpotLightLobes {
        diffuse_color: [0.3, 0.1, 0.0],
        specular_color: [0.0, 0.2, 0.5],
        cone_falloff: 3.0,
    };
    let point = app
        .world_mut()
        .spawn((PointLight::default(), law, GlobalTransform::IDENTITY))
        .id();
    let spot = app
        .world_mut()
        .spawn((SpotLight::default(), spot_style, GlobalTransform::IDENTITY))
        .id();
    app.update();
    let frame = app.world().resource::<ExtractedFrame>();
    let pi = frame
        .local_light_entities
        .iter()
        .position(|e| *e == point)
        .expect("point");
    let si = frame
        .local_light_entities
        .iter()
        .position(|e| *e == spot)
        .expect("spot");
    assert_eq!(frame.light_extras.point_falloff[pi], law);
    assert_eq!(frame.light_extras.spot_lobes[si], Some(spot_style));
    let mut extras = frame.light_extras.clone();
    extras.note_selection(&[si, pi]);
    let mut diffuse = [1.0; 4];
    let [specular, polynomial] = extras.uploaded_style(0, &mut diffuse);
    assert_eq!(&diffuse[..3], &spot_style.diffuse_color);
    assert_eq!(&specular[..3], &spot_style.specular_color);
    assert_eq!(polynomial, [0.0; 4]);
    assert_eq!(extras.uploaded_style(1, &mut [1.0; 4])[1], law.packed());
    app.world_mut().entity_mut(point).remove::<PointLightFalloff>();
    app.world_mut().entity_mut(spot).remove::<SpotLightLobes>();
    app.update();
    assert!(
        app.world()
            .resource::<ExtractedFrame>()
            .light_extras
            .point_falloff
            .is_empty()
    );
    assert!(
        app.world()
            .resource::<ExtractedFrame>()
            .light_extras
            .spot_lobes
            .is_empty()
    );
}

#[test]
fn additive_emission_is_attenuated_without_colored_inscatter() {
    let (_gpu, device) = device();
    let mut lab = scene();
    lab.materials.push(LabMaterial {
        alpha_mode: ALPHA_ADDITIVE,
        base_color: [0.0; 4],
        emissive: [0.3, 0.0, 0.0],
        emissive_intensity: 1.0,
        ..LabMaterial::default()
    });
    lab.meshes.push(quad(0.0, 0));
    for height_falloff in [0.0, 0.7] {
        for gpu_driven in [false, true] {
            for extinction in [0.0, 0.15] {
                for aerial in [false, true] {
                    let mut renderer = FrameRenderer::new();
                    let quality = FrameQuality {
                        gpu_driven,
                        ..FrameQuality::LAB
                    };
                    let mut frame = lab.as_frame_scene_with_quality(quality);
                    frame.fog = FogSettings {
                        enabled: false,
                        sky_inscatter: aerial,
                        density: 0.3,
                        height_falloff,
                        color: [0.0, 1.0, 0.0],
                        ..FogSettings::default()
                    };
                    let clear = renderer.render_offscreen(&device, &frame).expect("clear").pixels;
                    frame.fog.enabled = true;
                    renderer.set_precipitation_extinction(extinction);
                    let hazy = renderer.render_offscreen(&device, &frame).expect("hazy").pixels;
                    let (clear, hazy) = (centre(&clear), centre(&hazy));
                    assert!(
                        clear[0] > hazy[0] + 10,
                        "fog attenuates emission: {clear:?} -> {hazy:?}"
                    );
                    // AgX mixes channels, so attenuating red also changes the displayed green byte.
                    // Compare all channels to an independently attenuated source through that same
                    // display transform. The centre sample is half a pixel from the optical axis.
                    let offset = (1.0 / 48.0) * lab.eye[2] * (lab.fov_y * 0.5).tan();
                    let fog = frame.fog;
                    let ray_length = (lab.eye[2] * lab.eye[2] + 2.0 * offset * offset).sqrt();
                    let transmittance = fog.additive_transmittance(lab.eye, [offset, -offset, 0.0])
                        * (-extinction * ray_length).exp();
                    drop(frame);
                    lab.materials[0].emissive = [0.3 * transmittance, 0.0, 0.0];
                    lab.materials[0].fog = false;
                    let mut reference = lab.as_frame_scene_with_quality(quality);
                    reference.fog = fog;
                    let expected = renderer
                        .render_offscreen(&device, &reference)
                        .expect("CPU-attenuated source with material fog disabled")
                        .pixels;
                    assert_eq!(
                        hazy,
                        centre(&expected),
                        "exact RGB CPU/GPU extinction-only parity: aerial={aerial}, gpu={gpu_driven}, precipitation={extinction}, height_falloff={height_falloff}"
                    );
                    drop(reference);
                    lab.materials[0].emissive = [0.3, 0.0, 0.0];
                    lab.materials[0].fog = true;
                }
            }
        }
    }
}

#[test]
fn explicit_blend_order_selects_sorted_transparency_when_oit_is_requested() {
    use regia_render::PostSettings;
    let (_gpu, device) = device();
    let mut lab = scene();
    lab.post = Some(PostSettings {
        exposure_ev: 0.0,
        ..PostSettings::golden_deterministic()
    });
    lab.materials = vec![
        LabMaterial {
            base_color: [1.0, 0.0, 0.0, 0.5],
            alpha_mode: ALPHA_BLEND,
            unlit: true,
            fog: false,
            ..LabMaterial::default()
        },
        LabMaterial {
            base_color: [0.0, 1.0, 0.0, 0.5],
            alpha_mode: ALPHA_BLEND,
            unlit: true,
            fog: false,
            ..LabMaterial::default()
        },
    ];
    lab.meshes = vec![quad(1.0, 0), quad(0.0, 1)];
    let render = |oit| {
        let frame = lab.as_frame_scene_with_quality(FrameQuality {
            order_independent_transparency: oit,
            ..FrameQuality::LAB
        });
        let mut renderer = FrameRenderer::new();
        renderer.set_render_overrides([(
            frame.meshes[0].object_key,
            RenderOverride {
                sort_bias: -1,
                ..RenderOverride::default()
            },
        )]);
        let pixels = renderer
            .render_offscreen(&device, &frame)
            .expect("ordered frame")
            .pixels;
        let stats = renderer.oit_stats();
        if oit {
            renderer.set_render_overrides([]);
            renderer.render_offscreen(&device, &frame).expect("restored OIT");
            assert_eq!(renderer.oit_stats().reason, None, "clearing orders restores OIT");
            assert_eq!(renderer.oit_stats().drawn, 2);
        }
        (pixels, stats)
    };
    let (sorted, _) = render(false);
    let (ordered, stats) = render(true);
    assert_eq!(stats.reason, Some("blend_order"));
    assert_eq!(stats.drawn, 0);
    assert_eq!(stats.fallback, 2);
    assert_eq!(ordered, sorted);
}

fn cached_quality() -> FrameQuality {
    FrameQuality {
        screen_space_gi: true,
        paged_sun_shadows: true,
        ..FrameQuality::LAB
    }
}
fn cached_renderer() -> FrameRenderer {
    let mut renderer = FrameRenderer::new();
    renderer.set_ssgi_half_res(Some(false));
    renderer
}

#[test]
fn held_view_updates_sort_only_overrides() {
    let (_gpu, device) = device();
    let mut lab = scene();
    lab.depth_prepass = true;
    lab.post = Some(regia_render::PostSettings {
        exposure_ev: 0.0,
        ..regia_render::PostSettings::golden_deterministic()
    });
    lab.materials = vec![
        LabMaterial {
            base_color: [1.0, 0.0, 0.0, 0.6],
            alpha_mode: ALPHA_BLEND,
            unlit: true,
            fog: false,
            ..LabMaterial::default()
        },
        LabMaterial {
            base_color: [0.0, 1.0, 0.0, 0.6],
            alpha_mode: ALPHA_BLEND,
            unlit: true,
            fog: false,
            ..LabMaterial::default()
        },
    ];
    lab.meshes = vec![quad(1.0, 0), quad(0.0, 1)];
    let frame = lab.as_frame_scene_with_quality(cached_quality());
    let mut renderer = cached_renderer();
    let base = renderer.render_offscreen(&device, &frame).expect("base").pixels;
    let held = renderer.render_offscreen(&device, &frame).expect("held").pixels;
    assert!(
        renderer.screen_pass_report().screen_cache_hit,
        "positive cache control"
    );
    assert_eq!(base, held);
    renderer.set_render_overrides([(
        frame.meshes[0].object_key,
        RenderOverride {
            sort_bias: -1,
            ..RenderOverride::default()
        },
    )]);
    let changed = renderer
        .render_offscreen(&device, &frame)
        .expect("changed order")
        .pixels;
    assert!(
        !renderer.screen_pass_report().screen_cache_hit,
        "sort-only edit invalidates held image"
    );
    assert_ne!(base, changed);
    assert!(centre(&changed)[1] > centre(&changed)[0]);
}

#[test]
fn held_view_updates_light_styles_and_equal_tables_keep_reuse() {
    use regia_render::{
        LabLocalLight, LabPointLight, LabSpotLight, PointLightFalloff, SpotLightLobes,
        light_profiles::LightExtras,
    };
    let (_gpu, device) = device();
    for spot in [false, true] {
        let mut lab = scene();
        lab.depth_prepass = true;
        lab.post = Some(regia_render::PostSettings {
            exposure_ev: 0.0,
            ..regia_render::PostSettings::golden_deterministic()
        });
        lab.materials.push(LabMaterial {
            base_color: [1.0; 4],
            roughness: 0.45,
            fog: false,
            ..LabMaterial::default()
        });
        lab.meshes.push(quad(0.0, 0));
        lab.local_lights.push(if spot {
            LabLocalLight::Spot(LabSpotLight {
                position: [0.0, 0.0, 3.0],
                direction: [0.0, 0.0, -1.0],
                color: [1.0; 3],
                intensity: 4.0,
                range: 20.0,
                inner_angle: 0.05,
                outer_angle: 0.8,
                cast_shadows: false,
                source_radius: None,
            })
        } else {
            LabLocalLight::Point(LabPointLight {
                position: [0.0, 0.0, 4.0],
                color: [1.0; 3],
                intensity: 4.0 * std::f32::consts::PI,
                radius: 20.0,
                cast_shadows: false,
                source_radius: None,
            })
        });
        let frame = lab.as_frame_scene_with_quality(cached_quality());
        let mut renderer = cached_renderer();
        let base = renderer.render_offscreen(&device, &frame).expect("base").pixels;
        renderer.render_offscreen(&device, &frame).expect("held");
        assert!(
            renderer.screen_pass_report().screen_cache_hit,
            "positive cache control"
        );
        let mut extras = LightExtras::default();
        if spot {
            extras.spot_lobes.push(Some(SpotLightLobes {
                diffuse_color: [1.0, 0.0, 0.0],
                specular_color: [0.0, 0.0, 1.0],
                cone_falloff: 3.0,
            }));
        } else {
            extras.point_falloff.push(PointLightFalloff::Polynomial {
                coefficients: [0.0, 1.0, 0.0],
                reference_distance: 1.0,
            });
        }
        renderer.set_light_extras(extras.clone());
        let changed = renderer
            .render_offscreen(&device, &frame)
            .expect("changed style")
            .pixels;
        assert!(
            !renderer.screen_pass_report().screen_cache_hit,
            "light style edit invalidates held image"
        );
        assert_ne!(base, changed);
        renderer.set_light_extras(extras);
        renderer.render_offscreen(&device, &frame).expect("equal table");
        assert!(
            renderer.screen_pass_report().screen_cache_hit,
            "equal table preserves reuse"
        );
        renderer.set_light_extras(LightExtras::default());
        renderer.render_offscreen(&device, &frame).expect("cleared style");
        assert!(
            !renderer.screen_pass_report().screen_cache_hit,
            "clearing table invalidates held image"
        );
    }
}
