// SPDX-License-Identifier: MPL-2.0
//! The sparse smoke field's fixed-step march versus GPU ratio tracking (ADR-11222).
use regia_core::math::Vec3;
use regia_render::sparse_volumes::{SparseVolume, VolumeQuality, march};

#[test]
fn sparse_volume_transmittance_vs_pt() -> Result<(), Box<dyn std::error::Error>> {
    let n = 32usize;
    let mut dense = vec![[0.0; 4]; n * n * n];
    for z in 0..n {
        for y in 0..n {
            for x in 0..n {
                let p = Vec3::new(x as f32, y as f32, z as f32) - Vec3::splat(15.5);
                dense[x + n * (y + n * z)][0] = (1.0 - p.length() / 12.0).max(0.0) * 0.2;
            }
        }
    }
    let volume = std::sync::Arc::new(SparseVolume::from_dense([32; 3], Vec3::ZERO, 1.0, &dense)?);
    let instance = regia_render::sparse_volumes::SparseVolumeInstance {
        field: volume.clone(),
        albedo: [0.9; 3],
        asymmetry: 0.2,
    };
    let device = regia_render::RenderDevice::shared_headless()?;
    for y in [8.0, 16.0, 22.0] {
        let origin = Vec3::new(-1.0, y, 16.0);
        let raster = march(&volume, origin, Vec3::X, 40.0, VolumeQuality::default());
        let reference =
            regia_pt::sparse_volumes::trace_transmittance(&device, &volume, origin, Vec3::X, 40.0, 8192, 7)?;
        eprintln!("y={y}: march={} pt={reference}", raster.transmittance);
        assert!((raster.transmittance - reference).abs() < 0.03);
        let ray = regia_render::sparse_volumes::VolumeRay {
            origin,
            direction: Vec3::X,
            limit: 40.0,
        };
        let light = regia_render::sparse_volumes::VolumeLighting {
            toward_sun: Vec3::Y,
            sun_rgb: [1.0; 3],
            albedo: [0.9; 3],
            asymmetry: 0.2,
        };
        let lit = regia_render::sparse_volumes::march_sun(&volume, ray, VolumeQuality::default(), light);
        let traced = regia_pt::sparse_volumes::trace_sun(&device, &volume, ray, 8192, 11, light)?;
        let aov = regia_render::sparse_volumes::trace_ray_aov(
            &device,
            &instance,
            ray,
            VolumeQuality::default(),
            light,
        )?;
        assert!(
            (aov.transmittance - reference).abs() < 0.03,
            "GPU AOV {} vs PT {reference}",
            aov.transmittance
        );
        let stops = (aov.radiance[0] / traced.inscatter[0]).log2();
        assert!(
            stops.is_finite() && stops.abs() < 0.15,
            "y={y}: sun in-scatter error {stops} stops exceeds 0.15 (gpu={}, cpu={}, pt={})",
            aov.radiance[0],
            lit.emission[0],
            traced.inscatter[0],
        );
        eprintln!(
            "y={y}: sun inscatter gpu={} cpu={} pt={} error_stops={stops}",
            aov.radiance[0], lit.emission[0], traced.inscatter[0]
        );
    }
    Ok(())
}
