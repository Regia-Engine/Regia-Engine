// SPDX-License-Identifier: MPL-2.0
//! The `regia_vfx::blasts` presets drawn through the evidence path: each plate must change the
//! frame without blowing it out, and the stock explosion is drawn beside them for comparison.
//!
//! `REGIA_BLAST_SHEETS=<dir>` writes every plate as a PNG.

use std::path::PathBuf;

use regia_core::math::Vec3;
use regia_vfx::blasts::blast_effects;
use regia_vfx::evidence::{EffectShot, assert_shot_plausible, render_shot_with, shot_line};
use regia_vfx::measure::MIN_COVERAGE;
use regia_vfx::showcase_effects;

const W: u32 = 480;
const H: u32 = 270;

fn shot(name: &'static str, effect: &'static str, capture: f32, warm: Option<bool>) -> EffectShot {
    EffectShot {
        name,
        effect: Some(effect),
        origin: Vec3::new(0.0, 0.3, 0.0),
        // The instance axis points up, so the ring lies flat on the ground.
        forward: Vec3::Y,
        move_to: None,
        capture,
        eye: Vec3::new(0.0, 4.5, 11.0),
        target: Vec3::new(0.0, 1.0, 0.0),
        fov_y: 55.0f32.to_radians(),
        decals: vec![],
        trail: None,
        shake: false,
        warm,
        density: 1.0,
        min_coverage: MIN_COVERAGE,
    }
}

fn write_plate(name: &str, pixels: &[u8]) {
    let Some(dir) = regia_core::brand::env_var_os("REGIA_BLAST_SHEETS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).expect("plate directory");
    let file = std::fs::File::create(dir.join(format!("{name}.png"))).expect("plate file");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), W, H);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(pixels))
        .expect("plate writes");
}

#[test]
fn the_presets_read_on_screen() {
    let device = regia_render::RenderDevice::shared_headless().expect("headless GPU");
    let warm = Some(true);
    for shot in [
        shot("blast_0.10", "blast", 0.10, warm),
        shot("blast_0.30", "blast", 0.30, warm),
        shot("blast_0.90", "blast", 0.90, None),
        shot("ground_ring_0.15", "ground_ring", 0.15, None),
        shot("ground_ring_0.35", "ground_ring", 0.35, None),
        shot("ground_ring_0.70", "ground_ring", 0.70, None),
    ] {
        let result = render_shot_with(&device, &shot, blast_effects(), W, H).expect("renders");
        println!("{}", shot_line(shot.name, &result));
        write_plate(shot.name, &result.with);
        assert_shot_plausible(&shot, &result);
    }
    for shot in [
        shot("explosion_0.10", "explosion", 0.10, None),
        shot("explosion_0.30", "explosion", 0.30, None),
        shot("explosion_0.90", "explosion", 0.90, None),
    ] {
        let result = render_shot_with(&device, &shot, showcase_effects(), W, H).expect("renders");
        println!("{}", shot_line(shot.name, &result));
        write_plate(shot.name, &result.with);
    }
}
