// SPDX-License-Identifier: MPL-2.0
//! Water bodies shaped by an imported triangle mesh ([`WaterShape::Mesh`], ADR-14610).
//!
//! An L-shaped mesh over `[-6, 6] x [-6, 6]` with the `[0, 6] x [0, 6]` corner left out answers
//! inside in each arm and outside in the corner gap, on every query (probe, surface, raycast) and
//! on the GPU: the frame shows water over both arms and bare ground in the gap. One arm is wound
//! the other way round, so the draw must be two-sided to show it.

use regia_core::glam::{Mat4, Vec3};
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabMaterial,
    LabVertex, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, ShadowCast,
};
use regia_terrain::water_body::build_mesh;
use regia_terrain::{
    WaterBody, WaterBodyError, WaterClock, WaterLook, WaterMeshVertex, WaterRenderer, WaterShape, WaterTier,
};

const W: u32 = 256;
const H: u32 = 256;

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The L's corners: a south strip `[-6, 6] x [-6, 0]` and a west column `[-6, 0] x [0, 6]`.
fn l_vertices(y: f32) -> Vec<WaterMeshVertex> {
    [
        [-6.0, -6.0],
        [0.0, -6.0],
        [6.0, -6.0],
        [6.0, 0.0],
        [0.0, 0.0],
        [-6.0, 0.0],
        [0.0, 6.0],
        [-6.0, 6.0],
    ]
    .into_iter()
    .map(|[x, z]| WaterMeshVertex::at([x, y, z]))
    .collect()
}

/// Six triangles. The west column (the last two) is wound clockwise seen from above, the rest
/// counter-clockwise, so a one-sided draw would drop one arm.
fn l_indices() -> Vec<u32> {
    vec![
        0, 1, 4, 0, 4, 5, // south-west square
        1, 2, 3, 1, 3, 4, // south-east square
        5, 4, 6, 5, 6, 7, // west column, reversed winding
    ]
}

fn l_look() -> WaterLook {
    let mut look = WaterLook::lake();
    look.absorption = [2.4, 0.5, 0.35];
    look.scattering = 1.4;
    look.scatter_color = [0.05, 0.32, 0.55];
    look
}

fn l_body() -> WaterBody {
    match WaterBody::mesh(l_vertices(0.0), l_indices(), Mat4::IDENTITY, l_look()) {
        Ok(body) => body,
        Err(err) => panic!("L mesh refused: {err}"),
    }
}

#[test]
fn l_mesh_reports_inside_each_arm_and_outside_the_corner_gap() {
    let body = l_body();
    assert!(matches!(body.shape, WaterShape::Mesh { .. }));
    let clock = WaterClock::default();
    for (x, z) in [(-3.0, 3.0), (3.0, -3.0), (-3.0, -3.0)] {
        let p = body.probe(x, z);
        assert!(p.is_some(), "({x}, {z}) is on the L");
        let s = body.surface(x, z, &clock);
        assert!(
            s.is_some_and(|s| s.height.abs() < 1.0e-5),
            "({x}, {z}) surface at 0: {s:?}"
        );
    }
    for (x, z) in [(3.0, 3.0), (0.5, 0.5), (5.9, 5.9), (7.0, -3.0), (-3.0, 7.0)] {
        assert!(body.probe(x, z).is_none(), "({x}, {z}) is off the L");
        assert!(body.surface(x, z, &clock).is_none(), "({x}, {z}) has no surface");
    }
    // A ray straight down hits the arm and passes through the corner gap.
    let down = [0.0, -1.0, 0.0];
    let hit = body.raycast([-3.0, 10.0, 3.0], down, 50.0, &clock);
    assert!(
        hit.is_some_and(|h| (h.point[1]).abs() < 1.0e-3),
        "arm hit: {hit:?}"
    );
    assert!(
        body.raycast([3.0, 10.0, 3.0], down, 50.0, &clock).is_none(),
        "gap has no hit"
    );
    // The box covers the mesh, not more.
    let (lo, hi) = body.bounds();
    assert!(lo[0] <= -6.0 && hi[0] >= 6.0 && lo[2] <= -6.0 && hi[2] >= 6.0);
    assert!(hi[0] < 6.01 && lo[1] > -0.01 && hi[1] < 0.01);
}

#[test]
fn mesh_queries_follow_heights_flow_depth_and_a_transform() {
    let mut vertices = l_vertices(0.0);
    for v in &mut vertices {
        // A surface that falls 1 m per 6 m toward +x, flowing that way, 2 m deep everywhere.
        v.position[1] = -v.position[0] / 6.0;
        v.flow = [1.5, 0.0];
        v.depth = Some(2.0);
    }
    let lift = Mat4::from_translation(Vec3::new(100.0, 5.0, -20.0));
    let body = match WaterBody::mesh(vertices, l_indices(), lift, l_look()) {
        Ok(body) => body,
        Err(err) => panic!("sloped mesh refused: {err}"),
    };
    let p = body.probe(103.0, -23.0);
    let Some(p) = p else {
        panic!("moved mesh holds its south-east arm");
    };
    assert!(
        (p.surface_height - 4.5).abs() < 1.0e-4,
        "height {}",
        p.surface_height
    );
    assert!((p.flow[0] - 1.5).abs() < 1.0e-5 && p.flow[1].abs() < 1.0e-5);
    assert_eq!(p.depth, Some(2.0));
    assert!(body.probe(103.0, -17.0).is_none(), "the gap moved with the mesh");
    let Some(s) = body.surface(97.0, -17.0, &WaterClock::default()) else {
        panic!("west column moved with the mesh");
    };
    assert!(
        s.normal[1] > 0.9 && s.normal[0] > 0.1,
        "normal tilts downhill: {:?}",
        s.normal
    );
    assert_eq!(s.depth, Some(2.0));
}

/// Two flat pieces side by side, the west one at 0 m and the east one at 1 m, with no wall
/// between them.
fn step_body() -> WaterBody {
    let vertices: Vec<WaterMeshVertex> = [
        [-6.0, 0.0, -1.0],
        [0.0, 0.0, -1.0],
        [0.0, 0.0, 1.0],
        [-6.0, 0.0, 1.0],
        [0.0, 1.0, -1.0],
        [6.0, 1.0, -1.0],
        [6.0, 1.0, 1.0],
        [0.0, 1.0, 1.0],
    ]
    .into_iter()
    .map(WaterMeshVertex::at)
    .collect();
    let indices = vec![0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7];
    match WaterBody::mesh(vertices, indices, Mat4::IDENTITY, l_look()) {
        Ok(body) => body,
        Err(err) => panic!("step mesh refused: {err}"),
    }
}

#[test]
fn mesh_raycast_does_not_hit_the_step_between_two_pieces() {
    let body = step_body();
    let clock = WaterClock::default();
    // Level between the two heights: the ray runs over the low piece and under the high one, and
    // crosses neither surface.
    let level = body.raycast([-5.0, 0.5, 0.0], [1.0, 0.0, 0.0], 20.0, &clock);
    assert!(level.is_none(), "a level ray meets no surface: {level:?}");
    // Down a slope through the gap's plane: it meets the high piece where the ray is.
    let dir = [1.0, -0.25, 0.0];
    let origin = [-2.0, 2.0, 0.0];
    let Some(hit) = body.raycast(origin, dir, 20.0, &clock) else {
        panic!("the falling ray meets the high piece");
    };
    let len = (dir[0] * dir[0] + dir[1] * dir[1]).sqrt();
    let on_ray = [
        origin[0] + dir[0] / len * hit.distance,
        origin[1] + dir[1] / len * hit.distance,
    ];
    assert!(
        (hit.point[0] - 2.0).abs() < 1.0e-4 && (hit.point[1] - 1.0).abs() < 1.0e-4,
        "hit at x = 2 on the 1 m piece: {hit:?}"
    );
    assert!(
        (on_ray[0] - hit.point[0]).abs() < 1.0e-4 && (on_ray[1] - hit.point[1]).abs() < 1.0e-4,
        "the hit point lies on the ray at its distance: {hit:?} vs {on_ray:?}"
    );
    assert!(!hit.from_below && hit.normal[1] > 0.999, "{hit:?}");
}

#[test]
fn mesh_raycast_hits_a_sloped_surface_on_the_ray() {
    let mut vertices = l_vertices(0.0);
    for v in &mut vertices {
        v.position[1] = -v.position[0] / 6.0;
    }
    let body = match WaterBody::mesh(vertices, l_indices(), Mat4::IDENTITY, l_look()) {
        Ok(body) => body,
        Err(err) => panic!("sloped mesh refused: {err}"),
    };
    let clock = WaterClock::default();
    let origin = [-5.0, 4.0, -3.0];
    let dir = [0.6, -0.8, 0.0];
    let Some(hit) = body.raycast(origin, dir, 30.0, &clock) else {
        panic!("the ray meets the south arm");
    };
    let p = [
        origin[0] + dir[0] * hit.distance,
        origin[1] + dir[1] * hit.distance,
        origin[2] + dir[2] * hit.distance,
    ];
    for k in 0..3 {
        assert!(
            (p[k] - hit.point[k]).abs() < 1.0e-4,
            "on the ray: {hit:?} vs {p:?}"
        );
    }
    assert!(
        (hit.point[1] + hit.point[0] / 6.0).abs() < 1.0e-4,
        "on the slope: {hit:?}"
    );
    // From under the surface, the same line climbs out through it.
    let below = body.raycast([p[0], p[1] - 1.0, p[2]], [0.0, 1.0, 0.0], 5.0, &clock);
    assert!(
        below.is_some_and(|h| h.from_below && (h.distance - 1.0).abs() < 1.0e-4),
        "{below:?}"
    );
}

#[test]
fn set_surface_mesh_follows_displaced_vertices() {
    let mut body = l_body();
    let mut displaced = l_vertices(0.0);
    displaced[5].position[1] = 1.0;
    assert_eq!(body.set_surface_mesh(displaced, l_indices()), Ok(()));
    let Some(p) = body.probe(-6.0, 0.0) else {
        panic!("displaced vertex is on the mesh");
    };
    assert!(
        (p.surface_height - 1.0).abs() < 1.0e-5,
        "height {}",
        p.surface_height
    );
    // A refused mesh leaves the body as it was.
    let before = body.clone();
    assert!(body.set_surface_mesh(l_vertices(0.0), vec![0, 1, 99]).is_err());
    assert_eq!(body, before);
}

#[test]
fn mesh_validation_refuses_bad_geometry() {
    let look = WaterLook::lake();
    let id = Mat4::IDENTITY;
    let quad = l_vertices(0.0);
    assert!(matches!(
        WaterBody::mesh(quad.clone(), vec![0, 1], id, look),
        Err(WaterBodyError::MeshIndices(_))
    ));
    assert!(matches!(
        WaterBody::mesh(quad.clone(), vec![0, 1, 8], id, look),
        Err(WaterBodyError::MeshIndices(_))
    ));
    assert!(matches!(
        WaterBody::mesh(quad.clone(), Vec::new(), id, look),
        Err(WaterBodyError::MeshDegenerate(_))
    ));
    // Vertical only: no area in plan.
    let wall = vec![
        WaterMeshVertex::at([0.0, 0.0, 0.0]),
        WaterMeshVertex::at([1.0, 0.0, 0.0]),
        WaterMeshVertex::at([1.0, 1.0, 0.0]),
    ];
    assert!(matches!(
        WaterBody::mesh(wall, vec![0, 1, 2], id, look),
        Err(WaterBodyError::MeshDegenerate(_))
    ));
    let mut nan = quad.clone();
    nan[3].position[1] = f32::NAN;
    assert!(matches!(
        WaterBody::mesh(nan, l_indices(), id, look),
        Err(WaterBodyError::NotFinite(_))
    ));
    let mut fast = quad;
    fast[0].flow = [100.0, 0.0];
    assert!(matches!(
        WaterBody::mesh(fast, l_indices(), id, look),
        Err(WaterBodyError::OutOfRange { .. })
    ));
    // Swell and ocean stay on planes.
    let mut body = l_body();
    body.swell = Some(regia_terrain::Swell::default());
    assert_eq!(body.validate(), Err(WaterBodyError::SwellNeedsPlane));
}

#[test]
fn mesh_body_draws_exactly_its_triangles() {
    let body = l_body();
    let (mesh, slots) = build_mesh(&[&body]);
    assert_eq!(slots, vec![Some(0)], "a valid mesh body gets a slot");
    assert_eq!(
        mesh.indices.len(),
        l_indices().len(),
        "one GPU triangle per mesh triangle"
    );
    let mut corners: Vec<[i32; 2]> = mesh
        .vertices
        .iter()
        .map(|v| [v.position[0] as i32, v.position[2] as i32])
        .collect();
    corners.sort_unstable();
    corners.dedup();
    assert!(
        !corners.contains(&[6, 6]),
        "nothing is drawn at the gap's far corner: {corners:?}"
    );
    assert_eq!(corners.len(), 8);
}

#[test]
fn mesh_body_round_trips_through_serde() {
    let mut vertices = l_vertices(0.0);
    vertices[0].depth = Some(1.25);
    vertices[1].flow = [0.5, -0.25];
    let body = match WaterBody::mesh(vertices, l_indices(), Mat4::IDENTITY, l_look()) {
        Ok(body) => body,
        Err(err) => panic!("{err}"),
    };
    let json = match serde_json::to_string(&body) {
        Ok(json) => json,
        Err(err) => panic!("{err}"),
    };
    assert!(json.contains("\"mesh\""), "{json}");
    let back: WaterBody = match serde_json::from_str(&json) {
        Ok(back) => back,
        Err(err) => panic!("{err}"),
    };
    assert_eq!(back, body);
}

fn shared_device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

struct OverheadScene {
    verts: Vec<LabVertex>,
    indices: Vec<u32>,
    mat: LabMaterial,
    post: PostSettings,
}

impl OverheadScene {
    fn new() -> Self {
        let (y, s) = (-2.0, 14.0);
        let verts = vec![
            LabVertex::from_pos_normal_uv([-s, y, -s], [0.0, 1.0, 0.0], [0.0, 0.0]),
            LabVertex::from_pos_normal_uv([s, y, -s], [0.0, 1.0, 0.0], [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([s, y, s], [0.0, 1.0, 0.0], [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([-s, y, s], [0.0, 1.0, 0.0], [0.0, 1.0]),
        ];
        Self {
            verts,
            indices: vec![0, 2, 1, 0, 3, 2],
            mat: LabMaterial {
                base_color: [0.82, 0.68, 0.44, 1.0],
                roughness: 0.9,
                ..LabMaterial::default()
            },
            post: PostSettings {
                auto_exposure: false,
                exposure_ev: 14.0,
                bloom: false,
                taa: false,
                ..PostSettings::golden_deterministic()
            },
        }
    }

    fn frame(&self) -> FrameScene<'_> {
        let profile = RenderProfile::from_preset(RenderProfilePreset::DesktopHigh);
        let mut quality = FrameQuality::from_profile(&profile);
        quality.msaa_samples = 1;
        quality.screen_space_refraction = false;
        quality.horizontal_plus = false;
        FrameScene {
            width: W,
            height: H,
            eye: [0.0, 18.0, 0.01],
            target: [0.0, 0.0, 0.0],
            fov_y: 0.8,
            near: 0.2,
            far: 100.0,
            depth_prepass: true,
            directional_shadows: true,
            ibl: true,
            exposure_ev: 14.0,
            ambient_lux: 20_000.0,
            double_sided: false,
            post: Some(&self.post),
            fog: FogSettings::default(),
            directional: DirectionalLightUniform::new([0.2, -0.9, -0.3], [1.0, 0.98, 0.94], 100_000.0),
            local_lights: &[],
            quality,
            meshes: vec![FrameMesh {
                is_static: false,
                mesh_key: 1,
                material_key: 1,
                object_key: 1,
                vertices: &self.verts,
                indices: &self.indices,
                material: &self.mat,
                model: Mat4::IDENTITY.to_cols_array_2d(),
                joints: &[],
                receiver_layer: 0,
                shadow: ShadowCast::Off,
                uv1: &[],
                lod_dither: 0.0,
            }],
        }
    }
}

fn project_pixel(world: [f32; 3]) -> (u32, u32) {
    let view = regia_render::view_math::look_at_view(Vec3::new(0.0, 18.0, 0.01), Vec3::ZERO, Vec3::Y);
    let proj = regia_core::glam::camera::rh::proj::directx::perspective(0.8, W as f32 / H as f32, 0.2, 100.0);
    let clip = proj * view * Vec3::from_array(world).extend(1.0);
    let ndc = clip.truncate() / clip.w;
    let px = ((ndc.x * 0.5 + 0.5) * W as f32).clamp(0.0, (W - 1) as f32) as u32;
    let py = ((0.5 - ndc.y * 0.5) * H as f32).clamp(0.0, (H - 1) as f32) as u32;
    (px, py)
}

fn pixel_rgb(pixels: &[u8], (px, py): (u32, u32)) -> [u8; 3] {
    let i = ((py * W + px) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2]]
}

fn max_channel_diff(a: [u8; 3], b: [u8; 3]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

#[test]
fn l_mesh_draws_only_over_the_mesh_from_either_winding() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let device = shared_device();
    let scene = OverheadScene::new();
    let bare = FrameRenderer::new()
        .render_offscreen(&device, &scene.frame())
        .expect("bare frame")
        .pixels;
    let body = l_body();
    let water = WaterRenderer::new(&device);
    water.set_tier(WaterTier::High);
    water.set_clock(WaterClock::default());
    water.set_bodies(&[&body]);
    let mut renderer = FrameRenderer::new();
    renderer.set_translucent_layers(vec![water.layer()]);
    let wet = renderer
        .render_offscreen(&device, &scene.frame())
        .expect("water frame")
        .pixels;
    let diff = |world: [f32; 3]| {
        let px = project_pixel(world);
        let (a, b) = (pixel_rgb(&bare, px), pixel_rgb(&wet, px));
        (max_channel_diff(a, b), a, b)
    };
    for arm in [[-3.0, 0.0, 3.0], [3.0, 0.0, -3.0], [-3.0, 0.0, -3.0]] {
        let (d, a, b) = diff(arm);
        assert!(
            d >= 25,
            "arm {arm:?} must show water (diff={d}, bare={a:?}, water={b:?})"
        );
    }
    for dry in [[3.0, -2.0, 3.0], [4.5, -2.0, 1.5], [1.5, -2.0, 4.5]] {
        let (d, a, b) = diff(dry);
        assert!(
            d <= 2,
            "gap {dry:?} must stay bare ground (diff={d}, bare={a:?}, water={b:?})"
        );
    }
}
