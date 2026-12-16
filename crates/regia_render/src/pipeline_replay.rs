// SPDX-License-Identifier: MPL-2.0
//! Pipeline manifest replay (ADR-14836): a recording session also notes each distinct frame
//! configuration the renderer draws (a [`crate::pipeline_manifest::kinds::FRAME`] entry, no
//! creations of its own), and a later launch draws those frames again before its window opens,
//! on the warm workers, so its first frame finds every pipeline built.
//!
//! A frame recipe holds what selects pipelines: the target format, the frame's flags, the
//! directional and local lights, the quality, post and fog settings, and one shape per distinct
//! mesh material (alpha mode, unlit, double-sided, transmission, skinning, second UV set,
//! shadow casting, LOD dither). Replay draws unit quads with those shapes. Quality, post and fog
//! are not serializable types; the recipe keeps their `Debug` text, and replay draws a recipe
//! only when one of its [`ReplaySettings`] candidates prints the same text. A recipe replay cannot
//! rebuild (other settings, an unreadable entry, a manifest from another device, driver or
//! engine build) is skipped and counted, never an error.

use std::collections::BTreeMap;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::pipeline_manifest::{ManifestKey, PipelineManifest, kinds};
use crate::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabLocalLight,
    LabMaterial, LabPointLight, LabSpotLight, LabVertex, PostSettings, RenderDevice, RenderProfile,
    RenderProfilePreset,
};

/// Largest side a replayed frame draws at: a recipe of a larger window replays at this size
/// (pipelines do not depend on the size; the targets of the real size are the frame's own).
const MAX_REPLAY_SIDE: u32 = 4096;

/// At most this many quads per mesh shape: batch sizes past a few draws select no other pipeline.
const MAX_SHAPE_DRAWS: u32 = 4;

/// Mesh keys of replayed quads (outside [`crate::EPHEMERAL_KEY`] and [`crate::SHADOW_LOD_MESH_TAG`]).
const REPLAY_KEY_BASE: u64 = 0x7E91_0000_0000_0000;

/// Reason codes of a skipped manifest entry ([`ReplaySkip::code`]).
pub mod skip_codes {
    /// The manifest belongs to another device, driver, wgpu version or engine build.
    pub const OTHER_DEVICE: &str = "other_device";
    /// The recipe text does not parse (another engine version wrote it).
    pub const UNREADABLE: &str = "unreadable";
    /// No [`super::ReplaySettings`] candidate matches the recipe's quality, post or fog.
    pub const SETTINGS: &str = "settings";
    /// The replayed frame failed to render.
    pub const RENDER_FAILED: &str = "render_failed";
}

/// One mesh shape of a recipe: the material and draw fields that select pipelines.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct MeshShape {
    alpha_mode: u32,
    alpha_cutoff: f32,
    unlit: bool,
    double_sided: bool,
    transmission: f32,
    sky_layer: bool,
    fog: bool,
    skinned: bool,
    uv1: bool,
    /// 0 every shadow view, 1 none, 2 local caster.
    shadow: u8,
    lod_dither: f32,
    is_static: bool,
    receiver_layer: u32,
    /// Draws of this shape in the recorded frame.
    count: u32,
}

/// A local light of a recipe, every field kept.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum LightShape {
    Point {
        position: [f32; 3],
        color: [f32; 3],
        intensity: f32,
        radius: f32,
        cast_shadows: bool,
        source_radius: Option<f32>,
    },
    Spot {
        position: [f32; 3],
        direction: [f32; 3],
        color: [f32; 3],
        intensity: f32,
        range: f32,
        inner_angle: f32,
        outer_angle: f32,
        cast_shadows: bool,
        source_radius: Option<f32>,
    },
}

/// One frame configuration a recording renderer drew.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct FrameRecipe {
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
    fov_y: f32,
    near: f32,
    far: f32,
    depth_prepass: bool,
    directional_shadows: bool,
    ibl: bool,
    exposure_ev: f32,
    ambient_lux: f32,
    double_sided: bool,
    /// The deterministic-capture paths were on (an offscreen capture, not a window frame).
    capture: bool,
    directional: ([f32; 3], u32, [f32; 3], f32),
    quality: String,
    post: Option<String>,
    fog: String,
    lights: Vec<LightShape>,
    meshes: Vec<MeshShape>,
    /// Meshes drawn with a material graph: replay does not rebuild them (the level's graph
    /// warm does).
    graph_meshes: u32,
}

impl FrameRecipe {
    fn of(scene: &FrameScene<'_>, format: wgpu::TextureFormat, capture: bool) -> Self {
        let mut meshes: Vec<MeshShape> = Vec::new();
        let mut graph_meshes = 0u32;
        for mesh in &scene.meshes {
            if mesh.material.surface_graph.is_some() {
                graph_meshes = graph_meshes.saturating_add(1);
                continue;
            }
            let shape = MeshShape::of(mesh);
            match meshes.iter_mut().find(|known| known.same_draw(&shape)) {
                Some(known) => known.count = known.count.saturating_add(1),
                None => meshes.push(shape),
            }
        }
        let d = scene.directional;
        Self {
            format,
            width: scene.width,
            height: scene.height,
            fov_y: scene.fov_y,
            near: scene.near,
            far: scene.far,
            depth_prepass: scene.depth_prepass,
            directional_shadows: scene.directional_shadows,
            ibl: scene.ibl,
            exposure_ev: scene.exposure_ev,
            ambient_lux: scene.ambient_lux,
            double_sided: scene.double_sided,
            capture,
            directional: (d.direction, d._pad_dir, d.color, d.illuminance),
            quality: format!("{:?}", scene.quality),
            post: scene.post.map(|post| format!("{post:?}")),
            fog: format!("{:?}", scene.fog),
            lights: scene.local_lights.iter().map(LightShape::of).collect(),
            meshes,
            graph_meshes,
        }
    }

    /// The recipe's manifest entry key (RON text).
    fn key(&self) -> String {
        ron::to_string(self).unwrap_or_default()
    }
}

impl MeshShape {
    fn of(mesh: &FrameMesh<'_>) -> Self {
        let m = mesh.material;
        Self {
            alpha_mode: m.alpha_mode,
            alpha_cutoff: m.alpha_cutoff,
            unlit: m.unlit,
            double_sided: m.double_sided,
            transmission: m.transmission,
            sky_layer: m.sky_layer,
            fog: m.fog,
            skinned: !mesh.joints.is_empty(),
            uv1: !mesh.uv1.is_empty(),
            shadow: match mesh.shadow {
                crate::ShadowCast::All => 0,
                crate::ShadowCast::Off => 1,
                crate::ShadowCast::Local { .. } => 2,
            },
            lod_dither: mesh.lod_dither,
            is_static: mesh.is_static,
            receiver_layer: mesh.receiver_layer,
            count: 1,
        }
    }

    /// Same shape, whatever the draw count.
    fn same_draw(&self, other: &Self) -> bool {
        Self {
            count: 0,
            ..self.clone()
        } == Self {
            count: 0,
            ..other.clone()
        }
    }

    fn material(&self) -> LabMaterial {
        LabMaterial {
            alpha_mode: self.alpha_mode,
            alpha_cutoff: self.alpha_cutoff,
            unlit: self.unlit,
            double_sided: self.double_sided,
            transmission: self.transmission,
            sky_layer: self.sky_layer,
            fog: self.fog,
            ..LabMaterial::default()
        }
    }

    fn shadow_cast(&self) -> crate::ShadowCast {
        match self.shadow {
            1 => crate::ShadowCast::Off,
            2 => crate::ShadowCast::Local {
                reach: 1.0,
                max_cascades: 1,
                shadow_scale: 1.0,
                shadow_lift: 0.0,
                anchor: None,
                lod_switch_keeps_pages: false,
            },
            _ => crate::ShadowCast::All,
        }
    }
}

impl LightShape {
    fn of(light: &LabLocalLight) -> Self {
        match *light {
            LabLocalLight::Point(p) => Self::Point {
                position: p.position,
                color: p.color,
                intensity: p.intensity,
                radius: p.radius,
                cast_shadows: p.cast_shadows,
                source_radius: p.source_radius,
            },
            LabLocalLight::Spot(s) => Self::Spot {
                position: s.position,
                direction: s.direction,
                color: s.color,
                intensity: s.intensity,
                range: s.range,
                inner_angle: s.inner_angle,
                outer_angle: s.outer_angle,
                cast_shadows: s.cast_shadows,
                source_radius: s.source_radius,
            },
        }
    }

    fn light(&self) -> LabLocalLight {
        match *self {
            Self::Point {
                position,
                color,
                intensity,
                radius,
                cast_shadows,
                source_radius,
            } => LabLocalLight::Point(LabPointLight {
                position,
                color,
                intensity,
                radius,
                cast_shadows,
                source_radius,
            }),
            Self::Spot {
                position,
                direction,
                color,
                intensity,
                range,
                inner_angle,
                outer_angle,
                cast_shadows,
                source_radius,
            } => LabLocalLight::Spot(LabSpotLight {
                position,
                direction,
                color,
                intensity,
                range,
                inner_angle,
                outer_angle,
                cast_shadows,
                source_radius,
            }),
        }
    }
}

/// Notes the frame `renderer` is opening into a recording session's manifest (one
/// [`kinds::FRAME`] entry per distinct recipe). One relaxed load while no session records.
pub(crate) fn note_frame_recipe(
    renderer: &FrameRenderer,
    scene: &FrameScene<'_>,
    format: wgpu::TextureFormat,
) {
    if !crate::pipeline_manifest::recording() {
        return;
    }
    let recipe = FrameRecipe::of(scene, format, renderer.capture_paths_on());
    crate::pipeline_manifest::note_recipe(recipe.key());
}

/// The quality, post and fog settings replay may draw a recipe with: a recipe is drawn when one
/// candidate of each prints the recipe's text. [`Self::default`] holds every preset's quality,
/// the lab quality, the default and deterministic post stacks and the default fog;
/// [`Self::for_render_settings`] adds a game's own.
#[derive(Clone, Debug)]
pub struct ReplaySettings {
    /// Frame quality candidates.
    pub qualities: Vec<FrameQuality>,
    /// Post stack candidates (a recipe without a post stack needs none).
    pub posts: Vec<PostSettings>,
    /// Fog candidates.
    pub fogs: Vec<FogSettings>,
}

impl Default for ReplaySettings {
    fn default() -> Self {
        let mut qualities: Vec<FrameQuality> = RenderProfilePreset::WITH_OFFLINE
            .iter()
            .map(|preset| FrameQuality::from_profile(&RenderProfile::from_preset(*preset)))
            .collect();
        qualities.push(FrameQuality::LAB);
        Self {
            qualities,
            posts: vec![PostSettings::default(), PostSettings::golden_deterministic()],
            fogs: vec![FogSettings::default()],
        }
    }
}

impl ReplaySettings {
    /// [`Self::default`] with the frame quality, resolved post stack and fog of `settings` first
    /// (what the runtime draws its window frames with).
    #[must_use]
    pub fn for_render_settings(settings: &crate::RenderSettings) -> Self {
        let mut out = Self::default();
        out.qualities.insert(0, settings.quality());
        out.posts.insert(0, settings.resolve_post());
        out.fogs.insert(0, settings.fog);
        out
    }

    /// Adds a frame quality candidate.
    #[must_use]
    pub fn with_quality(mut self, quality: FrameQuality) -> Self {
        self.qualities.push(quality);
        self
    }

    /// Adds a post stack candidate.
    #[must_use]
    pub fn with_post(mut self, post: PostSettings) -> Self {
        self.posts.push(post);
        self
    }

    /// Adds a fog candidate.
    #[must_use]
    pub fn with_fog(mut self, fog: FogSettings) -> Self {
        self.fogs.push(fog);
        self
    }

    fn quality(&self, text: &str) -> Option<FrameQuality> {
        self.qualities.iter().find(|q| format!("{q:?}") == text).copied()
    }

    fn post(&self, text: &str) -> Option<PostSettings> {
        self.posts.iter().find(|p| format!("{p:?}") == text).cloned()
    }

    fn fog(&self, text: &str) -> Option<FogSettings> {
        self.fogs.iter().find(|f| format!("{f:?}") == text).copied()
    }
}

/// A manifest entry replay did not draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplaySkip {
    /// Index of the entry in the manifest.
    pub entry: usize,
    /// Why ([`skip_codes`]).
    pub code: &'static str,
    /// Detail for logs (the mismatched key field, the parse or render error).
    pub detail: String,
}

/// What [`replay_pipeline_manifest`] did. It owns the renderer that drew the manifest's first
/// recipe: hand it to the window's renderer ([`Self::take_renderer`] with
/// [`FrameRenderer::adopt_warm_pipelines`], or [`Self::hand_to`] a warm queue the runtime
/// adopts from) so its pipelines are not built again.
pub struct PipelineReplay {
    /// Entries in the manifest.
    pub entries: usize,
    /// Frame recipe entries among them.
    pub recipes: usize,
    /// Recipes drawn.
    pub replayed: usize,
    /// Entries skipped: every recipe not drawn, or every entry of a manifest of another device.
    pub skipped: Vec<ReplaySkip>,
    /// Pipelines the replay created ([`crate::pipeline_cache::pipelines_created`] delta of
    /// its jobs).
    pub pipelines_created: u64,
    /// Milliseconds the replay took.
    pub ms: f64,
    renderer: Option<FrameRenderer>,
    device_id: u64,
}

impl std::fmt::Debug for PipelineReplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipelineReplay")
            .field("entries", &self.entries)
            .field("recipes", &self.recipes)
            .field("replayed", &self.replayed)
            .field("skipped", &self.skipped)
            .field("pipelines_created", &self.pipelines_created)
            .field("ms", &self.ms)
            .field("renderer", &self.renderer.is_some())
            .finish()
    }
}

impl PipelineReplay {
    /// Skipped entries counted by reason code.
    #[must_use]
    pub fn skipped_by_code(&self) -> BTreeMap<&'static str, usize> {
        let mut out = BTreeMap::new();
        for skip in &self.skipped {
            *out.entry(skip.code).or_insert(0) += 1;
        }
        out
    }

    /// The renderer that drew the first replayed recipe (`None` when none was drawn or it was
    /// taken). Its pipelines belong to the replay's device.
    pub fn take_renderer(&mut self) -> Option<FrameRenderer> {
        self.renderer.take()
    }

    /// Queues the replay's renderer on `queue` for the window's renderer to adopt before its first
    /// frame ([`crate::PipelineWarmQueue::push_replayed_renderer`]); dropped there when the window
    /// draws on another device. Returns whether one was queued: `false` without a renderer, or
    /// once the queue shut down.
    pub fn hand_to(&mut self, queue: &crate::PipelineWarmQueue) -> bool {
        self.renderer
            .take()
            .is_some_and(|renderer| queue.push_replayed_renderer(renderer, self.device_id))
    }
}

/// [`replay_pipeline_manifest_with`] with [`ReplaySettings::default`].
#[must_use]
pub fn replay_pipeline_manifest(device: &RenderDevice, manifest: &PipelineManifest) -> PipelineReplay {
    replay_pipeline_manifest_with(device, manifest, &ReplaySettings::default())
}

/// Draws every frame recipe of `manifest` on `device` (offscreen, twice each so the passes that
/// need a temporal history are built too), split across the warm helper threads
/// ([`crate::pipeline_warm::join_all`]), so the pipelines a recorded run created on its first
/// frames are built before the window opens. Blocks until done; call it on a thread of its own
/// to overlap other loading. Entries replay cannot draw are skipped and counted
/// ([`PipelineReplay::skipped`]); a manifest of another device, driver, wgpu version or engine
/// build skips every entry. Pipeline entries without a recipe are not built here: drawing the
/// recipes builds them, and the persistent pipeline cache serves what the driver compiled before.
#[must_use]
pub fn replay_pipeline_manifest_with(
    device: &RenderDevice,
    manifest: &PipelineManifest,
    settings: &ReplaySettings,
) -> PipelineReplay {
    let _span = tracing::info_span!("pipeline_manifest_replay").entered();
    let started = Instant::now();
    let mut report = PipelineReplay {
        entries: manifest.entries.len(),
        recipes: manifest.entries.iter().filter(|e| e.kind == kinds::FRAME).count(),
        replayed: 0,
        skipped: Vec::new(),
        pipelines_created: 0,
        ms: 0.0,
        renderer: None,
        device_id: device.device_id(),
    };
    let current = ManifestKey::for_adapter(&device.adapter.get_info());
    if let Some(reject) = manifest.key.mismatch(&current) {
        report.skipped = (0..manifest.entries.len())
            .map(|entry| ReplaySkip {
                entry,
                code: skip_codes::OTHER_DEVICE,
                detail: reject.to_string(),
            })
            .collect();
        report.ms = started.elapsed().as_secs_f64() * 1e3;
        return report;
    }
    let mut jobs: Vec<(usize, ReadyRecipe)> = Vec::new();
    for (index, entry) in manifest.entries.iter().enumerate() {
        if entry.kind != kinds::FRAME {
            continue;
        }
        match ReadyRecipe::new(&entry.key, settings) {
            Ok(ready) => jobs.push((index, ready)),
            Err((code, detail)) => report.skipped.push(ReplaySkip {
                entry: index,
                code,
                detail,
            }),
        }
    }
    if jobs.is_empty() {
        report.ms = started.elapsed().as_secs_f64() * 1e3;
        return report;
    }
    // Every recipe on a renderer of its own: the first one's renderer is handed to the window;
    // the others' per-renderer pipelines move into it where it has none, and their device-level
    // pipelines are the device's.
    let before = crate::pipeline_cache::pipelines_created_on_this_thread();
    let results = crate::pipeline_warm::join_all(
        jobs.into_iter()
            .map(|(index, ready)| {
                move || {
                    let mut renderer = FrameRenderer::new();
                    let drawn = ready.draw(device, &mut renderer);
                    (index, renderer, drawn)
                }
            })
            .collect(),
    );
    report.pipelines_created =
        crate::pipeline_cache::pipelines_created_on_this_thread().saturating_sub(before);
    for (index, mut renderer, drawn) in results {
        match drawn {
            Ok(()) => {
                report.replayed += 1;
                match report.renderer.as_mut() {
                    None => report.renderer = Some(renderer),
                    Some(first) => {
                        first.adopt_warm_pipelines(&mut renderer);
                    }
                }
            }
            Err(err) => report.skipped.push(ReplaySkip {
                entry: index,
                code: skip_codes::RENDER_FAILED,
                detail: err.to_string(),
            }),
        }
    }
    report.skipped.sort_by_key(|skip| skip.entry);
    report.ms = started.elapsed().as_secs_f64() * 1e3;
    tracing::info!(
        target: "regia_render",
        "pipeline manifest replay: {} of {} frame recipes drawn, {} entries skipped, {} pipelines in {:.1} ms",
        report.replayed,
        report.recipes,
        report.skipped.len(),
        report.pipelines_created,
        report.ms
    );
    report
}

/// A recipe with its settings found, ready to draw.
struct ReadyRecipe {
    recipe: FrameRecipe,
    quality: FrameQuality,
    post: Option<PostSettings>,
    fog: FogSettings,
}

impl ReadyRecipe {
    fn new(key: &str, settings: &ReplaySettings) -> Result<Self, (&'static str, String)> {
        let recipe: FrameRecipe =
            ron::from_str(key).map_err(|err| (skip_codes::UNREADABLE, err.to_string()))?;
        let quality = settings
            .quality(&recipe.quality)
            .ok_or((skip_codes::SETTINGS, "frame quality".to_string()))?;
        let post = match recipe.post.as_deref() {
            None => None,
            Some(text) => Some(
                settings
                    .post(text)
                    .ok_or((skip_codes::SETTINGS, "post stack".to_string()))?,
            ),
        };
        let fog = settings
            .fog(&recipe.fog)
            .ok_or((skip_codes::SETTINGS, "fog".to_string()))?;
        Ok(Self {
            recipe,
            quality,
            post,
            fog,
        })
    }

    /// Draws the recipe twice on `renderer`, then cuts the camera so the window's first frame
    /// starts without the replay's history.
    fn draw(&self, device: &RenderDevice, renderer: &mut FrameRenderer) -> Result<(), crate::RenderError> {
        // Deferred variants build inline: the frame the replay stands in for must find them.
        let _blocking = crate::pipeline_warm::blocking_scope();
        let r = &self.recipe;
        let vertices = quad();
        let indices = [0u32, 1, 2, 0, 2, 3];
        let uv1 = [[0.0f32, 0.0]; 4];
        let joints = [crate::JointMatrix::identity()];
        let materials: Vec<LabMaterial> = r.meshes.iter().map(MeshShape::material).collect();
        let mut meshes = Vec::new();
        for (shape_index, (shape, material)) in r.meshes.iter().zip(&materials).enumerate() {
            for draw in 0..shape.count.clamp(1, MAX_SHAPE_DRAWS) {
                let key = REPLAY_KEY_BASE | ((shape_index as u64) << 8) | u64::from(draw);
                let x = draw as f32 * 0.25 - 0.4;
                let mut model = regia_core::glam::Mat4::IDENTITY.to_cols_array_2d();
                model[3][0] = x;
                meshes.push(FrameMesh {
                    mesh_key: key,
                    material_key: key,
                    object_key: key,
                    vertices: &vertices,
                    indices: &indices,
                    material,
                    model,
                    joints: if shape.skinned { &joints } else { &[] },
                    receiver_layer: shape.receiver_layer,
                    shadow: shape.shadow_cast(),
                    uv1: if shape.uv1 { &uv1 } else { &[] },
                    lod_dither: shape.lod_dither,
                    is_static: shape.is_static,
                });
            }
        }
        let lights: Vec<LabLocalLight> = r.lights.iter().map(LightShape::light).collect();
        let (direction, disc, color, illuminance) = r.directional;
        let mut directional = DirectionalLightUniform::new(direction, color, illuminance);
        directional._pad_dir = disc;
        let scene = FrameScene {
            width: r.width.clamp(1, MAX_REPLAY_SIDE),
            height: r.height.clamp(1, MAX_REPLAY_SIDE),
            eye: [0.0, 0.0, 3.0],
            target: [0.0, 0.0, 0.0],
            fov_y: r.fov_y,
            near: r.near,
            far: r.far,
            depth_prepass: r.depth_prepass,
            directional_shadows: r.directional_shadows,
            ibl: r.ibl,
            exposure_ev: r.exposure_ev,
            ambient_lux: r.ambient_lux,
            double_sided: r.double_sided,
            post: self.post.as_ref(),
            fog: self.fog,
            directional,
            local_lights: &lights,
            quality: self.quality,
            meshes,
        };
        let target = crate::pipeline_warm::ReplayTarget::new(device, r.format, (scene.width, scene.height));
        renderer.with_capture_paths(r.capture, |renderer| {
            for _ in 0..2 {
                renderer.render_into(device, &scene, target.frame_target())?;
            }
            Ok::<(), crate::RenderError>(())
        })?;
        renderer.camera_cut();
        device.wait_idle()
    }
}

/// A unit quad facing +Z.
fn quad() -> [LabVertex; 4] {
    let n = [0.0, 0.0, 1.0];
    [
        LabVertex::from_pos_normal_uv([-0.5, -0.5, 0.0], n, [0.0, 1.0]),
        LabVertex::from_pos_normal_uv([0.5, -0.5, 0.0], n, [1.0, 1.0]),
        LabVertex::from_pos_normal_uv([0.5, 0.5, 0.0], n, [1.0, 0.0]),
        LabVertex::from_pos_normal_uv([-0.5, 0.5, 0.0], n, [0.0, 0.0]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe() -> FrameRecipe {
        FrameRecipe {
            format: wgpu::TextureFormat::Bgra8UnormSrgb,
            width: 1280,
            height: 720,
            fov_y: 1.0,
            near: 0.1,
            far: 100.0,
            depth_prepass: true,
            directional_shadows: true,
            ibl: false,
            exposure_ev: 12.0,
            ambient_lux: 0.0,
            double_sided: false,
            capture: false,
            directional: ([0.0, -1.0, 0.0], 0, [1.0, 1.0, 1.0], 20_000.0),
            quality: format!("{:?}", FrameQuality::LAB),
            post: Some(format!("{:?}", PostSettings::default())),
            fog: format!("{:?}", FogSettings::default()),
            lights: vec![LightShape::Point {
                position: [0.0, 1.0, 0.0],
                color: [1.0, 1.0, 1.0],
                intensity: 800.0,
                radius: 5.0,
                cast_shadows: true,
                source_radius: None,
            }],
            meshes: vec![MeshShape {
                alpha_mode: crate::ALPHA_MASK,
                alpha_cutoff: 0.5,
                unlit: false,
                double_sided: true,
                transmission: 0.0,
                sky_layer: false,
                fog: true,
                skinned: true,
                uv1: false,
                shadow: 2,
                lod_dither: 0.0,
                is_static: false,
                receiver_layer: 0,
                count: 3,
            }],
            graph_meshes: 1,
        }
    }

    #[test]
    fn a_recipe_round_trips_through_its_entry_key() {
        let recipe = recipe();
        let back: FrameRecipe = ron::from_str(&recipe.key()).expect("recipe key parses");
        assert_eq!(back, recipe);
    }

    #[test]
    fn default_candidates_find_the_lab_quality_and_default_post_and_fog() {
        let ready = ReadyRecipe::new(&recipe().key(), &ReplaySettings::default());
        let ready = ready
            .map_err(|(code, detail)| format!("{code}: {detail}"))
            .expect("ready");
        assert_eq!(ready.quality, FrameQuality::LAB);
        assert_eq!(ready.post, Some(PostSettings::default()));
    }

    #[test]
    fn an_unmatched_quality_is_a_settings_skip_and_a_bad_key_is_unreadable() {
        let mut other = recipe();
        other.quality = "FrameQuality { custom }".into();
        let code = ReadyRecipe::new(&other.key(), &ReplaySettings::default())
            .err()
            .map(|(c, _)| c);
        assert_eq!(code, Some(skip_codes::SETTINGS));
        let mut no_fog = recipe();
        no_fog.fog = "FogSettings { custom }".into();
        let code = ReadyRecipe::new(&no_fog.key(), &ReplaySettings::default())
            .err()
            .map(|(c, _)| c);
        assert_eq!(code, Some(skip_codes::SETTINGS));
        let code = ReadyRecipe::new("not a recipe", &ReplaySettings::default())
            .err()
            .map(|(c, _)| c);
        assert_eq!(code, Some(skip_codes::UNREADABLE));
    }

    #[test]
    fn a_game_quality_candidate_matches_its_own_recipe() {
        let mut quality = FrameQuality::LAB;
        quality.msaa_samples = 4;
        let mut custom = recipe();
        custom.quality = format!("{quality:?}");
        assert!(ReadyRecipe::new(&custom.key(), &ReplaySettings::default()).is_err());
        let ready = ReadyRecipe::new(&custom.key(), &ReplaySettings::default().with_quality(quality));
        assert!(ready.is_ok(), "the added candidate matches");
    }

    #[test]
    fn mesh_shapes_merge_by_draw_fields_and_count_draws() {
        let a = recipe().meshes[0].clone();
        let mut b = a.clone();
        b.count = 9;
        assert!(a.same_draw(&b));
        b.unlit = true;
        assert!(!a.same_draw(&b));
    }

    #[test]
    fn every_skip_code_is_lowercase_ascii() {
        for code in [
            skip_codes::OTHER_DEVICE,
            skip_codes::UNREADABLE,
            skip_codes::SETTINGS,
            skip_codes::RENDER_FAILED,
        ] {
            assert!(
                code.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{code}"
            );
        }
    }
}
