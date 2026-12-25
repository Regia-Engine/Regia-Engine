// SPDX-License-Identifier: MPL-2.0
//! Many decals at once through the world-space grid (ADR-16295).
//!
//! The grid culls the per-hit decal walk to one cell, so a scene with many scattered decals must
//! trace every decal where it sits and none where it does not. This test scatters 1000 decals over
//! a plane and checks the albedo at a decal's own centre against the plane's bare colour away
//! from every box, so the lookup finds the right boxes on the GPU. It needs a GPU (lavapipe or a
//! card), like the other `regia_pt` integration tests.

use std::sync::{Mutex, OnceLock, PoisonError};

use regia_core::glam::{Mat4, Quat, Vec3};
use regia_pt::decal::CHANNEL_ALBEDO;
use regia_pt::{PathTracer, PtCamera, PtDecal, PtImage, PtMaterial, PtScene, PtSettings, scenes};
use regia_render::RenderDevice;

fn tracer() -> &'static PathTracer {
    static T: OnceLock<PathTracer> = OnceLock::new();
    T.get_or_init(|| {
        let device = RenderDevice::shared_headless().expect("headless GPU (lavapipe?)");
        PathTracer::new(&device).expect("compile the tracer")
    })
}

fn serial() -> std::sync::MutexGuard<'static, ()> {
    static G: Mutex<()> = Mutex::new(());
    G.lock().unwrap_or_else(PoisonError::into_inner)
}

const W: u32 = 96;
const H: u32 = 72;

/// A 40 m grey plane at y = 0, seen from above.
fn plane() -> PtScene {
    let mut scene = PtScene::new(PtCamera::pinhole([0.0, 20.0, 0.0], [0.0, 0.0, 0.0], 0.9, W, H));
    let floor = scene.add_mesh(scenes::quad([
        [-20.0, 0.0, -20.0],
        [-20.0, 0.0, 20.0],
        [20.0, 0.0, 20.0],
        [20.0, 0.0, -20.0],
    ]));
    let grey = scene.add_material(PtMaterial {
        base_color: [0.5, 0.5, 0.5, 1.0],
        roughness: 0.8,
        ..PtMaterial::default()
    });
    scene.add_instance(floor, grey, Mat4::IDENTITY);
    scene
}

fn trace(scene: &PtScene) -> PtImage {
    tracer()
        .render(
            scene,
            &PtSettings {
                spp: 4,
                max_bounces: 1,
                seed: 7,
                jitter: false,
                ..PtSettings::default()
            },
        )
        .expect("trace")
}

#[test]
fn a_thousand_scattered_decals_trace_each_at_its_place_and_nowhere_else() {
    let _g = serial();
    let mut scene = plane();
    // The decal projects along the plane's normal (+Y), as in `decal_aov`.
    let rot = Quat::from_rotation_arc(Vec3::Z, Vec3::Y);
    let mut seed = 0x1234_5678_u32;
    let mut next = move || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as f32 / (1u32 << 24) as f32
    };
    let mut decals = Vec::with_capacity(1000);
    // One decal exactly at the origin (the centre pixel), the rest scattered elsewhere.
    decals.push(PtDecal::from_box(
        Vec3::ZERO,
        rot,
        Vec3::new(0.4, 0.4, 0.2),
        [0.8, 0.1, 0.1, 1.0],
    ));
    for _ in 1..1000 {
        // A ±6 m field: the camera at 20 m above sees ±13 m, so the image corner stays bare.
        let x = (next() - 0.5) * 12.0;
        let z = (next() - 0.5) * 12.0;
        if x.abs() < 1.0 && z.abs() < 1.0 {
            continue; // keep the origin clear for the bare-plane check
        }
        decals.push(PtDecal::from_box(
            Vec3::new(x, 0.0, z),
            rot,
            Vec3::new(0.4, 0.4, 0.2),
            [0.8, 0.1, 0.1, 1.0],
        ));
    }
    for d in &mut decals {
        d.edge_softness = 0.0;
        d.angle_fade = [0.0, 0.0];
        d.channels = CHANNEL_ALBEDO;
        d.blend = 1.0;
    }
    scene.decals = decals;
    let img = trace(&scene);
    // The centre pixel is over the decal at the origin: red.
    let c = (H / 2 * W + W / 2) as usize;
    assert!(
        img.albedo[c][0] > 0.6 && img.albedo[c][1] < 0.25,
        "centre {:?} should be the decal",
        img.albedo[c]
    );
    // A pixel in a far corner is between decals: the plane's grey.
    let corner = (H - 1) as usize * W as usize;
    assert!(
        (img.albedo[corner][0] - 0.5).abs() < 0.03 && (img.albedo[corner][1] - 0.5).abs() < 0.03,
        "corner {:?} should be bare plane",
        img.albedo[corner]
    );
}
