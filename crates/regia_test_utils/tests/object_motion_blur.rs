// SPDX-License-Identifier: MPL-2.0
//! Per-object motion blur limit (`ObjectMotionBlur`, ADR-16999) in rendered frames.
//!
//! A checkered square, the hero, stands before a checkered wall. The camera pans past both, and
//! the last frame has the hero in the middle of the picture. Checks read the energy of the
//! horizontal and vertical steps between pixels: blur along an axis removes the steps along it.
//!
//! `LENS_DUMP=<dir>` writes every frame as PNG for judging by eye.

use std::sync::{Mutex, PoisonError};

use glam::{Mat4, Quat, Vec3};
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex,
    MotionBlur, MotionBlurScope, ObjectBlur, ObjectMotionBlur, PostSettings, RenderDevice, RenderProfile,
    RenderProfilePreset,
};

const W: u32 = 256;
const H: u32 = 160;
const FRAMES: i32 = 8;
/// Metres the camera moves along +X per frame: about 12 px on the hero, 8 px on the wall.
const PAN: f32 = 0.4;
/// Half the hero's side, metres (38 px).
const HERO: f32 = 1.2;

/// One device at a time: software adapters run out of memory with several.
static SERIAL_GPU: Mutex<()> = Mutex::new(());

fn device() -> Option<RenderDevice> {
    match RenderDevice::headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skipping object motion blur: {err}");
            None
        }
    }
}

/// A checker of `cell` metres covering `half` metres each way at `z`, as its dark and light cells.
fn checker(materials: [usize; 2], half: f32, cell: f32, z: f32) -> [LabMesh; 2] {
    let mut out = materials.map(|material| LabMesh {
        material,
        ..LabMesh::unskinned()
    });
    let n = (2.0 * half / cell).round() as usize;
    for i in 0..n {
        for j in 0..n {
            let x = -half + i as f32 * cell;
            let y = -half + j as f32 * cell;
            let mesh = &mut out[(i + j) % 2];
            let base = mesh.vertices.len() as u32;
            for (dx, dy) in [(0.0, 0.0), (cell, 0.0), (cell, cell), (0.0, cell)] {
                mesh.vertices.push(LabVertex::from_pos_normal_uv(
                    [x + dx, y + dy, z],
                    [0.0, 0.0, 1.0],
                    [0.5, 0.5],
                ));
            }
            mesh.indices
                .extend([base, base + 1, base + 2, base, base + 2, base + 3]);
        }
    }
    out
}

/// Meshes 0 and 1 are the wall, 2 and 3 the hero.
///
/// Both checkers have cells narrower on screen than the pan (5 px and 8 px on the wall, 6 px and
/// 12 px on the hero): a blur shorter than a cell still reaches both shades, which leaves the sum
/// of the steps between pixels as it was.
fn scene() -> LabScene {
    let matte = |v: f32| LabMaterial {
        base_color: [v, v, v, 1.0],
        roughness: 0.7,
        ..LabMaterial::default()
    };
    let [a, b] = checker([0, 1], 9.0, 0.25, -3.0);
    let [c, d] = checker([2, 3], HERO, 0.2, 0.0);
    LabScene {
        width: W,
        height: H,
        eye: [0.0, 0.0, 6.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.8,
        near: 0.1,
        far: 60.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 14.5,
        ambient_lux: 20_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.2, -0.35, -1.0], [1.0, 1.0, 1.0], 100_000.0),
        local_lights: Vec::new(),
        materials: vec![matte(0.05), matte(0.35), matte(0.04), matte(0.7)],
        meshes: vec![a, b, c, d],
    }
}

fn quality() -> FrameQuality {
    let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    q.screen_space_gi = false;
    q.ssr = false;
    q.ssao = regia_render::SsaoMode::Off;
    q.gi = regia_render::GiMode::Ambient;
    q.reflection_probes = false;
    q.volumetric_fog = false;
    q.volumetric_clouds = false;
    q.physical_atmosphere = false;
    q.taau = true;
    q
}

/// The hero's placement `frames_left` frames before the last one.
type Placement = fn(f32) -> Mat4;

fn still(_: f32) -> Mat4 {
    Mat4::IDENTITY
}

/// Climbs 0.3 m (about 9 px) a frame.
fn climbing(left: f32) -> Mat4 {
    Mat4::from_translation(Vec3::new(0.0, -0.3 * left, 0.0))
}

/// Radians the rolling hero turns per frame.
const ROLL: f32 = 0.25;

/// Travels like the camera does in the other scenes, and turns about its middle.
fn rolling(left: f32) -> Mat4 {
    Mat4::from_translation(Vec3::new(-PAN * left, 0.0, 0.0)) * Mat4::from_rotation_z(-ROLL * left)
}

struct Shot {
    pan: f32,
    hero: Placement,
    blur: bool,
    limit: Option<ObjectBlur>,
}

impl Shot {
    /// The last frame of the shot.
    fn render(&self, device: &RenderDevice, tag: &str) -> Vec<u8> {
        let lab = scene();
        let post = PostSettings {
            auto_exposure: false,
            exposure_ev: 14.5,
            bloom: false,
            taa: false,
            motion_blur: self
                .blur
                .then(|| MotionBlur::from_shutter_degrees(360.0, MotionBlur::MAX_SAMPLES)),
            depth_of_field: None,
            ..PostSettings::golden_deterministic()
        };
        let mut frame = lab.as_frame_scene_with_quality(quality());
        frame.post = Some(&post);
        let hero = [frame.meshes[2].object_key, frame.meshes[3].object_key];
        let mut renderer = FrameRenderer::new();
        let mut last = Vec::new();
        for i in 0..FRAMES {
            let left = (FRAMES - 1 - i) as f32;
            frame.eye[0] = -self.pan * left;
            frame.target[0] = -self.pan * left;
            let model = (self.hero)(left).to_cols_array_2d();
            frame.meshes[2].model = model;
            frame.meshes[3].model = model;
            renderer
                .set_object_motion_blur(self.limit.iter().flat_map(|limit| hero.map(|key| (key, *limit))));
            last = renderer.render_offscreen(device, &frame).expect("frame").pixels;
        }
        if let Some(dir) = regia_core::brand::env_var_os("LENS_DUMP").map(std::path::PathBuf::from) {
            let _ = std::fs::create_dir_all(&dir);
            if let Some(img) = image::RgbaImage::from_raw(W, H, last.clone()) {
                let _ = img.save(dir.join(format!("object_blur_{tag}.png")));
            }
        }
        last
    }
}

/// A pixel rectangle `(x0, y0, x1, y1)`.
type Rect = (u32, u32, u32, u32);
/// Inside the hero, away from its edges.
const ON_HERO: Rect = (100, 52, 156, 108);
/// Wall to the left of the hero.
const ON_WALL: Rect = (16, 16, 76, 144);

fn green(px: &[u8], x: u32, y: u32) -> f32 {
    f32::from(px[((y * W + x) * 4 + 1) as usize])
}

/// Mean step between horizontal and between vertical neighbors.
fn steps(px: &[u8], (x0, y0, x1, y1): Rect) -> [f32; 2] {
    let mut sum = [0.0; 2];
    for y in y0..y1 {
        for x in x0..x1 {
            let v = green(px, x, y);
            sum[0] += (green(px, x + 1, y) - v).abs();
            sum[1] += (green(px, x, y + 1) - v).abs();
        }
    }
    sum.map(|s| s / ((x1 - x0) * (y1 - y0)) as f32)
}

fn largest_difference(a: &[u8], b: &[u8], (x0, y0, x1, y1): Rect) -> u8 {
    let mut largest = 0;
    for y in y0..y1 {
        let row = ((y * W + x0) * 4) as usize..((y * W + x1) * 4) as usize;
        for (a, b) in a[row.clone()].iter().zip(&b[row]) {
            largest = largest.max(a.abs_diff(*b));
        }
    }
    largest
}

/// The camera passes a hero at scale 0: the hero is the picture without motion blur, the wall
/// keeps the picture with it.
#[test]
fn a_sharp_hero_stands_out_of_a_blurred_pan() {
    let _serial = SERIAL_GPU.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(device) = device() else { return };
    let shot = |blur, limit| Shot {
        pan: PAN,
        hero: still,
        blur,
        limit,
    };
    let none = shot(false, None).render(&device, "pan_none");
    let full = shot(true, None).render(&device, "pan_full");
    let sharp = shot(true, Some(ObjectMotionBlur::sharp().into())).render(&device, "pan_sharp");

    let [hero_none, hero_full] = [&none, &full].map(|px| steps(px, ON_HERO)[0]);
    assert!(
        hero_full < 0.4 * hero_none,
        "without a limit the pan blurs the hero: {hero_full} of {hero_none}"
    );
    let difference = largest_difference(&sharp, &none, ON_HERO);
    assert!(
        difference <= 2,
        "the hero is not the sharp picture: {difference}/255"
    );

    let [wall_none, wall_sharp] = [&none, &sharp].map(|px| steps(px, ON_WALL)[0]);
    assert!(
        wall_sharp < 0.6 * wall_none,
        "the wall must blur: {wall_sharp} of {wall_none}"
    );
    let difference = largest_difference(&sharp, &full, ON_WALL);
    assert!(difference <= 1, "the wall's blur changed: {difference}/255");
}

/// The hero climbs while the camera pans. With its own motion at scale 0 it loses the blur of the
/// climb (vertical) and keeps the blur of the pan (horizontal).
#[test]
fn own_motion_scope_keeps_the_pan_blur() {
    let _serial = SERIAL_GPU.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(device) = device() else { return };
    let shot = |hero, blur, limit| Shot {
        pan: PAN,
        hero,
        blur,
        limit,
    };
    let own = ObjectMotionBlur {
        scope: MotionBlurScope::OwnMotion,
        ..ObjectMotionBlur::sharp()
    };
    let none = steps(
        &shot(climbing, false, None).render(&device, "climb_none"),
        ON_HERO,
    );
    let full = steps(&shot(climbing, true, None).render(&device, "climb_full"), ON_HERO);
    let kept = steps(
        &shot(climbing, true, Some(own.into())).render(&device, "climb_own"),
        ON_HERO,
    );
    let pan_only = steps(
        &shot(still, true, None).render(&device, "climb_pan_only"),
        ON_HERO,
    );
    assert!(
        full[1] < 0.6 * none[1],
        "the climb blurs vertically: {full:?} {none:?}"
    );
    assert!(
        kept[0] < 0.4 * none[0],
        "the pan's blur is gone: {kept:?} {none:?}"
    );
    // As blurred as a hero that stands still in the same pan.
    for axis in 0..2 {
        assert!(
            (kept[axis] - pan_only[axis]).abs() < 0.2 * none[axis],
            "axis {axis}: {kept:?}, a still hero {pan_only:?}, no blur {none:?}"
        );
    }
}

/// A limit at scale 1 is no limit, byte for byte, whatever else it says.
#[test]
fn the_default_limit_changes_nothing() {
    let _serial = SERIAL_GPU.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(device) = device() else { return };
    let shot = |limit| Shot {
        pan: PAN,
        hero: climbing,
        blur: true,
        limit,
    };
    let without = shot(None).render(&device, "default_without");
    for limit in [
        ObjectMotionBlur::default(),
        ObjectMotionBlur {
            scope: MotionBlurScope::OwnMotion,
            keep_spin: 1.0,
            ..ObjectMotionBlur::default()
        },
    ] {
        let with = shot(Some(limit.into())).render(&device, "default_with");
        assert!(with == without, "{limit:?} changed the picture");
    }
}

/// A turning, traveling hero that keeps only its spin: at the hub it is the picture without motion
/// blur, and it blurs toward the rim.
#[test]
fn a_kept_spin_blurs_the_rim_and_not_the_hub() {
    let _serial = SERIAL_GPU.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(device) = device() else { return };
    let shot = |blur, limit| Shot {
        pan: 0.0,
        hero: rolling,
        blur,
        limit,
    };
    // The hero ends every frame's turn at `rolling(left)`, so the matrix that undoes one frame's
    // turn about the hub is the same turn back, about the hub's place in the last frame.
    let wheel = ObjectBlur {
        limit: ObjectMotionBlur {
            keep_spin: 1.0,
            ..ObjectMotionBlur::sharp()
        },
        spin: Some(Mat4::from_quat(Quat::from_rotation_z(-ROLL)).to_cols_array_2d()),
    };
    let none = shot(false, None).render(&device, "roll_none");
    let full = shot(true, None).render(&device, "roll_full");
    let spin = shot(true, Some(wheel)).render(&device, "roll_spin");
    // The turn moves a pixel `ROLL` times its distance from the hub at (128, 80), and the blur pass
    // leaves motion below one pixel alone, so the hub is what lies within 4 px. Farther out an exact
    // blur of the turn removes detail too.
    let hub: Rect = (125, 77, 131, 83);
    let rim: Rect = (150, 60, 160, 100);
    let total = |px: &[u8], rect| steps(px, rect).iter().sum::<f32>();
    assert!(
        total(&full, hub) < 0.75 * total(&none, hub),
        "the travel blurs the hub: {} of {}",
        total(&full, hub),
        total(&none, hub)
    );
    assert!(
        total(&spin, hub) > 0.85 * total(&none, hub),
        "the hub lost detail: {} of {}",
        total(&spin, hub),
        total(&none, hub)
    );
    let difference = largest_difference(&spin, &none, hub);
    assert!(
        difference <= 2,
        "the hub is not the sharp picture: {difference}/255"
    );
    assert!(
        total(&spin, rim) < 0.75 * total(&none, rim),
        "the rim kept its detail: {} of {}",
        total(&spin, rim),
        total(&none, rim)
    );
}
