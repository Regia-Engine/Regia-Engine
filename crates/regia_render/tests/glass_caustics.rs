// SPDX-License-Identifier: MPL-2.0
//! Sun caustics of thick glass (`FrameQuality::glass_caustics`, `frame/glass_caustics.rs`).
//!
//! A glass sphere gathers the sun into a bright spot, a wedge bends it aside, a flat slab passes
//! it straight. The light lands only where it reaches: an opaque caster in the way of the
//! refracted rays, or over the glass, leaves none behind it. Measured on the linear HDR capture
//! as the floor's radiance over that of the bare floor, per floor point.

use regia_core::glam::{Mat4, Vec3};
use regia_render::{
    DirectionalLightUniform, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabMaterial, LabVertex,
    PostSettings, RenderDevice, ShadowCast,
};

const W: u32 = 320;
const H: u32 = 240;
const FOV_Y: f32 = 0.8;
const EYE: [f32; 3] = [0.0, 1.3, 4.0];

/// Serialises device creation and teardown across this binary's test threads (concurrent Vulkan
/// device churn can live-lock a driver, ADR-1438). Declared first in each test.
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

type Geometry = (Vec<LabVertex>, Vec<u32>);

fn device() -> Option<RenderDevice> {
    match RenderDevice::headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skip glass caustics: {err}");
            None
        }
    }
}

/// A horizontal rectangle at height `y`, facing up.
fn plate(x: [f32; 2], z: [f32; 2], y: f32) -> Geometry {
    let corners = [[x[0], y, z[0]], [x[1], y, z[0]], [x[1], y, z[1]], [x[0], y, z[1]]];
    let vertices = corners
        .into_iter()
        .map(|position| LabVertex::from_pos_normal_uv(position, [0.0, 1.0, 0.0], [0.0, 0.0]))
        .collect();
    (vertices, vec![0, 2, 1, 0, 3, 2])
}

/// A smooth sphere.
fn sphere(center: Vec3, radius: f32) -> Geometry {
    const RINGS: u32 = 48;
    const SEGMENTS: u32 = 96;
    let mut vertices = Vec::new();
    for ring in 0..=RINGS {
        let (st, ct) = (ring as f32 / RINGS as f32 * std::f32::consts::PI).sin_cos();
        for segment in 0..=SEGMENTS {
            let (sp, cp) = (segment as f32 / SEGMENTS as f32 * std::f32::consts::TAU).sin_cos();
            let n = Vec3::new(st * cp, ct, st * sp);
            vertices.push(LabVertex::from_pos_normal_uv(
                (center + n * radius).to_array(),
                n.to_array(),
                [0.0, 0.0],
            ));
        }
    }
    let mut indices = Vec::new();
    let row = SEGMENTS + 1;
    for ring in 0..RINGS {
        for segment in 0..SEGMENTS {
            let a = ring * row + segment;
            let (b, c, d) = (a + 1, a + row, a + row + 1);
            indices.extend_from_slice(&[a, b, c, b, d, c]);
        }
    }
    (vertices, indices)
}

/// A closed convex solid from quads given counter-clockwise from outside, flat shaded.
fn solid(quads: &[[Vec3; 4]]) -> Geometry {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for quad in quads {
        let normal = (quad[1] - quad[0]).cross(quad[2] - quad[0]).normalize();
        let base = vertices.len() as u32;
        for corner in quad {
            vertices.push(LabVertex::from_pos_normal_uv(
                corner.to_array(),
                normal.to_array(),
                [0.0, 0.0],
            ));
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    (vertices, indices)
}

/// A block over `x` × `z` with a flat top at `top` whose underside runs from `bottom[0]` at
/// `x[0]` to `bottom[1]` at `x[1]`: a slab when they are equal, a wedge otherwise.
fn block(x: [f32; 2], z: [f32; 2], top: f32, bottom: [f32; 2]) -> Geometry {
    let p = |ix: usize, up: bool, iz: usize| Vec3::new(x[ix], if up { top } else { bottom[ix] }, z[iz]);
    solid(&[
        [p(0, true, 0), p(0, true, 1), p(1, true, 1), p(1, true, 0)],
        [p(0, false, 0), p(1, false, 0), p(1, false, 1), p(0, false, 1)],
        [p(0, false, 1), p(1, false, 1), p(1, true, 1), p(0, true, 1)],
        [p(1, false, 0), p(0, false, 0), p(0, true, 0), p(1, true, 0)],
        [p(1, false, 1), p(1, false, 0), p(1, true, 0), p(1, true, 1)],
        [p(0, false, 0), p(0, false, 1), p(0, true, 1), p(0, true, 0)],
    ])
}

fn matte() -> LabMaterial {
    LabMaterial {
        base_color: [0.8, 0.8, 0.8, 1.0],
        roughness: 1.0,
        ..LabMaterial::default()
    }
}

/// Clear thick glass, IOR 1.5.
fn glass() -> LabMaterial {
    LabMaterial {
        base_color: [1.0, 1.0, 1.0, 1.0],
        transmission: 1.0,
        transmission_thickness: 0.5,
        ior: 1.5,
        roughness: 0.0,
        ..LabMaterial::default()
    }
}

struct Object<'a> {
    geometry: &'a Geometry,
    material: &'a LabMaterial,
}

fn quality(caustics: bool) -> FrameQuality {
    FrameQuality {
        glass_caustics: caustics,
        ..FrameQuality::LAB
    }
}

/// The floor's linear radiance per pixel under an overhead sun.
fn render(device: &RenderDevice, objects: &[Object<'_>], quality: FrameQuality) -> Vec<[f32; 3]> {
    let post = PostSettings {
        enabled: true,
        bloom: false,
        auto_exposure: false,
        taa: false,
        exposure_ev: 12.0,
        ..PostSettings::default()
    };
    let meshes = objects
        .iter()
        .zip(1u64..)
        .map(|(object, key)| FrameMesh {
            is_static: false,
            mesh_key: key,
            material_key: key + 100,
            object_key: key + 200,
            vertices: &object.geometry.0,
            indices: &object.geometry.1,
            material: object.material,
            model: Mat4::IDENTITY.to_cols_array_2d(),
            joints: &[],
            receiver_layer: 0,
            shadow: ShadowCast::All,
            uv1: &[],
            lod_dither: 0.0,
        })
        .collect();
    let scene = FrameScene {
        width: W,
        height: H,
        eye: EYE,
        target: [0.0, 0.0, 0.0],
        fov_y: FOV_Y,
        near: 0.1,
        far: 40.0,
        depth_prepass: false,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(&post),
        fog: regia_render::FogSettings::default(),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 50_000.0),
        local_lights: &[],
        quality,
        meshes,
    };
    let mut renderer = FrameRenderer::new();
    renderer.request_hdr_capture();
    renderer.render_offscreen(device, &scene).expect("frame");
    let hdr = renderer
        .take_hdr_capture(device)
        .expect("readback")
        .expect("the post stack ran");
    hdr.rgb.iter().map(|c| [c[0], c[1], c[2]]).collect()
}

/// Where the view ray of a pixel meets the floor, and the floor area the pixel covers.
fn floor_point(x: u32, y: u32) -> Option<(f32, f32, f32)> {
    let eye = Vec3::from_array(EYE);
    let forward = (-eye).normalize();
    let right = forward.cross(Vec3::Y).normalize();
    let up = right.cross(forward);
    let tan = (FOV_Y * 0.5).tan();
    let hit = |px: f32, py: f32| {
        let dir = forward
            + right * ((px / W as f32 * 2.0 - 1.0) * tan * W as f32 / H as f32)
            + up * ((1.0 - py / H as f32 * 2.0) * tan);
        (dir.y < -1e-3).then(|| eye - dir * (eye.y / dir.y))
    };
    let (px, py) = (x as f32, y as f32);
    let center = hit(px + 0.5, py + 0.5)?;
    let across = hit(px + 1.0, py + 0.5)? - hit(px, py + 0.5)?;
    let down = hit(px + 0.5, py + 1.0)? - hit(px + 0.5, py)?;
    Some((center.x, center.z, across.cross(down).length()))
}

/// Mean and largest green ratio `with / open`, and the area-weighted sum of it, over the floor
/// points where `inside(x, z)`.
struct Region {
    mean: f32,
    max: f32,
    sum: f32,
}

fn region(with: &[[f32; 3]], open: &[[f32; 3]], inside: impl Fn(f32, f32) -> bool) -> Region {
    let (mut sum, mut area_sum, mut max) = (0.0f32, 0.0f32, 0.0f32);
    for y in 0..H {
        for x in 0..W {
            let Some((fx, fz, area)) = floor_point(x, y) else {
                continue;
            };
            if !inside(fx, fz) {
                continue;
            }
            let i = (y * W + x) as usize;
            let ratio = with[i][1] / open[i][1];
            sum += ratio * area;
            area_sum += area;
            max = max.max(ratio);
        }
    }
    assert!(area_sum > 0.0, "the region is in the view");
    Region {
        mean: sum / area_sum,
        max,
        sum,
    }
}

fn disc(cx: f32, cz: f32, r: f32) -> impl Fn(f32, f32) -> bool {
    move |x, z| (x - cx).powi(2) + (z - cz).powi(2) < r * r
}

fn floor() -> Geometry {
    plate([-6.0, 6.0], [-6.0, 6.0], 0.0)
}

/// The sphere of the focus tests: its paraxial focus (1.5 radii under the centre) is on the
/// floor, and no view ray to the floor under it crosses the glass.
const LENS_CENTER: Vec3 = Vec3::new(0.0, 1.05, 0.0);
const LENS_RADIUS: f32 = 0.5;

/// The wedge of the bend tests: flat top, an underside that climbs toward +x. The sun leaves it
/// bent toward its thick side, −x.
const WEDGE_X: [f32; 2] = [0.2, 0.8];
const WEDGE_Z: [f32; 2] = [-0.4, 0.4];
const WEDGE_TOP: f32 = 1.4;
const WEDGE_BOTTOM: [f32; 2] = [1.0, 1.3];

/// Sideways travel per meter of fall of a ray that leaves the wedge (Snell at its underside).
fn wedge_drift() -> f32 {
    let tilt = ((WEDGE_BOTTOM[1] - WEDGE_BOTTOM[0]) / (WEDGE_X[1] - WEDGE_X[0])).atan();
    ((1.5 * tilt.sin()).asin() - tilt).tan()
}

#[test]
fn a_glass_sphere_gathers_the_sun_into_a_bright_spot() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let (ground, lens) = (floor(), sphere(LENS_CENTER, LENS_RADIUS));
    let (matte, glass) = (matte(), glass());
    let bare = [Object {
        geometry: &ground,
        material: &matte,
    }];
    let with_lens = [
        Object {
            geometry: &ground,
            material: &matte,
        },
        Object {
            geometry: &lens,
            material: &glass,
        },
    ];
    let open = render(&device, &bare, quality(true));
    let on = render(&device, &with_lens, quality(true));
    let off = render(&device, &with_lens, quality(false));

    let spot = region(&on, &open, disc(0.0, 0.0, 0.08));
    assert!(spot.mean > 1.5, "the lens focuses the sun: {}", spot.mean);
    let straight = region(&off, &open, disc(0.0, 0.0, 0.08));
    assert!(
        (straight.mean - 0.96).abs() < 0.02,
        "without caustics the glass tints straight down: {}",
        straight.mean
    );
    // The light in the spot is taken from the ring under the rim.
    let ring = region(&on, &open, |x, z| {
        let r = x.hypot(z);
        (0.42..0.47).contains(&r)
    });
    assert!(ring.mean < 0.6, "the rim's light went to the spot: {}", ring.mean);
    // What lands is what fell on the sphere, less the reflection at its two surfaces.
    let around = |x: f32, z: f32| x.hypot(z) < 1.2;
    let lit = region(&on, &open, around).sum;
    let bare_sum = region(&open, &open, around).sum;
    let caught = std::f32::consts::PI * LENS_RADIUS * LENS_RADIUS;
    let kept = 1.0 - (bare_sum - lit) / caught;
    assert!(
        (0.70..1.0).contains(&kept),
        "the floor keeps {kept} of the light that fell on the sphere"
    );
}

/// The blocker stands between the glass and the floor, inside the converging beam.
#[test]
fn a_blocker_under_the_glass_leaves_no_caustic_behind_it() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let (ground, lens) = (floor(), sphere(LENS_CENTER, LENS_RADIUS));
    // Under the whole beam: the light that enters the sphere cannot pass.
    let blocker = plate([-0.55, 0.55], [-0.55, 0.55], 0.3);
    let (matte, glass) = (matte(), glass());
    let object = |geometry, material| Object { geometry, material };
    let open = render(&device, &[object(&ground, &matte)], quality(true));
    let blocked = render(
        &device,
        &[object(&ground, &matte), object(&blocker, &matte)],
        quality(true),
    );
    let with_glass = render(
        &device,
        &[
            object(&ground, &matte),
            object(&blocker, &matte),
            object(&lens, &glass),
        ],
        quality(true),
    );
    // Floor points the camera sees past the blocker: its lit top hides the others.
    let seen = |x: f32, z: f32| {
        let at = Vec3::from_array(EYE).lerp(Vec3::new(x, 0.0, z), 1.0 - 0.3 / EYE[1]);
        at.x.abs() > 0.57 || at.z.abs() > 0.57
    };
    let under = |x: f32, z: f32| x.abs() < 0.5 && z.abs() < 0.5 && seen(x, z);
    let (behind, behind_without) = (region(&with_glass, &open, under), region(&blocked, &open, under));
    assert!(
        behind.max <= behind_without.max + 1e-4,
        "caustic light behind the blocker: {} over {}",
        behind.max,
        behind_without.max
    );
    // Nor past its shadow's edge, on the floor the open sun lights.
    let around = |x: f32, z: f32| x.hypot(z) < 1.3 && !(x.abs() < 0.62 && z.abs() < 0.62) && seen(x, z);
    let (edge, edge_without) = (
        region(&with_glass, &open, around),
        region(&blocked, &open, around),
    );
    assert!(
        (edge.mean - edge_without.mean).abs() < 0.005,
        "caustic light around the blocker's shadow: {} against {}",
        edge.mean,
        edge_without.mean
    );
}

/// The refracted beam lands on floor the sun also reaches directly, so only a test of the bent
/// ray itself sees the blocker: its own shadow falls elsewhere.
#[test]
fn a_blocker_in_the_bent_beam_leaves_no_caustic_where_it_would_land() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let ground = floor();
    let wedge = block(WEDGE_X, WEDGE_Z, WEDGE_TOP, WEDGE_BOTTOM);
    let drift = wedge_drift();
    // The beam leaves the underside and drifts to −x: where it crosses a height, by the ray.
    let crossing = |x: f32, y: f32| {
        let leave = WEDGE_BOTTOM[0]
            + (x - WEDGE_X[0]) / (WEDGE_X[1] - WEDGE_X[0]) * (WEDGE_BOTTOM[1] - WEDGE_BOTTOM[0]);
        x - (leave - y) * drift
    };
    let landing = [crossing(WEDGE_X[0], 0.0), crossing(WEDGE_X[1], 0.0)];
    let blocker_y = 0.7;
    let blocker = plate(
        [
            crossing(WEDGE_X[0], blocker_y) - 0.05,
            crossing(WEDGE_X[1], blocker_y) + 0.05,
        ],
        [-0.5, 0.5],
        blocker_y,
    );
    let (matte, glass) = (matte(), glass());
    let object = |geometry, material| Object { geometry, material };
    let open = render(&device, &[object(&ground, &matte)], quality(true));
    let bent = render(
        &device,
        &[object(&ground, &matte), object(&wedge, &glass)],
        quality(true),
    );
    let blocked = render(
        &device,
        &[
            object(&ground, &matte),
            object(&blocker, &matte),
            object(&wedge, &glass),
        ],
        quality(true),
    );
    // The part of the landing patch that neither the wedge nor the blocker stands over.
    let clear_to = (crossing(WEDGE_X[0], blocker_y) - 0.05).min(WEDGE_X[0]) - 0.05;
    let patch = |x: f32, z: f32| x > landing[0] + 0.04 && x < clear_to && z.abs() < 0.3;
    let lit = region(&bent, &open, patch);
    assert!(
        lit.mean > 1.5,
        "the bent beam adds to the direct sun at {landing:?}: {}",
        lit.mean
    );
    let dark = region(&blocked, &open, patch);
    assert!(
        (dark.max - 1.0).abs() < 0.01 && (dark.mean - 1.0).abs() < 0.005,
        "the blocker stops the bent beam: mean {} max {}",
        dark.mean,
        dark.max
    );
}

#[test]
fn glass_in_shadow_casts_no_caustic() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let ground = floor();
    let wedge = block(WEDGE_X, WEDGE_Z, WEDGE_TOP, WEDGE_BOTTOM);
    // A roof over the wedge alone: the floor where the beam would land is in the sun.
    let roof = plate([WEDGE_X[0] - 0.02, WEDGE_X[1] + 0.02], [-0.45, 0.45], 1.6);
    let (matte, glass) = (matte(), glass());
    let object = |geometry, material| Object { geometry, material };
    let open = render(&device, &[object(&ground, &matte)], quality(true));
    let shaded = render(
        &device,
        &[
            object(&ground, &matte),
            object(&roof, &matte),
            object(&wedge, &glass),
        ],
        quality(true),
    );
    let sunlit = region(&shaded, &open, |x, z| (-0.8..0.1).contains(&x) && z.abs() < 0.3);
    assert!(
        (sunlit.max - 1.0).abs() < 0.01,
        "shaded glass sent light out: {}",
        sunlit.max
    );
}

/// Parallel faces do not bend the sun: the caustic is the straight tint.
#[test]
fn a_flat_slab_passes_the_same_light_as_its_straight_tint() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let ground = floor();
    let slab = block([-0.5, 0.5], [-0.5, 0.5], 1.2, [1.0, 1.0]);
    let matte = matte();
    let tinted = LabMaterial {
        base_color: [1.0, 0.6, 0.3, 1.0],
        ..glass()
    };
    let object = |geometry, material| Object { geometry, material };
    let objects = [object(&ground, &matte), object(&slab, &tinted)];
    let open = render(&device, &[object(&ground, &matte)], quality(true));
    let on = render(&device, &objects, quality(true));
    let off = render(&device, &objects, quality(false));
    let under = |x: f32, z: f32| x.abs() < 0.4 && z.abs() < 0.4;
    let (with, without) = (region(&on, &open, under), region(&off, &open, under));
    assert!(
        (without.mean - 0.576).abs() < 0.02,
        "the straight tint: {}",
        without.mean
    );
    assert!(
        (with.mean - without.mean).abs() < 0.03 * without.mean,
        "the slab's caustic {} against its tint {}",
        with.mean,
        without.mean
    );
    assert!(
        with.max < without.max * 1.08,
        "an even slab lights evenly: {} against {}",
        with.max,
        without.max
    );
}

/// Thin panes and frames without glass draw as they do with the feature off.
#[test]
fn nothing_changes_without_thick_glass() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let ground = floor();
    let pane = plate([-0.6, 0.6], [-0.6, 0.6], 1.0);
    let matte = matte();
    let thin = LabMaterial {
        transmission_thickness: 0.0,
        ..glass()
    };
    let object = |geometry, material| Object { geometry, material };
    let bare = [object(&ground, &matte)];
    let with_pane = [object(&ground, &matte), object(&pane, &thin)];
    for objects in [&bare[..], &with_pane[..]] {
        assert_eq!(
            render(&device, objects, quality(true)),
            render(&device, objects, quality(false)),
            "the switch alone changed a frame of {} objects",
            objects.len()
        );
    }
}
