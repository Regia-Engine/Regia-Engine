// SPDX-License-Identifier: MPL-2.0
//! Gaussian projection, SH, ordering and depth acceptance.
use regia_asset::gaussian_splats::{GaussianSplat, SplatAsset};
use regia_core::{glam::camera::rh::proj::directx::perspective, math::Vec3};
use regia_render::gaussian_splats::{SplatView, project, render_reference, sh_color};

#[test]
fn perspective_covariance_and_sh_have_analytic_values() {
    let view = SplatView::new(perspective(1.0, 1.0, 0.1, 100.0), Vec3::ZERO, [64, 64]);
    let splat = GaussianSplat {
        position: [0.0, 0.0, -2.0],
        scale: [0.1; 3],
        ..Default::default()
    };
    let p = project(&splat, 0, &view).expect("valid test fixture");
    let variance = (32.0 / (0.5f32).tan() * 0.1 / 2.0).powi(2) + 0.3;
    assert!((p.center[0] - 32.0).abs() < 1e-5);
    assert!((p.conic[0] - 1.0 / variance).abs() < 1e-5);
    assert_eq!(sh_color(&splat.sh, 0, Vec3::Z), [0.5; 3]);
    let mut sh = [[0.0; 3]; 16];
    sh[1] = [1.0; 3];
    let color = sh_color(&sh, 1, Vec3::Y);
    assert!((color[0] - (0.5 - 0.488_602_5)).abs() < 1e-6);
}

#[test]
fn sh_normalization_preserves_large_finite_directions() {
    let mut sh = [[0.0; 3]; 16];
    sh[1] = [1.0; 3];
    let expected = sh_color(&sh, 3, Vec3::Y);
    assert_eq!(sh_color(&sh, 3, Vec3::new(0.0, 1.0e30, 0.0)), expected);
    assert_eq!(sh_color(&sh, 3, Vec3::ZERO), sh_color(&sh, 3, Vec3::Z));
    assert_eq!(sh_color(&sh, 3, Vec3::Y * 1.0e-7), sh_color(&sh, 3, Vec3::Z));
}

#[test]
fn depth_composite_retains_front_splats_and_mesh_background() {
    let view = SplatView::new(perspective(1.0, 1.0, 0.1, 100.0), Vec3::ZERO, [1, 1]);
    let splat = GaussianSplat {
        position: [0.0, 0.0, -2.0],
        scale: [1.0; 3],
        opacity: 0.5,
        ..Default::default()
    };
    let asset = SplatAsset::new(0, vec![splat]).expect("valid test fixture");
    let p = project(&splat, 0, &view).expect("valid test fixture");
    let behind =
        render_reference(&asset, &view, &[1.0], &[[0.0, 0.0, 1.0, 1.0]]).expect("valid test fixture");
    assert_eq!(behind[0], [0.25, 0.25, 0.75, 1.0]);
    let front = render_reference(&asset, &view, &[p.depth - 0.01], &[[0.0, 0.0, 1.0, 1.0]])
        .expect("valid test fixture");
    assert_eq!(front[0], [0.0, 0.0, 1.0, 1.0]);
}

#[test]
fn mobile_default_and_explicit_budget_are_independent() {
    use regia_render::gaussian_splats::SplatSettings;
    let defaults = SplatSettings::default();
    assert!(!defaults.enabled_for_mobile(true));
    assert!(defaults.enabled_for_mobile(false));
    assert!(
        SplatSettings {
            enabled: Some(true),
            ..defaults
        }
        .enabled_for_mobile(true)
    );
    assert!(
        !SplatSettings {
            max_splats: 0,
            ..defaults
        }
        .enabled_for_mobile(false)
    );
}

#[test]
fn affine_projection_and_rejection_bounds_are_well_defined() {
    let view = SplatView::new(regia_core::math::Mat4::IDENTITY, Vec3::ZERO, [8, 8]);
    let splat = GaussianSplat {
        position: [0.0, 0.0, 0.5],
        scale: [0.25, 0.5, 0.1],
        ..Default::default()
    };
    let p = project(&splat, 0, &view).expect("affine projection");
    assert_eq!(p.center, [4.0; 2]);
    assert_eq!(p.depth, 0.5);
    assert!((p.conic[0] - 1.0 / 1.3).abs() < 1e-6);
    assert!((p.conic[2] - 1.0 / 4.3).abs() < 1e-6);
    for position in [[0.0, 0.0, -0.1], [0.0, 0.0, 1.1], [100.0, 100.0, 0.5]] {
        assert!(project(&GaussianSplat { position, ..splat }, 0, &view).is_none());
    }
    let asset = SplatAsset::new(0, vec![splat]).expect("capture");
    assert_eq!(
        render_reference(&asset, &view, &[], &[])
            .expect_err("missing plate")
            .0,
        "splat_length"
    );
    let invalid = SplatView { size: [0, 8], ..view };
    assert!(project(&splat, 0, &invalid).is_none());
    assert_eq!(
        render_reference(&asset, &invalid, &[], &[])
            .expect_err("invalid view")
            .0,
        "splat_bad_view"
    );
}

fn read_buffer(
    device: &regia_render::RenderDevice,
    buffer: &wgpu::Buffer,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let (tx, rx) = std::sync::mpsc::channel();
    buffer.slice(..).map_async(wgpu::MapMode::Read, move |result| {
        let _ = tx.send(result);
    });
    device.wait_idle()?;
    rx.recv()??;
    let bytes = buffer.slice(..).get_mapped_range()?.to_vec();
    buffer.unmap();
    Ok(bytes)
}

#[test]
fn lavapipe_ten_thousand_splats_match_cpu_projection_sh_raster_and_depth()
-> Result<(), Box<dyn std::error::Error>> {
    use regia_render::gaussian_splats::GpuSplatRenderer;
    use std::sync::Arc;
    let device = regia_render::RenderDevice::headless()?;
    let (d, q) = (&device.device, &device.queue);
    let size = [32, 24];
    let view = SplatView::new(
        perspective(1.1, size[0] as f32 / size[1] as f32, 0.1, 100.0),
        Vec3::ZERO,
        size,
    );
    let splats = (0..10_000)
        .map(|i| {
            let mut s = GaussianSplat {
                position: [
                    ((i * 73 % 997) as f32 / 997.0 - 0.5) * 7.0,
                    ((i * 47 % 991) as f32 / 991.0 - 0.5) * 5.0,
                    -1.0 - (i % 101) as f32 * 0.06,
                ],
                scale: [
                    0.025 + (i % 7) as f32 * 0.005,
                    0.018 + (i % 5) as f32 * 0.003,
                    0.022,
                ],
                rotation: regia_core::math::Quat::from_rotation_y(i as f32 * 0.07).to_array(),
                opacity: 0.1 + (i % 4) as f32 * 0.1,
                ..Default::default()
            };
            for (j, sh) in s.sh.iter_mut().enumerate() {
                *sh = [
                    ((i + j) % 13) as f32 * 0.02,
                    ((i + 2 * j) % 11) as f32 * 0.03,
                    -(((i + 3 * j) % 7) as f32) * 0.02,
                ];
            }
            s
        })
        .collect();
    let asset = Arc::new(SplatAsset::new(3, splats)?);
    let depth = d.create_texture(&wgpu::TextureDescriptor {
        label: Some("splat test opaque mesh depth"),
        size: wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Depth32Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let depth_view = depth.create_view(&Default::default());
    let shader=d.create_shader_module(wgpu::ShaderModuleDescriptor {label:Some("splat test mesh"),source:wgpu::ShaderSource::Wgsl("@vertex fn vs(@builtin(vertex_index) i:u32)->@builtin(position) vec4<f32>{let uv=vec2<f32>(f32((i<<1u)&2u),f32(i&2u));return vec4<f32>(uv*2.0-vec2<f32>(1.0),0.0,1.0);}@fragment fn fs(@builtin(position) p:vec4<f32>)->@builtin(frag_depth) f32{return select(1.0,0.96,p.x<16.0);}".into())});
    let pipe = d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("splat depth fixture"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            targets: &[],
            compilation_options: Default::default(),
        }),
        primitive: Default::default(),
        depth_stencil: Some(wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Always),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    });
    let mut encoder = d.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("opaque depth"),
            color_attachments: &[],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&pipe);
        pass.draw(0..3, 0..1);
    }
    let mut renderer = GpuSplatRenderer::default();
    renderer.set(Some(asset.clone()), 10_000);
    assert_eq!(
        renderer
            .record(&device, &mut encoder, &view, &depth_view, [u32::MAX, 0])
            .expect_err("overflowing viewport")
            .0,
        "splat_bad_view"
    );
    assert!(renderer.layer().is_none());
    renderer.record(&device, &mut encoder, &view, &depth_view, [0, 0])?;
    let pitch = (size[0] * 16).div_ceil(256) * 256;
    let staging = |bytes| {
        d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("splat test readback"),
            size: bytes,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        })
    };
    let image = staging(u64::from(pitch * size[1]));
    encoder.copy_texture_to_buffer(
        renderer.layer().expect("valid test fixture").as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &image,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(pitch),
                rows_per_image: None,
            },
        },
        wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
    );
    let projected = staging(10_000 * 64);
    let sorted = staging(10_000 * 8);
    encoder.copy_buffer_to_buffer(
        renderer.projected_buffer().expect("valid test fixture"),
        0,
        &projected,
        0,
        10_000 * 64,
    );
    encoder.copy_buffer_to_buffer(
        renderer.sorted_buffer().expect("valid test fixture"),
        0,
        &sorted,
        0,
        10_000 * 8,
    );
    q.submit([encoder.finish()]);
    let image = read_buffer(&device, &image)?;
    let gpu_projected = read_buffer(&device, &projected)?;
    let sorted = read_buffer(&device, &sorted)?;
    let depth_cpu: Vec<_> = (0..size[0] * size[1])
        .map(|i| if i % size[0] < 16 { 0.96 } else { 1.0 })
        .collect();
    let cpu = render_reference(
        &asset,
        &view,
        &depth_cpu,
        &vec![[0.0; 4]; (size[0] * size[1]) as usize],
    )?;
    let mut max_error = 0.0f32;
    for (i, expected) in cpu.iter().enumerate() {
        let off = i / size[0] as usize * pitch as usize + i % size[0] as usize * 16;
        for (c, &expected) in expected.iter().enumerate() {
            let got = f32::from_le_bytes(image[off + c * 4..off + c * 4 + 4].try_into()?);
            max_error = max_error.max((got - expected).abs());
            assert!(got.is_finite());
        }
    }
    assert!(max_error < 3e-4, "maximum pixel error {max_error}");
    let unoccluded = render_reference(&asset, &view, &vec![1.0; cpu.len()], &vec![[0.0; 4]; cpu.len()])?;
    assert!(
        cpu.iter()
            .zip(&unoccluded)
            .any(|(a, b)| (a[3] - b[3]).abs() > 0.05),
        "opaque geometry must change the result"
    );
    for (i, s) in asset.splats().iter().enumerate() {
        let floats: Vec<_> = gpu_projected[i * 64..(i + 1) * 64]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|v| f32::from_le_bytes(*v))
            .collect();
        if let Some(p) = project(s, 3, &view) {
            for (got, expected) in [
                floats[0], floats[1], floats[2], floats[4], floats[5], floats[6], floats[8], floats[9],
                floats[10],
            ]
            .into_iter()
            .zip([
                p.center[0],
                p.center[1],
                p.depth,
                p.conic[0],
                p.conic[1],
                p.conic[2],
                p.color[0],
                p.color[1],
                p.color[2],
            ]) {
                assert!(
                    (got - expected).abs() < 1e-4 + expected.abs() * 1e-4,
                    "projection {i}: {got} vs {expected}"
                );
            }
        } else {
            assert_eq!(floats[3], 0.0);
        }
    }
    let pairs: Vec<_> = sorted
        .as_chunks::<8>()
        .0
        .iter()
        .map(|v| {
            (
                u32::from_le_bytes(v[..4].try_into().expect("valid test fixture")),
                u32::from_le_bytes(v[4..].try_into().expect("valid test fixture")),
            )
        })
        .collect();
    assert!(
        pairs.windows(2).all(|p| p[0] <= p[1]),
        "radix keys and equal-depth source ties are ordered"
    );
    let mut ids: Vec<_> = pairs.iter().map(|p| p.1).collect();
    ids.sort_unstable();
    assert_eq!(ids, (0..10_000).collect::<Vec<_>>());
    eprintln!("10000 splats: CPU/GPU maximum pixel error {max_error}");
    let retained = renderer.sorted_buffer().expect("sorted buffer").clone();
    renderer.set(Some(asset), 10_000);
    for _ in 0..2 {
        let mut encoder = d.create_command_encoder(&Default::default());
        renderer.record(&device, &mut encoder, &view, &depth_view, [0, 0])?;
        q.submit([encoder.finish()]);
        device.wait_idle()?;
    }
    assert_eq!(renderer.sorted_buffer(), Some(&retained));
    let stats = renderer.stats();
    assert_eq!(stats.count, 10_000);
    if d.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
        for time in [stats.sort_ms, stats.raster_ms] {
            assert!(time.is_some_and(|ms| ms.is_finite() && ms >= 0.0));
        }
        eprintln!(
            "GPU timings: sort {:?} ms, raster {:?} ms",
            stats.sort_ms, stats.raster_ms
        );
    } else {
        assert!(stats.sort_ms.is_none() && stats.raster_ms.is_none());
    }
    let mut edge_splat = GaussianSplat {
        position: [0.0, 0.0, -2.0],
        scale: [0.1; 3],
        ..Default::default()
    };
    edge_splat.sh[1] = [1.0; 3];
    let overflow_view = SplatView {
        view_projection: regia_core::math::Mat4::from_cols_array(&[
            1.0, 0.0, 0.0, 1.0e38, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
        ]),
        ..view
    };
    for (splat, edge_view) in [
        (
            edge_splat,
            SplatView {
                eye: Vec3::new(0.0, -1.0e30, 0.0),
                ..view
            },
        ),
        (
            GaussianSplat {
                position: [10.0, 0.0, 0.5],
                ..edge_splat
            },
            overflow_view,
        ),
    ] {
        let reference = project(&splat, 3, &edge_view);
        renderer.set(Some(Arc::new(SplatAsset::new(3, vec![splat])?)), 1);
        let mut encoder = d.create_command_encoder(&Default::default());
        renderer.record(&device, &mut encoder, &edge_view, &depth_view, [0, 0])?;
        encoder.copy_buffer_to_buffer(
            renderer
                .projected_buffer()
                .ok_or("missing edge-case projection")?,
            0,
            &projected,
            0,
            64,
        );
        q.submit([encoder.finish()]);
        let bytes = read_buffer(&device, &projected)?;
        let word = |i| f32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().expect("four bytes"));
        if let Some(expected) = reference {
            assert!(word(3) > 0.0);
            for (i, value) in expected.color.into_iter().enumerate() {
                assert!((word(i + 8) - value).abs() < 1e-5, "large-eye SH mismatch");
            }
        } else {
            assert_eq!(word(3), 0.0, "overflowed clip coordinates must be culled");
        }
    }
    renderer.set(None, 0);
    assert!(!renderer.active());
    assert!(renderer.layer().is_none());
    assert_eq!(renderer.stats().count, 0);
    Ok(())
}

#[test]
fn frame_path_composites_before_tonemapping_and_honors_mobile_default()
-> Result<(), Box<dyn std::error::Error>> {
    use regia_render::gaussian_splats::{SplatScene, SplatSettings};
    use std::sync::Arc;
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
    let frame = scene.as_frame_scene();
    let baseline = renderer.render_offscreen(&device, &frame)?.pixels;
    let mut s = GaussianSplat {
        scale: [0.4; 3],
        opacity: 0.8,
        ..Default::default()
    };
    s.sh[0] = [100.0, 10.0, 2.0];
    let asset = Arc::new(SplatAsset::new(0, vec![s])?);
    renderer.set_gaussian_splats(SplatScene {
        asset: Some(asset.clone()),
        settings: Default::default(),
    });
    renderer.request_hdr_capture();
    let on = renderer.render_offscreen(&device, &frame)?.pixels;
    let hdr = renderer.take_hdr_capture(&device)?.ok_or("no HDR capture")?;
    assert_ne!(on, baseline, "splats must reach the final tonemapped frame");
    assert!(
        hdr.rgb.iter().any(|rgb| rgb[0] > 1.0),
        "capture radiance must survive above one before tone mapping"
    );
    assert_eq!(renderer.gaussian_splat_stats().count, 1);
    renderer.set_gaussian_splats(SplatScene {
        asset: Some(asset.clone()),
        settings: SplatSettings {
            max_splats: 0,
            ..Default::default()
        },
    });
    assert_eq!(renderer.render_offscreen(&device, &frame)?.pixels, baseline);
    assert_eq!(renderer.gaussian_splat_stats().count, 0);
    let mut mobile = scene.as_frame_scene();
    mobile.quality.forward_lite = regia_render::forward_lite::ForwardLite::High;
    renderer.set_gaussian_splats(SplatScene {
        asset: Some(asset.clone()),
        settings: Default::default(),
    });
    renderer.render_offscreen(&device, &mobile)?;
    assert_eq!(
        renderer.gaussian_splat_stats().count,
        0,
        "Mobile defaults to no GPU allocation"
    );
    renderer.set_gaussian_splats(SplatScene {
        asset: Some(asset),
        settings: SplatSettings {
            enabled: Some(true),
            ..Default::default()
        },
    });
    renderer.render_offscreen(&device, &mobile)?;
    assert_eq!(renderer.gaussian_splat_stats().count, 1);
    let mut occlusion_scene = scene.clone();
    occlusion_scene.materials = vec![regia_render::LabMaterial {
        base_color: [0.0, 0.0, 1.0, 1.0],
        unlit: true,
        ..Default::default()
    }];
    occlusion_scene.meshes = vec![regia_render::LabMesh {
        vertices: [
            [-20.0, -20.0, 0.0],
            [20.0, -20.0, 0.0],
            [20.0, 20.0, 0.0],
            [-20.0, 20.0, 0.0],
        ]
        .map(|position| regia_render::LabVertex::from_pos_normal_uv(position, [0.0, 0.0, 1.0], [0.0; 2]))
        .to_vec(),
        indices: vec![0, 1, 2, 0, 2, 3],
        ..regia_render::LabMesh::unskinned()
    }];
    let occlusion_frame = occlusion_scene.as_frame_scene();
    renderer.set_gaussian_splats(SplatScene::default());
    let mesh_plate = renderer.render_offscreen(&device, &occlusion_frame)?.pixels;
    assert_ne!(mesh_plate, baseline, "opaque mesh must reach the frame");
    let capture = |z| -> Result<SplatScene, regia_asset::gaussian_splats::SplatError> {
        Ok(SplatScene {
            asset: Some(Arc::new(SplatAsset::new(
                0,
                vec![GaussianSplat {
                    position: [0.0, 0.0, z],
                    ..s
                }],
            )?)),
            settings: Default::default(),
        })
    };
    renderer.set_gaussian_splats(capture(-1.0)?);
    assert_eq!(
        renderer.render_offscreen(&device, &occlusion_frame)?.pixels,
        mesh_plate,
        "the engine mesh depth must completely hide a farther capture"
    );
    renderer.set_gaussian_splats(capture(1.0)?);
    assert_ne!(
        renderer.render_offscreen(&device, &occlusion_frame)?.pixels,
        mesh_plate,
        "a nearer capture must blend over the engine mesh plate"
    );
    Ok(())
}
