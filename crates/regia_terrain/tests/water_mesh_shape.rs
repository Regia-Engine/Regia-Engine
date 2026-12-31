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
use regia_terrain::water_body::{ShoreBakeDesc, ShoreField, Swell, build_mesh};
use regia_terrain::{
    DisplacementWave, RadialProfile, WaterBody, WaterBodyError, WaterClock, WaterLook, WaterMeshVertex,
    WaterRenderer, WaterShape, WaterTier, WorldDisplacement, WorldField,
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

#[test]
fn shore_swell_steep_mesh_shades_with_true_normal() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let device = shared_device();
    let scene = OverheadScene::new();
    let mut look = l_look();
    // Silence ripples so the debug normal view exposes the mesh's geometric normal directly.
    look.normal_strength = 0.0;
    let steep_verts = [
        [-4.0, 4.0, -4.0],
        [4.0, -4.0, -4.0],
        [4.0, -4.0, 4.0],
        [-4.0, 4.0, 4.0],
    ]
    .map(WaterMeshVertex::at)
    .to_vec();
    let flat_verts = [
        [-4.0, 0.0, -4.0],
        [4.0, 0.0, -4.0],
        [4.0, 0.0, 4.0],
        [-4.0, 0.0, 4.0],
    ]
    .map(WaterMeshVertex::at)
    .to_vec();
    let indices = vec![0, 1, 2, 0, 2, 3];
    let steep_body =
        WaterBody::mesh(steep_verts, indices.clone(), Mat4::IDENTITY, look).expect("45-degree mesh");
    let flat_body = WaterBody::mesh(flat_verts, indices, Mat4::IDENTITY, look).expect("flat mesh");

    let render_normal = |body: &WaterBody| {
        let water = WaterRenderer::new(&device);
        water.set_tier(WaterTier::High);
        water.set_clock(WaterClock::default());
        water.set_debug(regia_terrain::water_body::WaterDebug::Normal);
        water.set_bodies(&[body]);
        let mut renderer = FrameRenderer::new();
        renderer.set_translucent_layers(vec![water.layer()]);
        renderer
            .render_offscreen(&device, &scene.frame())
            .expect("normal debug frame")
            .pixels
    };

    let center = project_pixel([0.0, 0.0, 0.0]);
    let flat_px = pixel_rgb(&render_normal(&flat_body), center);
    let steep_px = pixel_rgb(&render_normal(&steep_body), center);
    // Flat normal is (0, 1, 0) -> (0.5, 1.0, 0.5): green clearly exceeds red.
    assert!(
        flat_px[1] > flat_px[0] + 15,
        "flat mesh debug normal should have G > R: {flat_px:?}"
    );
    // 45-degree slope y = -x has unit normal (+0.707, +0.707, 0) -> (0.854, 0.854, 0.5): R ~ G
    // and R is substantially higher than on the flat mesh.
    assert!(
        steep_px[0] > flat_px[0] + 15 && steep_px[0].abs_diff(steep_px[1]) <= 12,
        "45-degree mesh must shade with its true tilted normal, not upward (0,1,0): steep={steep_px:?}, flat={flat_px:?}"
    );
}

/// Reads a [`W`] x [`H`] single-sample `Depth32Float` texture back, row by row.
fn read_depth(device: &RenderDevice, texture: &wgpu::Texture) -> Vec<f32> {
    let (d, q) = (&device.device, &device.queue);
    // 256 texels of 4 bytes make a 1024-byte row, already a multiple of the copy alignment.
    let size = u64::from(W * H * 4);
    let staging = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("depth staging"),
        size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("depth copy"),
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::DepthOnly,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &staging,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(W * 4),
                rows_per_image: Some(H),
            },
        },
        texture.size(),
    );
    q.submit(Some(encoder.finish()));
    let slice = staging.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    d.poll(wgpu::PollType::wait_indefinitely()).expect("poll");
    rx.recv().expect("map callback").expect("map");
    let data = slice.get_mapped_range().expect("mapped range");
    bytemuck::cast_slice(&data).to_vec()
}

/// A world wave that moves the whole L up (or down) by about `height` meters.
fn world_wave(height: f32) -> WorldField {
    let world = WorldDisplacement::default();
    world
        .set_waves(&[DisplacementWave {
            profile: RadialProfile::Bell { half_width: 200.0 },
            max_height: height,
            ramp_up: 0.0,
            ramp_down: 1000.0,
            ..DisplacementWave::default()
        }])
        .expect("a valid wave");
    world.field()
}

/// A bed that meets level 0 at x = -2 and rises by 0.2 m per meter to the east.
fn sloped_shore() -> ShoreField {
    ShoreField::bake(
        &ShoreBakeDesc {
            level: 0.0,
            min: [-8.0, -8.0],
            max: [8.0, 8.0],
            cell: 0.5,
            period: 8.0,
        },
        |x, _| (x + 2.0) * 0.2,
    )
    .expect("bake shore")
}

#[test]
fn a_world_wave_floods_and_drains_a_mesh_shore() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let device = shared_device();
    let scene = OverheadScene::new();
    let bare = FrameRenderer::new()
        .render_offscreen(&device, &scene.frame())
        .expect("bare frame")
        .pixels;
    let body = l_body();
    let shore = std::sync::Arc::new(sloped_shore());
    // How much the water changes the pixel of the surface over `(x, -3)`.
    let shown = |x: f32, height: f32| {
        let water = WaterRenderer::new(&device);
        water.set_tier(WaterTier::High);
        water.set_clock(WaterClock::default());
        water.set_bodies(&[&body]);
        water.set_shores(&[Some(shore.clone())]);
        water.set_world_displacement(&world_wave(height));
        let mut renderer = FrameRenderer::new();
        renderer.set_translucent_layers(vec![water.layer()]);
        let wet = renderer
            .render_offscreen(&device, &scene.frame())
            .expect("water frame")
            .pixels;
        let px = project_pixel([x, height, -3.0]);
        max_channel_diff(pixel_rgb(&bare, px), pixel_rgb(&wet, px))
    };
    assert!(shown(-4.0, 0.0) >= 25, "at rest the west arm is wet");
    assert!(shown(3.0, 0.0) <= 2, "at rest the east arm is dry");
    assert!(shown(3.0, 2.0) >= 25, "2 m of lift floods a bed 1 m up");
    assert!(shown(-4.0, -1.0) <= 2, "a 1 m trough drains a bed 0.4 m down");
}

#[test]
fn an_eye_in_a_flooded_bank_is_under_water() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let device = shared_device();
    let shore = std::sync::Arc::new(sloped_shore());
    let depth = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("scene depth"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Depth32Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let view = depth.create_view(&wgpu::TextureViewDescriptor::default());
    let still = WaterBody::plane([0.0; 3], [6.0, 6.0], l_look());
    let mut swell = still.clone();
    swell.swell = Some(Swell::open_sea([1.0, 0.0], 0.02, 20.0, 1));
    for (name, body) in [("mesh", &l_body()), ("still plane", &still), ("swell", &swell)] {
        for refraction in [false, true] {
            // The bed is 1 m up at x = 3; the eye is half a meter over it.
            let under = |height: f32| {
                let water = WaterRenderer::new(&device);
                water.set_tier(WaterTier::High);
                water.set_clock(WaterClock::default());
                water.set_underwater(true);
                water.set_shore_refraction(refraction);
                water.set_bodies(&[body]);
                water.set_shores(&[Some(shore.clone())]);
                water.set_world_displacement(&world_wave(height));
                let mut encoder = device
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                let camera = regia_render::LayerCamera {
                    eye: [3.0, 1.5, -3.0],
                    target: [3.0, 1.5, 0.0],
                    ..overhead_camera()
                };
                water.layer().simulate(&view, &camera, &mut encoder);
                device.queue.submit(Some(encoder.finish()));
                water.stats().underwater
            };
            assert!(!under(0.0), "{name}, refraction {refraction}: dry at rest");
            assert!(under(2.0), "{name}, refraction {refraction}: flooded by 2 m");
        }
    }
}

/// The camera [`project_pixel`] projects with.
fn overhead_camera() -> regia_render::LayerCamera {
    regia_render::LayerCamera {
        eye: [0.0, 18.0, 0.01],
        target: [0.0, 0.0, 0.0],
        up: [0.0, 1.0, 0.0],
        fov_y: 0.8,
        near: 0.2,
        far: 100.0,
        width: W,
        height: H,
        exposure: 1.0,
        display_exposure: 1.0,
        hdr: true,
        sun_direction: [-0.2, 0.9, 0.3],
        sun_color: [1.0, 1.0, 1.0],
        sun_illuminance: 80_000.0,
        sky_ambient: None,
    }
}

/// The lava depth pass stops at the shore with the colour pass: over dry bed it leaves the
/// scene depth alone, so fog and haze still see the ground there.
#[test]
fn lava_mesh_writes_no_scene_depth_over_dry_shore() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let device = shared_device();
    let look = WaterLook::lava(regia_terrain::LavaLook::default());
    let body = WaterBody::mesh(l_vertices(0.0), l_indices(), Mat4::IDENTITY, look).expect("lava mesh");
    // The west arm is wet, the east arm dry.
    let field = sloped_shore();
    let depth = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("scene depth"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Depth32Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = depth.create_view(&wgpu::TextureViewDescriptor::default());
    let camera = overhead_camera();
    let scene_depth = |shores: &[Option<std::sync::Arc<regia_terrain::water_body::ShoreField>>],
                       height: f32| {
        let water = WaterRenderer::new(&device);
        water.set_tier(WaterTier::High);
        water.set_clock(WaterClock::default());
        water.set_bodies(&[&body]);
        water.set_shores(shores);
        water.set_world_displacement(&world_wave(height));
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("lava depth"),
            });
        drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("clear depth"),
            color_attachments: &[],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        }));
        let layer = water.layer();
        layer.simulate(&view, &camera, &mut encoder);
        layer.draw_scene_depth(&mut encoder, &view);
        device.queue.submit(Some(encoder.finish()));
        assert_eq!(water.stats().shore_fields, shores.len() as u32);
        read_depth(&device, &depth)
    };
    let at = |depths: &[f32], world| {
        let (x, y) = project_pixel(world);
        depths[(y * W + x) as usize]
    };
    let (wet, dry) = ([-4.0, 0.0, -3.0], [3.0, 0.0, -3.0]);
    let open = scene_depth(&[], 0.0);
    assert!(
        at(&open, wet) < 1.0 && at(&open, dry) < 1.0,
        "no shore: both arms"
    );
    let shores = [Some(std::sync::Arc::new(field))];
    let clipped = scene_depth(&shores, 0.0);
    assert!(at(&clipped, wet) < 1.0, "lava over the wet side writes depth");
    assert_eq!(at(&clipped, dry), 1.0, "lava over the dry side writes none");
    let flooded = scene_depth(&shores, 2.0);
    assert!(
        at(&flooded, [3.0, 2.0, -3.0]) < 1.0,
        "a 2 m wave floods the dry side"
    );
    let drained = scene_depth(&shores, -1.0);
    assert_eq!(
        at(&drained, [-4.0, -1.0, -3.0]),
        1.0,
        "a 1 m trough drains the wet side"
    );
}

#[test]
fn shore_swell_gpu_mesh_shore_and_wake_render() {
    let _guard = SERIAL_GPU.lock().unwrap_or_else(|e| e.into_inner());
    let device = shared_device();
    let scene = OverheadScene::new();
    let mut look = l_look();
    look.normal_strength = 0.0;
    let body = WaterBody::mesh(l_vertices(0.0), l_indices(), Mat4::IDENTITY, look).expect("L mesh");
    let field = std::sync::Arc::new(
        regia_terrain::water_body::ShoreField::bake(
            &regia_terrain::water_body::ShoreBakeDesc {
                level: 0.0,
                min: [-8.0, -8.0],
                max: [8.0, 8.0],
                cell: 0.5,
                period: 8.0,
            },
            |x, _| (x + 2.0) * 0.2,
        )
        .expect("bake shore"),
    );

    let mut bed_renderer = FrameRenderer::new();
    let bare = bed_renderer
        .render_offscreen(&device, &scene.frame())
        .expect("bed alone")
        .pixels;
    // Measure both arms so binding a field without clipping cannot pass.
    let water = WaterRenderer::new(&device);
    water.set_tier(WaterTier::High);
    water.set_clock(WaterClock::default());
    water.set_bodies(&[&body]);
    water.set_shores(&[Some(std::sync::Arc::clone(&field))]);
    let mut renderer = FrameRenderer::new();
    renderer.set_translucent_layers(vec![water.layer()]);
    let wet = renderer
        .render_offscreen(&device, &scene.frame())
        .expect("mesh shore frame")
        .pixels;
    assert_eq!(
        water.stats().shore_fields,
        1,
        "mesh body must bind its shore field on High tier"
    );
    let difference = |p| {
        let px = project_pixel(p);
        max_channel_diff(pixel_rgb(&bare, px), pixel_rgb(&wet, px))
    };
    assert!(difference([-4., 0., -3.]) >= 25, "west arm should be wet");
    assert!(difference([3., 0., -3.]) <= 2, "east arm should expose the bed");

    // At a fixed clock a single ring changes the wet normals. Its dry side stays clipped.
    use regia_terrain::water_body::{WakeField, WaterState, plugin::sync_water};
    let mut world = regia_ecs::prelude::World::new();
    let clock = WaterClock::default();
    let mut wakes = WakeField::default();
    wakes.inject([-4., -3.], [1., 0.], 2.0, 1., clock.tick);
    world.insert_resource(wakes);
    world.insert_resource(clock);
    world.insert_resource(regia_terrain::WaterSettings {
        tier: Some(WaterTier::High),
        debug: regia_terrain::water_body::WaterDebug::Normal,
        ..Default::default()
    });
    world.insert_resource(WaterState {
        renderer: water.clone(),
        tier: WaterTier::High,
    });
    world.spawn((body, regia_terrain::water_body::WaterShore { field, period: 8.0 }));
    let sync = world.register_system(sync_water);
    let mut render_wake = |enabled, renderer: &mut FrameRenderer| {
        world.resource_mut::<regia_terrain::WaterSettings>().wake = enabled;
        world.run_system(sync).expect("sync wake");
        renderer
            .render_offscreen(&device, &scene.frame())
            .expect("wake normal")
            .pixels
    };
    // Keep the water layer live, but give every comparison the bare bed's first-frame
    // lighting history. The fixed water clock does not reset screen-space lighting.
    let mut capture = |enabled| {
        renderer.camera_cut();
        render_wake(enabled, &mut renderer)
    };
    let calm = capture(false);
    let disturbed = capture(true);
    let px = project_pixel([-3.5, 0., -3.]);
    assert!(
        max_channel_diff(pixel_rgb(&calm, px), pixel_rgb(&disturbed, px)) > 2,
        "live wake should tilt the mesh shading"
    );
    let px = project_pixel([3., 0., -3.]);
    assert_eq!(pixel_rgb(&disturbed, px), pixel_rgb(&bare, px));
    assert_eq!(capture(false), calm);

    // Both renderers now have one frame since the last cut. Also test the warm path
    // with an uninterrupted second and third frame at matching temporal phases.
    for enabled in [false, true] {
        let bed = bed_renderer
            .render_offscreen(&device, &scene.frame())
            .expect("bed with history")
            .pixels;
        let live = render_wake(enabled, &mut renderer);
        let expected = pixel_rgb(&bed, px);
        eprintln!(
            "dry bed (wake {enabled}): first {:?}, current {expected:?}",
            pixel_rgb(&bare, px)
        );
        assert_eq!(pixel_rgb(&live, px), expected);
    }
}
