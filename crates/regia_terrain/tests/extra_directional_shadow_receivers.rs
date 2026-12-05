// SPDX-License-Identifier: MPL-2.0
//! The extra directional lights' shadows on the terrain's receivers (KI-RN-001, ADR-10214),
//! lavapipe: scatter impostors and the ground of a [`TerrainSharedDraw`] under a whole
//! `FrameRenderer` frame on the Desktop High tier (one shadowed extra light).
//!
//! The only light is one extra directional light (a dark sun, no ambient, no IBL). A large slab
//! floats 60 m over the impostor band, so the light's cascades shade the ground and the far rocks
//! under it. Each check renders the same rig twice at the same frame, the light casting and the
//! light not casting (the frame before ADR-10214), and compares the probe pixels.

use regia_core::glam::{Vec3, Vec4};
use regia_render::{
    DirectionalLightUniform, FrameMesh, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene,
    LabVertex, LightsViews, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, SharedPassDraw,
};
use std::sync::Arc;

use regia_terrain::{
    CdlodConfig, ImpostorLayer, ImpostorSettings, RockStyle, ScatterField, ScatterLibrary, ScatterSet,
    ScatterSource, ScatterView, TerrainLayers, TerrainMap, TerrainSharedDraw, procedural_rock,
};

const W: u32 = 320;
const H: u32 = 180;
const FOV: f32 = 0.9;
/// The extra light's travel direction: high, a little toward +x and +z.
const LIGHT: [f32; 3] = [0.25, -1.0, 0.15];
const LIGHT_LUX: f32 = 40_000.0;
/// The slab: height (world y) and its square in xz (centre, half size).
const SLAB_Y: f32 = 40.0;
const SLAB_CENTRE: [f32; 2] = [0.0, 200.0];
const SLAB_HALF: f32 = 160.0;

/// Serialises device creation and teardown across this binary's test threads (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> Option<RenderDevice> {
    match RenderDevice::headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skipping: no headless GPU (lavapipe?): {err}");
            None
        }
    }
}

const SET: &str = r#"
ScatterSet(
    version: 2,
    seed: 31,
    classes: [
        ScatterClass(
            name: "boulders",
            meshes: [
                ScatterMeshRef(mesh: "rock_a", weight: 1.0, min_scale: 2.0, max_scale: 5.0, scale_bias: 1.5),
                ScatterMeshRef(mesh: "rock_b", weight: 1.0, min_scale: 2.0, max_scale: 5.0, scale_bias: 1.5),
            ],
            cell_size: 10.0,
            density: 0.5,
            slope_max: 0.8,
            contact_ao: 0.0,
            cast_shadows: false,
            fade_start: 100.0,
            fade_end: 140.0,
        ),
    ],
)
"#;

fn layers() -> TerrainLayers {
    TerrainLayers::from_ron(
        r#"TerrainLayers(version: 1, wetness_default: 0.0, layers: [
            LayerDesc(name: "dust", albedo: (0.62, 0.50, 0.38), roughness: 0.92, tiling: 2.0,
                slope_min: 0.0, slope_max: 1.6, altitude_min: -1000.0, altitude_max: 5000.0,
                blend_sharpness: 0.15, triplanar: false),
        ])"#,
    )
    .unwrap_or_else(|err| panic!("layers: {err}"))
}

/// 1 km of ground rising away from the camera (toward −Z), so far rocks face it.
fn map() -> TerrainMap {
    let n = 257u32;
    let world = 1024.0f32;
    let mut heights = Vec::with_capacity((n * n) as usize);
    for row in 0..n {
        for col in 0..n {
            let z = (row as f32 / (n - 1) as f32 - 0.5) * world;
            let x = (col as f32 / (n - 1) as f32 - 0.5) * world;
            heights.push(-0.1 * z + 2.0 * (x * 0.02).sin() * (z * 0.017).cos());
        }
    }
    TerrainMap::from_heights(n, n, heights, world, 1.0, 0.0).unwrap_or_else(|err| panic!("map: {err}"))
}

/// The slab, facing down (both faces draw: `double_sided`).
fn slab() -> LabMesh {
    let [cx, cz] = SLAB_CENTRE;
    let h = SLAB_HALF;
    let corners = [
        ([cx - h, SLAB_Y, cz - h], [0.0, 0.0]),
        ([cx + h, SLAB_Y, cz - h], [1.0, 0.0]),
        ([cx + h, SLAB_Y, cz + h], [1.0, 1.0]),
        ([cx - h, SLAB_Y, cz + h], [0.0, 1.0]),
    ];
    LabMesh {
        vertices: corners
            .iter()
            .map(|&(position, uv)| LabVertex::from_pos_normal_uv(position, [0.0, -1.0, 0.0], uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
        ..LabMesh::unskinned()
    }
}

struct Rig {
    device: RenderDevice,
    renderer: FrameRenderer,
    field: ScatterField,
    layer: ImpostorLayer,
    map: TerrainMap,
    post: PostSettings,
}

impl Rig {
    fn new(device: RenderDevice, casts: bool) -> Self {
        let map = map();
        let layers = layers();
        let set = ScatterSet::from_ron(SET, Some(&layers)).unwrap_or_else(|err| panic!("scatter set: {err}"));
        let mut library = ScatterLibrary::new();
        let colour = [0.30, 0.24, 0.20];
        library.insert("rock_a".into(), procedural_rock(1, RockStyle::angular(colour)));
        library.insert("rock_b".into(), procedural_rock(2, RockStyle::rounded(colour)));
        let source = ScatterSource {
            map: Arc::new(map.clone()),
            holes: None,
            layers: Some(layers.clone()),
            density_maps: regia_terrain::DensityMaps::new(),
        };
        let mut field =
            ScatterField::new(&set, source, &library, 0xB7).unwrap_or_else(|err| panic!("field: {err}"));
        field.set_background_streaming(false);
        let settings = ImpostorSettings {
            grid: 8,
            cell: 32,
            ..ImpostorSettings::default()
        };
        field.set_impostors(Some(settings));
        let mut draw = TerrainSharedDraw::new(&device, map.clone(), &layers, CdlodConfig::default(), 5)
            .unwrap_or_else(|err| panic!("terrain: {err}"));
        let atlas = field.bake_impostors(Some(settings));
        let layer = ImpostorLayer::new(&device.device, &device.queue, &atlas);
        draw.set_impostors(Some(&layer));
        let mut renderer = FrameRenderer::new();
        renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
        let mut extra_shadows = [false; regia_render::MAX_EXTRA_DIRECTIONAL];
        extra_shadows[0] = casts;
        renderer.set_lights_views(&LightsViews {
            extra_directional: vec![DirectionalLightUniform::new(LIGHT, [1.0; 3], LIGHT_LUX)],
            extra_shadows,
            ..LightsViews::default()
        });
        let post = PostSettings {
            auto_exposure: false,
            exposure_ev: 13.0,
            bloom: false,
            taa: false,
            ..PostSettings::default()
        };
        Self {
            device,
            renderer,
            field,
            layer,
            map,
            post,
        }
    }

    fn camera(&self) -> ([f32; 3], [f32; 3]) {
        let (z, tz) = (420.0, -200.0);
        let ground = self.map.sample_bilinear(0.0, z);
        let target_ground = self.map.sample_bilinear(0.0, tz);
        ([0.0, ground + 14.0, z], [0.0, target_ground, tz])
    }

    fn frame(&mut self, scatter: bool) -> Vec<u8> {
        let (eye, target) = self.camera();
        self.field.set_enabled(scatter);
        self.field.update(eye);
        self.layer.update(&self.device.queue, &self.field);
        let lab = LabScene {
            width: W,
            height: H,
            eye,
            target,
            fov_y: FOV,
            near: 0.1,
            far: 3000.0,
            depth_prepass: true,
            directional_shadows: false,
            ibl: false,
            exposure_ev: 13.0,
            ambient_lux: 0.0,
            double_sided: true,
            post: Some(self.post.clone()),
            directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
            local_lights: Vec::new(),
            materials: vec![LabMaterial {
                base_color: [0.5, 0.5, 0.5, 1.0],
                roughness: 1.0,
                metallic: 0.0,
                ..LabMaterial::default()
            }],
            meshes: vec![slab()],
        };
        let mut quality =
            FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
        quality.taau = false;
        quality.render_scale_permille = 1000;
        assert_eq!(
            quality.extra_directional_shadows, 1,
            "Desktop High shadows one extra light"
        );
        let mut scene = lab.as_frame_scene_with_quality(quality);
        scene.post = Some(&self.post);
        let view = ScatterView::look_at(eye, target, FOV, W as f32 / H as f32, 0.1, 3000.0);
        let mut meshes: Vec<FrameMesh<'_>> = Vec::new();
        self.field.collect(&view, &mut meshes);
        scene.meshes.extend(meshes);
        self.renderer
            .render_offscreen(&self.device, &scene)
            .unwrap_or_else(|err| panic!("frame: {err}"))
            .pixels
    }

    fn pixel(&self, p: [f32; 3]) -> Option<(u32, u32)> {
        let (eye, target) = self.camera();
        let view = regia_core::glam::camera::rh::view::look_at_mat4(
            Vec3::from_array(eye),
            Vec3::from_array(target),
            Vec3::Y,
        );
        let proj =
            regia_core::glam::camera::rh::proj::directx::perspective(FOV, W as f32 / H as f32, 0.1, 3000.0);
        let c = proj * view * Vec4::new(p[0], p[1], p[2], 1.0);
        if c.w <= 0.0 {
            return None;
        }
        let (x, y) = (c.x / c.w, c.y / c.w);
        if x.abs() > 0.95 || y.abs() > 0.95 {
            return None;
        }
        Some((
            ((x * 0.5 + 0.5) * W as f32) as u32,
            ((0.5 - y * 0.5) * H as f32) as u32,
        ))
    }

    /// Whether the ground point under `p` lies in the slab's shadow along the light, with a margin.
    fn under_slab(&self, p: [f32; 3]) -> bool {
        let up = (SLAB_Y - p[1]) / -LIGHT[1];
        let x = p[0] - LIGHT[0] * up;
        let z = p[2] - LIGHT[2] * up;
        let margin = 20.0;
        (x - SLAB_CENTRE[0]).abs() < SLAB_HALF - margin && (z - SLAB_CENTRE[1]).abs() < SLAB_HALF - margin
    }

    /// Screen pixels of the resident rock centres between `min_d` and `max_d` from the eye that lie
    /// in the slab's shadow.
    fn shaded_rocks(&self, min_d: f32, max_d: f32) -> Vec<(u32, u32)> {
        let (eye, _) = self.camera();
        self.field
            .instance_spheres()
            .into_iter()
            .filter_map(|(centre, _)| {
                let d = Vec3::from_array(centre).distance(Vec3::from_array(eye));
                if d < min_d || d > max_d || !self.under_slab(centre) {
                    return None;
                }
                self.pixel(centre)
            })
            .collect()
    }
}

fn luma(p: &[u8], x: u32, y: u32) -> f32 {
    let i = ((y * W + x) * 4) as usize;
    0.2126 * f32::from(p[i]) + 0.7152 * f32::from(p[i + 1]) + 0.0722 * f32::from(p[i + 2])
}

fn differs(a: &[u8], b: &[u8], x: u32, y: u32) -> bool {
    let i = ((y * W + x) * 4) as usize;
    let d: i32 = (0..3)
        .map(|k| (i32::from(a[i + k]) - i32::from(b[i + k])).abs())
        .sum();
    d > 18
}

#[test]
fn impostors_and_ground_receive_the_extra_light_shadow() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let mut open = Rig::new(device, false);
    let open_bare = open.frame(false);
    let open_rocks = open.frame(true);
    let Some(device) = self::device() else { return };
    let mut cast = Rig::new(device, true);
    let cast_bare = cast.frame(false);
    let cast_rocks = cast.frame(true);

    // Ground: points on the terrain in the slab's shadow, inside the light's far cascade (before
    // its fade from 180 m), seen without rocks.
    let (eye, _) = open.camera();
    let mut ground = Vec::new();
    for zi in 0..12 {
        for xi in -6..=6 {
            let (x, z) = (xi as f32 * 10.0, 230.0 + zi as f32 * 5.0);
            let p = [x, open.map.sample_bilinear(x, z), z];
            let d = Vec3::from_array(p).distance(Vec3::from_array(eye));
            if d < 175.0
                && open.under_slab(p)
                && let Some(px) = open.pixel(p)
            {
                ground.push(px);
            }
        }
    }
    assert!(ground.len() >= 20, "only {} ground probes", ground.len());
    let mean = |img: &[u8], pts: &[(u32, u32)]| {
        pts.iter().map(|&(x, y)| luma(img, x, y)).sum::<f32>() / pts.len().max(1) as f32
    };
    let (g_open, g_cast) = (mean(&open_bare, &ground), mean(&cast_bare, &ground));
    eprintln!(
        "ground under the slab: unshadowed {g_open:.1}, shadowed {g_cast:.1} ({} probes)",
        ground.len()
    );
    assert!(g_open > 20.0, "the extra light lights the ground: {g_open:.1}");
    assert!(
        g_cast < 0.3 * g_open,
        "the ground under the slab is in the extra light's shadow: {g_cast:.1} vs {g_open:.1}"
    );

    // Impostors: rock centres past the fade end (impostors only) and before the cascade's fade,
    // under the slab, whose pixel a rock covers in the unshadowed frame: changed by the rocks and
    // darker than the bare ground there (rock albedo 0.30 against the ground's 0.62). A far rock is
    // a few pixels, so its centre pixel can show the ground behind it instead: past 200 m that
    // ground is beyond the light's last cascade, lit in both frames, and is no impostor probe.
    let rocks: Vec<(u32, u32)> = open
        .shaded_rocks(145.0, 175.0)
        .into_iter()
        .filter(|&(x, y)| {
            differs(&open_rocks, &open_bare, x, y) && luma(&open_rocks, x, y) < 0.8 * luma(&open_bare, x, y)
        })
        .collect();
    assert!(
        rocks.len() >= 10,
        "only {} impostor probes under the slab",
        rocks.len()
    );
    if let Some(dir) = regia_core::brand::env_var_os("REGIA_WRITE_EVIDENCE") {
        let dir = std::path::Path::new(&dir).join("extra_directional_shadow_receivers");
        let _ = std::fs::create_dir_all(&dir);
        for (name, img) in [
            ("open_rocks.png", &open_rocks),
            ("cast_rocks.png", &cast_rocks),
            ("open_bare.png", &open_bare),
        ] {
            let mut marked = img.clone();
            for &(x, y) in &rocks {
                let i = ((y * W + x) * 4) as usize;
                marked[i..i + 4].copy_from_slice(&[255, 0, 255, 255]);
            }
            if let Ok(file) = std::fs::File::create(dir.join(name)) {
                let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), W, H);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                if let Ok(mut writer) = encoder.write_header() {
                    let _ = writer.write_image_data(&marked);
                }
            }
        }
    }
    let (r_open, r_cast) = (mean(&open_rocks, &rocks), mean(&cast_rocks, &rocks));
    eprintln!(
        "impostors under the slab: unshadowed {r_open:.1}, shadowed {r_cast:.1} ({} probes)",
        rocks.len()
    );
    assert!(r_open > 15.0, "the extra light lights the impostors: {r_open:.1}");
    assert!(
        r_cast < 0.3 * r_open,
        "the impostors under the slab are in the extra light's shadow: {r_cast:.1} vs {r_open:.1}"
    );
}
