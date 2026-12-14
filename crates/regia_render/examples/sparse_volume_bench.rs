// SPDX-License-Identifier: MPL-2.0
//! Manual sparse volume GPU timing at 1440p (ADR-11222). No golden files or timing assertions.
use regia_core::math::Vec3;
use regia_render::sparse_volumes::{SparseVolume, SparseVolumeInstance, VolumeQuality};
use regia_render::{DirectionalLightUniform, FrameRenderer, LabScene, PostSettings, RenderDevice};
use std::sync::Arc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let device = RenderDevice::shared_headless()?;
    let mut dense = vec![[0.0; 4]; 256 * 256 * 256];
    for z in 0..256usize {
        for y in 0..256usize {
            for x in 0..256usize {
                let p = Vec3::new(x as f32, y as f32, z as f32) - Vec3::splat(127.5);
                dense[x + 256 * (y + 256 * z)][0] = (1.0 - p.length() / 58.0).max(0.0) * 8.0;
            }
        }
    }
    let field = Arc::new(SparseVolume::from_dense(
        [256; 3],
        Vec3::splat(-2.0),
        4.0 / 256.0,
        &dense,
    )?);
    drop(dense);
    eprintln!(
        "adapter={} grid=256^3 bricks={} payload_bytes={}",
        device.adapter.get_info().name,
        field.brick_count(),
        field.bytes()
    );
    let mut renderer = FrameRenderer::new();
    renderer.set_sparse_volumes(
        &[SparseVolumeInstance {
            field,
            albedo: [0.9; 3],
            asymmetry: 0.2,
        }],
        VolumeQuality::default(),
    );
    let mut scene = LabScene {
        width: 2560,
        height: 1440,
        eye: [0.0, 0.0, 3.0],
        target: [0.0; 3],
        fov_y: 0.9,
        near: 0.1,
        far: 20.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 3000.0,
        double_sided: false,
        post: Some(PostSettings::golden_deterministic()),
        directional: DirectionalLightUniform::new([0.2, -1.0, -0.3], [1.0; 3], 20000.0),
        local_lights: vec![],
        materials: vec![],
        meshes: vec![],
    };
    for frame in 0..24 {
        scene.eye[0] = frame as f32 * 0.002;
        let _image = renderer.render_offscreen(&device, &scene.as_frame_scene())?;
    }
    eprintln!(
        "resolution=2560x1440 steps=512 shadow_res=16 march_ms={:?} (GPU march only; coarse shadow excluded)",
        renderer.sparse_volume_march_ms()
    );
    Ok(())
}
