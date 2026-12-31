// SPDX-License-Identifier: MPL-2.0
//! Four groom swatches on studio forms, with an optional FLIP reference and GPU timing run.
//! `cargo run -p regia_render --example hair_strands_lab -- OUT_DIR [--reference RGBA8.png] [--timings]`

use std::path::Path;

use regia_render::{ForwardResult, FrameRenderer, LabScene, RenderDevice};

#[path = "hair_strands_lab/studio.rs"]
mod studio;
use studio::{Result, compare, lab};

fn save(path: &Path, img: &ForwardResult) -> Result<()> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, img.width, img.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    {
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&img.pixels)?;
        writer.finish()?;
    }
    regia_test_utils::write_atomic(path, &bytes)?;
    Ok(())
}

fn timing(device: &RenderDevice, scene: &mut LabScene) -> Result<()> {
    let mut renderer = FrameRenderer::new();
    renderer.set_gpu_timing(device, true);
    if !renderer.gpu_timing_enabled() {
        return Err("GPU timestamps unavailable".into());
    }
    scene.width = 1920;
    scene.height = 1080;
    for control in [false, true] {
        if control {
            scene
                .meshes
                .retain(|mesh| scene.materials[mesh.material].strands.is_none());
        }
        let mut forward = Vec::new();
        let mut strands = Vec::new();
        let mut last_sample = 0;
        let mut frame = Vec::new();
        for i in 0..26 {
            renderer.render_offscreen(device, &scene.as_frame_scene())?;
            let sample = renderer.gpu_timings();
            if renderer.visible_hair_strands() != if control { 0 } else { 100_000 } {
                return Err(format!(
                    "unexpected timing workload: {} fibers",
                    renderer.visible_hair_strands()
                )
                .into());
            }
            if i >= 10 && sample.frame_ms > 0.0 && sample.sample_id != last_sample {
                last_sample = sample.sample_id;
                strands.push(sample.hair_strands_ms);
                forward.push(sample.forward_ms);
                frame.push(sample.frame_ms);
            }
        }
        if frame.is_empty() {
            return Err("no completed GPU timestamp samples".into());
        }
        if !control && strands.iter().any(|&value| !value.is_finite() || value <= 0.0) {
            return Err("missing GPU timestamp interval for a submitted groom".into());
        }
        frame.sort_by(f32::total_cmp);
        forward.sort_by(f32::total_cmp);
        strands.sort_by(f32::total_cmp);
        println!(
            "control={control} fibers={} strand GPU p50={:.3} ms p95={:.3} ms",
            renderer.visible_hair_strands(),
            strands[strands.len() / 2],
            strands[strands.len() * 95 / 100]
        );
        println!(
            "control={control} samples={} median forward={:.3} ms frame={:.3} ms",
            frame.len(),
            forward[frame.len() / 2],
            frame[frame.len() / 2]
        );
    }
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let output = std::path::PathBuf::from(args.next().ok_or("expected an output directory")?);
    let mut reference = None;
    let mut timings = false;
    while let Some(arg) = args.next() {
        if arg == "--timings" {
            timings = true;
        } else if arg == "--reference" {
            reference = Some(std::path::PathBuf::from(
                args.next().ok_or("expected a reference PNG")?,
            ));
        } else {
            return Err("unknown argument".into());
        }
    }
    std::fs::create_dir_all(&output)?;
    let device = RenderDevice::shared_headless()?;
    println!("adapter {}", device.capabilities.adapter_name);
    let mut scene = lab()?;
    let mut renderer = FrameRenderer::new();
    let near_path = output.join("hair-strands.png");
    let card_path = output.join("hair-cards-control.png");
    let near = renderer.render_offscreen(&device, &scene.as_frame_scene())?;
    if let Some(path) = reference {
        let reference = path.canonicalize()?;
        if [&near_path, &card_path]
            .iter()
            .any(|p| p.canonicalize().ok().as_ref() == Some(&reference))
        {
            return Err("reference and capture paths must be distinct".into());
        }
        compare(&reference, &near)?;
    }
    save(&near_path, &near)?;
    let mut cards = scene.clone();
    for mat in &mut cards.materials {
        mat.strands = None;
    }
    save(
        &card_path,
        &renderer.render_offscreen(&device, &cards.as_frame_scene())?,
    )?;
    if timings {
        timing(&device, &mut scene)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::glam::{Mat4, Vec3};
    use regia_render::{LabMesh, LabVertex};
    use studio::{GUIDE_COUNT, curve};

    fn difference(a: &ForwardResult, b: &ForwardResult) -> f32 {
        a.pixels
            .iter()
            .zip(&b.pixels)
            .map(|(x, y)| x.abs_diff(*y) as f64)
            .sum::<f64>() as f32
            / a.pixels.len() as f32
    }

    #[test]
    fn near_fibers_affect_pixels_and_far_view_matches_authored_cards() -> Result<()> {
        let device = RenderDevice::shared_headless()?;
        let mut renderer = FrameRenderer::new();
        let mut scene = lab()?;
        scene.width = 320;
        scene.height = 384;
        let mut cards = scene.clone();
        for m in &mut cards.materials {
            m.strands = None;
        }
        let render = |r: &mut FrameRenderer, s: &LabScene| r.render_offscreen(&device, &s.as_frame_scene());
        let near = render(&mut renderer, &scene)?;
        assert!(difference(&near, &render(&mut renderer, &cards)?) > 0.5);
        scene.eye = [0.0, 0.0, 18.0];
        cards.eye = scene.eye;
        assert_eq!(
            render(&mut renderer, &scene)?.pixels,
            render(&mut renderer, &cards)?.pixels
        );
        Ok(())
    }
    #[test]
    fn crossing_representation_boundaries_preserves_the_image() -> Result<()> {
        let device = RenderDevice::shared_headless()?;
        let mut renderer = FrameRenderer::new();
        let mut scene = lab()?;
        scene.width = 144;
        scene.height = 144;
        scene.meshes.retain(|m| m.material == 1);
        scene.meshes[0].model = Mat4::IDENTITY.to_cols_array_2d();
        let mut lo = Vec3::splat(f32::MAX);
        let mut hi = Vec3::splat(f32::MIN);
        for i in 0..GUIDE_COUNT {
            for j in 0..=12 {
                let point = curve(i, j as f32 / 12.0, true);
                lo = lo.min(point);
                hi = hi.max(point);
            }
        }
        let center = (hi + lo) * 0.5;
        let radius = (hi - lo).length() * 0.5 + 0.008 + 0.00009;
        scene.target = center.to_array();
        for diameter in [24.0, 96.0] {
            let mut frame = |px: f32| -> Result<(ForwardResult, u64)> {
                let z = scene.height as f32 * radius / ((scene.fov_y * 0.5).tan() * px);
                scene.eye = (center + Vec3::Z * z).to_array();
                let image = renderer.render_offscreen(&device, &scene.as_frame_scene())?;
                Ok((image, renderer.visible_hair_strands()))
            };
            let (a, smaller) = frame(diameter - 0.05)?;
            let (b, larger) = frame(diameter + 0.05)?;
            if diameter == 24.0 {
                assert_eq!(smaller, 0);
                assert!(larger > 0);
            } else {
                assert!(smaller > 0 && larger > smaller && larger < 25_000);
            }
            // Normalize by the projected groom area so empty sky cannot hide a pop.
            let mean = difference(&a, &b) * (a.width * a.height) as f32 / (diameter * diameter);
            assert!(mean < 2.0, "diameter {diameter}: mean channel change {mean}/255");
        }
        Ok(())
    }

    #[test]
    fn intersecting_grooms_are_order_independent_and_respect_solid_depth() -> Result<()> {
        let device = RenderDevice::shared_headless()?;
        let mut scene = lab()?;
        scene.width = 144;
        scene.height = 144;
        scene.eye = [0.0, 0.0, 0.55];
        scene.meshes.retain(|m| matches!(m.material, 1 | 2));
        scene.meshes[0].model = Mat4::IDENTITY.to_cols_array_2d();
        scene.meshes[1].model = Mat4::from_translation(Vec3::new(0.018, 0.0, 0.008)).to_cols_array_2d();
        let mut renderer = FrameRenderer::new();
        let front = renderer.render_offscreen(&device, &scene.as_frame_scene())?;
        assert!(renderer.visible_hair_strands() > 1_000);
        scene.meshes.reverse();
        let reverse = renderer.render_offscreen(&device, &scene.as_frame_scene())?;
        assert!(
            difference(&front, &reverse) < 0.5,
            "fiber submission order changed the image"
        );
        let second = scene.meshes.pop().expect("second swatch");
        let alone = renderer.render_offscreen(&device, &scene.as_frame_scene())?;
        assert!(
            difference(&reverse, &alone) > 0.5,
            "the second swatch must contribute"
        );
        scene.meshes.push(second);

        let corner = |x, y| LabVertex::from_pos_normal_uv([x, y, 0.3], [0., 0., 1.], [0., 0.]);
        scene.meshes.push(LabMesh {
            vertices: vec![corner(-1., -1.), corner(1., -1.), corner(1., 1.), corner(-1., 1.)],
            indices: vec![0, 1, 2, 0, 2, 3],
            material: 0,
            ..LabMesh::unskinned()
        });
        let covered = renderer.render_offscreen(&device, &scene.as_frame_scene())?;
        scene.meshes.retain(|m| m.material == 0);
        let solid = renderer.render_offscreen(&device, &scene.as_frame_scene())?;
        assert_eq!(
            covered.pixels, solid.pixels,
            "fibers behind the solid plate leaked"
        );
        Ok(())
    }
}
