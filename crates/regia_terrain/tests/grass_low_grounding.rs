// SPDX-License-Identifier: MPL-2.0
//! The grass grounding of the low tier (ADR-16718), lavapipe: a [`GrassLayer`] bound to the shared
//! terrain draw under a whole `FrameRenderer` frame.
//!
//! - On the low tier the switch darkens the ground under the grass and the report says so; it
//!   brightens nothing, and a cleared field darkens nothing.
//! - Every other tier renders the same bytes with the switch on and off, and the low tier renders
//!   the same bytes before and after it was on.
//! - With contact shadows each pixel takes the darker of the two, not their product.
//! - The source every ungrounded terrain compiles holds none of it.

use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabScene, PostSettings, RenderDevice,
    SharedPassDraw,
};
use regia_terrain::{
    CdlodConfig, GrassLayer, GrassMask, GrassMaskInputs, GrassQuality, GrassRequest, GrassSet,
    TerrainGrassHandle, TerrainLayers, TerrainMap, TerrainSharedDraw,
};

const W: u32 = 160;
const H: u32 = 96;

fn layers() -> TerrainLayers {
    TerrainLayers::from_ron(
        r#"TerrainLayers(version: 1, wetness_default: 0.0, layers: [
            LayerDesc(name: "ground", albedo: (0.20, 0.16, 0.11), roughness: 0.92, tiling: 2.0,
                slope_min: 0.0, slope_max: 1.6, altitude_min: -1000.0, altitude_max: 5000.0,
                blend_sharpness: 0.15, triplanar: false),
        ])"#,
    )
    .unwrap_or_else(|err| panic!("layers: {err}"))
}

fn map() -> TerrainMap {
    let n = 129u32;
    let world = 256.0f32;
    let mut heights = Vec::with_capacity((n * n) as usize);
    for row in 0..n {
        for col in 0..n {
            let z = (row as f32 / (n - 1) as f32 - 0.5) * world;
            let x = (col as f32 / (n - 1) as f32 - 0.5) * world;
            heights.push(0.5 * (x * 0.021).sin() * (z * 0.017).cos());
        }
    }
    TerrainMap::from_heights(n, n, heights, world, 1.0, 0.0).unwrap_or_else(|err| panic!("map: {err}"))
}

/// What a frame switches.
#[derive(Clone, Copy, Default)]
struct Look {
    grounding: bool,
    contact: bool,
    ambient_lux: f32,
}

const OFF: Look = Look {
    grounding: false,
    contact: false,
    ambient_lux: 4_000.0,
};
const ON: Look = Look {
    grounding: true,
    ..OFF
};

struct Rig {
    device: RenderDevice,
    renderer: FrameRenderer,
    handle: TerrainGrassHandle,
    map: TerrainMap,
    post: PostSettings,
}

impl Rig {
    fn new(quality: GrassQuality) -> Self {
        let device = RenderDevice::headless().unwrap_or_else(|err| panic!("no GPU: {err}"));
        let map = map();
        let layers = layers();
        let mut draw = TerrainSharedDraw::new(&device, map.clone(), &layers, CdlodConfig::default(), 4)
            .unwrap_or_else(|err| panic!("terrain: {err}"));
        let set = GrassSet::summer();
        let mask = GrassMask::build(
            &set,
            &GrassMaskInputs {
                layers: Some(&layers),
                texel_m: 1.0,
                ..GrassMaskInputs::new(&map)
            },
        )
        .unwrap_or_else(|err| panic!("mask: {err}"));
        let layer = GrassLayer::new(&device.device, &device.queue, set, mask)
            .unwrap_or_else(|err| panic!("grass layer: {err}"));
        let handle = layer.handle();
        handle.set_request(GrassRequest {
            quality: Some(quality),
            sway_scale: 0.0,
            ..GrassRequest::default()
        });
        draw.set_grass(Some(layer));
        let mut renderer = FrameRenderer::new();
        renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
        let post = PostSettings {
            auto_exposure: false,
            exposure_ev: 14.0,
            bloom: false,
            taa: false,
            ..PostSettings::default()
        };
        let mut rig = Self {
            device,
            renderer,
            handle,
            map,
            post,
        };
        // Two warm-up frames: the field settles.
        rig.frame(OFF);
        rig.frame(OFF);
        rig
    }

    fn scene(&self, ambient_lux: f32) -> LabScene {
        let (x, z) = (12.0, 40.0);
        let ground = self.map.sample_bilinear(x, z);
        let target = self.map.sample_bilinear(x, z - 8.0);
        LabScene {
            width: W,
            height: H,
            // Standing height, looking down: ground shows between the blades.
            eye: [x, ground + 1.8, z],
            target: [x, target, z - 8.0],
            fov_y: 0.9,
            near: 0.05,
            far: 1000.0,
            depth_prepass: true,
            // The engine runs its contact shadows only under a sun that casts shadows.
            directional_shadows: true,
            ibl: false,
            exposure_ev: 14.0,
            ambient_lux,
            double_sided: false,
            post: Some(self.post.clone()),
            directional: DirectionalLightUniform::new([0.45, -0.7, 0.55], [1.0, 0.95, 0.85], 60_000.0),
            local_lights: Vec::new(),
            materials: Vec::new(),
            meshes: Vec::new(),
        }
    }

    fn quality(look: Look) -> FrameQuality {
        let mut quality = FrameQuality::LAB;
        quality.terrain_budget.grass_grounding = look.grounding;
        quality.contact_shadows = look.contact;
        quality
    }

    /// The frame's display bytes.
    fn frame(&mut self, look: Look) -> Vec<u8> {
        let lab = self.scene(look.ambient_lux);
        let mut scene = lab.as_frame_scene_with_quality(Self::quality(look));
        scene.post = Some(&self.post);
        self.renderer
            .render_offscreen(&self.device, &scene)
            .unwrap_or_else(|err| panic!("frame: {err}"))
            .pixels
    }

    /// The frame's linear HDR image, pre-exposure removed.
    fn hdr(&mut self, look: Look) -> Vec<[f32; 3]> {
        let lab = self.scene(look.ambient_lux);
        let mut scene = lab.as_frame_scene_with_quality(Self::quality(look));
        scene.post = Some(&self.post);
        self.renderer.request_hdr_capture();
        self.renderer
            .render_offscreen(&self.device, &scene)
            .unwrap_or_else(|err| panic!("frame: {err}"));
        self.renderer
            .take_hdr_capture(&self.device)
            .unwrap_or_else(|err| panic!("hdr readback: {err}"))
            .unwrap_or_else(|| panic!("the post stack ran, so the HDR copy exists"))
            .rgb
    }
}

/// Serialises device creation and teardown across this binary's test threads (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Slack of one half-float step for a value near `v`.
fn half_step(v: f32) -> f32 {
    v.abs() * 2.0e-3 + 1.0e-4
}

#[test]
fn the_low_tier_darkens_the_ground_under_its_grass() {
    let _gpu = serial();
    let mut rig = Rig::new(GrassQuality::Low);
    let off = rig.hdr(OFF);
    assert!(!rig.handle.report().grounding);
    let on = rig.hdr(ON);
    let report = rig.handle.report();
    assert!(report.drawing && report.grounding, "{report:?}");
    let (mut darker, mut ratio) = (0usize, 0.0f32);
    for (a, b) in on.iter().zip(&off) {
        assert!(
            a[1] <= b[1] + half_step(b[1]),
            "a pixel got brighter: {b:?} -> {a:?}"
        );
        if a[1] < 0.95 * b[1] {
            darker += 1;
            ratio += a[1] / b[1];
        }
    }
    eprintln!(
        "{darker} of {} pixels darker, to {:.3} on average",
        on.len(),
        ratio / darker.max(1) as f32
    );
    assert!(
        darker > on.len() / 20,
        "the ground under the grass did not darken: {darker} pixels"
    );
}

#[test]
fn off_keeps_the_low_tiers_bytes() {
    let _gpu = serial();
    let mut rig = Rig::new(GrassQuality::Low);
    let off = rig.frame(OFF);
    assert!(rig.frame(ON) != off, "the switch did nothing");
    assert!(rig.frame(OFF) == off, "off after on is not the off frame");
    assert!(!rig.handle.report().grounding);
    // The request overrides the profile both ways.
    let mut request = rig.handle.request();
    request.grounding = Some(false);
    rig.handle.set_request(request.clone());
    assert!(rig.frame(ON) == off, "the request's off lost to the profile");
    request.grounding = Some(true);
    rig.handle.set_request(request);
    assert!(rig.frame(OFF) != off, "the request's on lost to the profile");
    assert!(rig.handle.report().grounding);
}

#[test]
fn every_other_tier_keeps_its_bytes_with_the_switch_on() {
    let _gpu = serial();
    for quality in GrassQuality::ALL {
        if quality == GrassQuality::Low {
            continue;
        }
        let mut rig = Rig::new(quality);
        for contact in [false, true] {
            let off = rig.frame(Look { contact, ..OFF });
            let on = rig.frame(Look { contact, ..ON });
            assert!(
                on == off,
                "{quality:?} changed with the switch (contact {contact})"
            );
            assert!(!rig.handle.report().grounding, "{quality:?}");
        }
    }
}

#[test]
fn cleared_grass_grounds_nothing() {
    let _gpu = serial();
    let mut rig = Rig::new(GrassQuality::Low);
    // The ground is grounded first, so the clear has to reach a canopy that is already uploaded.
    let grown = rig.hdr(ON);
    rig.handle.scale_density(0.0, 0.0, 400.0, 0.0);
    let on = rig.hdr(ON);
    let off = rig.hdr(OFF);
    assert!(on != grown, "the clear did not reach the frame");
    for (a, b) in on.iter().zip(&off) {
        assert!(
            a.iter().zip(b).all(|(a, b)| (a - b).abs() <= half_step(*b)),
            "{b:?} -> {a:?}"
        );
    }
}

/// Under the sun alone a pixel is its unshadowed radiance times its visibility, so the frame with
/// both is the per-pixel minimum of the frames with each.
#[test]
fn with_contact_shadows_a_pixel_takes_the_darker_of_the_two() {
    let _gpu = serial();
    let mut rig = Rig::new(GrassQuality::Low);
    let sun = Look {
        ambient_lux: 0.0,
        ..OFF
    };
    let contact = rig.hdr(Look { contact: true, ..sun });
    let grounding = rig.hdr(Look {
        grounding: true,
        ..sun
    });
    let both = rig.hdr(Look {
        grounding: true,
        contact: true,
        ..sun
    });
    let open = rig.hdr(sun);
    let mut overlap = 0usize;
    for (i, pixel) in both.iter().enumerate() {
        let (c, g) = (contact[i][1], grounding[i][1]);
        let want = c.min(g);
        assert!(
            (pixel[1] - want).abs() <= 2.0 * half_step(want.max(open[i][1])),
            "pixel {i}: both {}, contact {c}, grounding {g}, open {}",
            pixel[1],
            open[i][1]
        );
        overlap += usize::from(c < 0.9 * open[i][1] && g < 0.9 * open[i][1]);
    }
    eprintln!("{overlap} pixels under both");
    assert!(overlap > 20, "the view holds {overlap} pixels where the two meet");
}

#[test]
fn an_ungrounded_terrain_compiles_none_of_it() {
    use regia_terrain::gpu::{shared_source, without_grass_ground};
    for hw_height in [false, true] {
        let full = shared_source(hw_height, true);
        assert!(full.contains("grass_ground_sun(in.world)"));
        let plain = without_grass_ground(&full);
        assert!(!plain.contains("grass_canopy") && !plain.contains("grass_ground"));
        assert!(!plain.contains("@grass-ground") && !plain.contains("contact_sun"));
        assert!(plain.contains("        sun_shadow *= textureLoad(engine_contact, texel, 0).r;"));
        assert_eq!(without_grass_ground(&plain), plain);
    }
}
