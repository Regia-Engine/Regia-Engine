// SPDX-License-Identifier: MPL-2.0
//! Material quality schemes: up to four materials on one entity, one per quality level, and the
//! frame-wide level that picks which of them draws.
//!
//! A [`MaterialScheme`] sits beside a [`crate::MeshRenderer`]. Its slots are indexed by
//! [`MaterialQualityLevel`] (high, medium, low, lowest); any of them may be empty. The renderer
//! holds the level ([`crate::FrameRenderer::set_material_scheme_level`]), or follows the profile's
//! sun-shadow setting ([`crate::FrameRenderer::set_material_scheme_follows_shadows`],
//! [`level_for_shadow_profile`]). [`apply_material_schemes`] runs right after
//! [`crate::extract_frame`] and swaps each schemed mesh's extracted material for the slot that
//! level resolves to, so the change shows on the next extracted frame and every pass (color,
//! depth, shadow, GI, decals) draws the same material.
//!
//! Resolution ([`MaterialScheme::resolve`]): an empty slot takes the nearest filled slot of higher
//! quality, and only when none is filled above it, the nearest of lower quality. A scheme with every
//! slot empty draws the mesh renderer's own material and warns once for that entity.
//!
//! Each entity's resolved material is cached by the extract system: while the level and the
//! scheme are unchanged a frame resolves nothing ([`MaterialQualityStats::resolutions`] stays
//! put), it only re-points the extracted meshes at the cached materials.
//!
//! The ordinary warm path builds pipelines for what the frame draws, so only the active level is
//! warm. [`crate::FrameRenderer::prewarm_material_scheme`] (or a [`MaterialQualityPrewarm`]
//! request in an app) warms other levels ahead of a switch, so the switch builds no pipeline on
//! the frame path ([`MaterialQualityStats::pipelines_since_level_change`]).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use regia_app::prelude::*;

use crate::profile::RenderProfile;
use crate::runtime::{CpuMaterial, ExtractedFrame, RenderSettings, RuntimeRenderer};
use crate::{FrameMesh, FrameRenderer, RenderDevice, RenderError};

/// One quality level of a [`MaterialScheme`], best first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MaterialQualityLevel {
    /// The full material (the default level).
    #[default]
    High,
    /// A cheaper material.
    Medium,
    /// A cheaper material still.
    Low,
    /// The cheapest material.
    Lowest,
}

impl MaterialQualityLevel {
    /// Every level, best first (slot order of [`MaterialScheme::levels`]).
    pub const ALL: [Self; 4] = [Self::High, Self::Medium, Self::Low, Self::Lowest];

    /// The slot index in [`MaterialScheme::levels`] (high = 0, lowest = 3).
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::High => 0,
            Self::Medium => 1,
            Self::Low => 2,
            Self::Lowest => 3,
        }
    }

    /// The level at slot `index`, `None` past 3.
    #[must_use]
    pub const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::High),
            1 => Some(Self::Medium),
            2 => Some(Self::Low),
            3 => Some(Self::Lowest),
            _ => None,
        }
    }

    /// The lowercase name the agent protocol uses: `high`, `medium`, `low` or `lowest`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
            Self::Lowest => "lowest",
        }
    }

    /// Parses [`Self::name`] (ASCII case-insensitive).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|level| level.name().eq_ignore_ascii_case(name.trim()))
    }
}

/// Up to four materials for one mesh, one per [`MaterialQualityLevel`].
///
/// Add it next to a [`crate::MeshRenderer`]; the renderer's level picks the slot
/// ([`Self::resolve`]) and the mesh renderer's own material draws when every slot is empty.
///
/// # Example
///
/// ```
/// use std::sync::Arc;
/// use regia_render::{CpuMaterial, MaterialQualityLevel, MaterialScheme};
///
/// let high = Arc::new(CpuMaterial::default());
/// let low = Arc::new(CpuMaterial::default());
/// let scheme = MaterialScheme::default()
///     .with(MaterialQualityLevel::High, Arc::clone(&high))
///     .with(MaterialQualityLevel::Low, Arc::clone(&low));
/// // Medium has no slot of its own: the nearest better slot (high) draws.
/// let (slot, material) = scheme.resolve(MaterialQualityLevel::Medium).unwrap();
/// assert_eq!(slot, MaterialQualityLevel::High);
/// assert!(Arc::ptr_eq(material, &high));
/// // Lowest has nothing better filled than low.
/// assert_eq!(scheme.resolve(MaterialQualityLevel::Lowest).unwrap().0, MaterialQualityLevel::Low);
/// ```
#[derive(Component, Clone, Debug, Default)]
pub struct MaterialScheme {
    /// The material of each level, indexed by [`MaterialQualityLevel::index`] (high first).
    pub levels: [Option<Arc<CpuMaterial>>; 4],
}

impl MaterialScheme {
    /// This scheme with `material` in `level`'s slot.
    #[must_use]
    pub fn with(mut self, level: MaterialQualityLevel, material: Arc<CpuMaterial>) -> Self {
        self.levels[level.index()] = Some(material);
        self
    }

    /// Sets (`Some`) or clears (`None`) `level`'s slot.
    pub fn set(&mut self, level: MaterialQualityLevel, material: Option<Arc<CpuMaterial>>) {
        self.levels[level.index()] = material;
    }

    /// `level`'s own slot, without fallback.
    #[must_use]
    pub fn get(&self, level: MaterialQualityLevel) -> Option<&Arc<CpuMaterial>> {
        self.levels[level.index()].as_ref()
    }

    /// True when every slot is empty (the mesh renderer's material draws).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.levels.iter().all(Option::is_none)
    }

    /// The slot that draws at `level` and its material: `level`'s own slot when filled, else the
    /// nearest filled slot of higher quality, else the nearest of lower quality. `None` when every
    /// slot is empty.
    #[must_use]
    pub fn resolve(&self, level: MaterialQualityLevel) -> Option<(MaterialQualityLevel, &Arc<CpuMaterial>)> {
        let at = level.index();
        // Toward higher quality first (lower index), the asked level included.
        let better = (0..=at).rev();
        let worse = at + 1..self.levels.len();
        better.chain(worse).find_map(|index| {
            let material = self.levels[index].as_ref()?;
            MaterialQualityLevel::from_index(index).map(|slot| (slot, material))
        })
    }
}

/// The level a profile's sun-shadow setting maps to when the renderer follows it
/// ([`crate::FrameRenderer::set_material_scheme_follows_shadows`]): no cascades or no shadow map
/// (shadows off) is [`MaterialQualityLevel::Lowest`], one cascade [`MaterialQualityLevel::Low`],
/// two [`MaterialQualityLevel::Medium`], three or more [`MaterialQualityLevel::High`].
#[must_use]
pub fn level_for_shadow_profile(profile: &RenderProfile) -> MaterialQualityLevel {
    if profile.csm_resolution == 0 {
        return MaterialQualityLevel::Lowest;
    }
    match profile.csm_cascade_count {
        0 => MaterialQualityLevel::Lowest,
        1 => MaterialQualityLevel::Low,
        2 => MaterialQualityLevel::Medium,
        _ => MaterialQualityLevel::High,
    }
}

/// What [`apply_material_schemes`] did on the last extracted frame (`render.material_quality`).
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct MaterialQualityStats {
    /// The level the last frame drew schemed meshes at.
    pub level: MaterialQualityLevel,
    /// Whether that level came from the profile's sun shadows ([`level_for_shadow_profile`]).
    pub follows_shadows: bool,
    /// Entities with a [`MaterialScheme`] on the last frame.
    pub schemed_entities: u32,
    /// Extracted meshes whose material came from a scheme slot on the last frame.
    pub meshes_swapped: u32,
    /// Schemes with every slot empty on the last frame (they draw their mesh renderer's material).
    pub empty_schemes: u32,
    /// Slot resolutions since start, by the slot that resolved (high first). A frame with the level
    /// and every scheme unchanged adds nothing.
    pub resolutions: [u64; 4],
    /// Times the level changed between two extracted frames.
    pub level_changes: u64,
    /// Pipelines created on any thread since the last level change (or since the first frame that
    /// had a scheme): 0 after a switch to a prewarmed level, unless something else built one.
    pub pipelines_since_level_change: u64,
}

/// A request to warm the pipelines and uploads of every schemed mesh's material at `levels`
/// ([`crate::FrameRenderer::prewarm_material_scheme`]), served by [`prewarm_material_quality`] on
/// the next frame with a render device, then removed. The agent's `render.prewarm_material_quality`.
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct MaterialQualityPrewarm {
    /// The levels to warm.
    pub levels: Vec<MaterialQualityLevel>,
}

/// What the last [`MaterialQualityPrewarm`] request warmed (`render.material_quality`).
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct MaterialQualityPrewarmReport {
    /// The levels the request named.
    pub levels: Vec<MaterialQualityLevel>,
    /// Distinct scheme materials warmed.
    pub materials: u32,
    /// The error text when the warm failed.
    pub error: Option<String>,
}

/// Per-entity resolution cache of [`apply_material_schemes`].
#[derive(Default)]
pub struct SchemeCache {
    /// The level the cache was resolved at.
    level: Option<MaterialQualityLevel>,
    /// [`crate::pipeline_cache::pipelines_created`] when the level last changed.
    pipelines_at_change: u64,
    /// Entity → the material its scheme resolved to (`None`: every slot empty).
    resolved: HashMap<Entity, Option<Arc<CpuMaterial>>>,
    /// Entities already warned about an all-empty scheme.
    warned_empty: HashSet<Entity>,
}

/// The level a renderer draws schemes at for `profile` (the held level, or the shadow-mapped one
/// when it follows shadows).
fn effective_level(
    renderer: Option<&FrameRenderer>,
    profile: Option<&RenderProfile>,
) -> (MaterialQualityLevel, bool) {
    let Some(renderer) = renderer else {
        return (MaterialQualityLevel::High, false);
    };
    let follows = renderer.material_scheme_follows_shadows();
    match (follows, profile) {
        (true, Some(profile)) => (level_for_shadow_profile(profile), true),
        _ => (renderer.material_scheme_level(), follows),
    }
}

/// `Render` system after [`crate::extract_frame`]: points every schemed entity's extracted meshes
/// at the material its [`MaterialScheme`] resolves to at the renderer's level, and fills
/// [`MaterialQualityStats`]. Without any scheme in the world it only resets the per-frame counts.
pub fn apply_material_schemes(
    extracted: Option<ResMut<ExtractedFrame>>,
    schemes: Query<(Entity, Ref<MaterialScheme>)>,
    runtime: Option<Res<RuntimeRenderer>>,
    settings: Option<Res<RenderSettings>>,
    mut stats: ResMut<MaterialQualityStats>,
    mut cache: Local<SchemeCache>,
) {
    let (level, follows) = effective_level(
        runtime.as_deref().map(|r| &r.0),
        settings.as_deref().map(|s| &s.profile),
    );
    stats.level = level;
    stats.follows_shadows = follows;
    stats.schemed_entities = 0;
    stats.meshes_swapped = 0;
    stats.empty_schemes = 0;
    if schemes.is_empty() {
        cache.resolved.clear();
        return;
    }
    let Some(mut extracted) = extracted else {
        return;
    };
    // One hash lookup per extracted mesh every frame: large scenes can pass 0.1 ms.
    let _span = tracing::info_span!("apply_material_schemes").entered();
    let created = crate::pipeline_cache::pipelines_created();
    if cache.level != Some(level) {
        if cache.level.is_some() {
            stats.level_changes += 1;
        }
        cache.level = Some(level);
        cache.pipelines_at_change = created;
        cache.resolved.clear();
    }
    stats.pipelines_since_level_change = created.saturating_sub(cache.pipelines_at_change);

    let cache = &mut *cache;
    let mut count = 0u32;
    for (entity, scheme) in &schemes {
        count += 1;
        if !scheme.is_changed() && cache.resolved.contains_key(&entity) {
            continue;
        }
        let resolved = scheme.resolve(level).map(|(slot, material)| {
            stats.resolutions[slot.index()] += 1;
            Arc::clone(material)
        });
        if resolved.is_none() && cache.warned_empty.insert(entity) {
            tracing::warn!(
                target: "regia_render",
                ?entity,
                "material scheme has no material in any slot; the mesh renderer's material draws"
            );
        }
        cache.resolved.insert(entity, resolved);
    }
    stats.schemed_entities = count;
    // Despawned or unschemed entities leave the cache.
    if cache.resolved.len() > count as usize {
        cache.resolved.retain(|entity, _| schemes.contains(*entity));
        cache.warned_empty.retain(|entity| schemes.contains(*entity));
    }
    stats.empty_schemes =
        u32::try_from(cache.resolved.values().filter(|m| m.is_none()).count()).unwrap_or(u32::MAX);

    let mut swapped = 0u32;
    for mesh in &mut extracted.meshes {
        if let Some(Some(material)) = cache.resolved.get(&mesh.entity) {
            if !Arc::ptr_eq(&mesh.material, material) {
                mesh.material = Arc::clone(material);
            }
            swapped += 1;
        }
    }
    stats.meshes_swapped = swapped;
}

/// `Render` system after [`apply_material_schemes`]: serves a [`MaterialQualityPrewarm`] request
/// once a render device exists. Each schemed mesh of the extracted frame (its first view) warms its
/// scheme's materials at the requested levels; the request is then removed and the outcome left in
/// [`MaterialQualityPrewarmReport`].
pub fn prewarm_material_quality(
    mut commands: Commands,
    request: Option<Res<MaterialQualityPrewarm>>,
    device: Option<Res<RenderDevice>>,
    extracted: Option<Res<ExtractedFrame>>,
    runtime: Option<ResMut<RuntimeRenderer>>,
    schemes: Query<&MaterialScheme>,
    mut report: ResMut<MaterialQualityPrewarmReport>,
) {
    let (Some(request), Some(device), Some(extracted), Some(mut runtime)) =
        (request, device, extracted, runtime)
    else {
        return;
    };
    commands.remove_resource::<MaterialQualityPrewarm>();
    let _span = tracing::info_span!("prewarm_material_quality").entered();
    // Object key → the scheme of the entity that drew it.
    let by_key: HashMap<u64, &MaterialScheme> = extracted
        .meshes
        .iter()
        .filter_map(|mesh| {
            schemes
                .get(mesh.entity)
                .ok()
                .map(|scheme| (mesh.entity.to_bits() ^ mesh.object_key_xor, scheme))
        })
        .collect();
    let scene = extracted.frame_scene(0, 1920, 1080);
    let mut warmed = 0u32;
    let mut error = None;
    for mesh in &scene.meshes {
        let Some(scheme) = by_key.get(&mesh.object_key) else {
            continue;
        };
        match runtime
            .0
            .prewarm_material_scheme(&device, mesh, scheme, &request.levels)
        {
            Ok(n) => warmed += u32::try_from(n).unwrap_or(u32::MAX),
            Err(err) => {
                error = Some(err.to_string());
                break;
            }
        }
    }
    *report = MaterialQualityPrewarmReport {
        levels: request.levels.clone(),
        materials: warmed,
        error,
    };
}

/// The level a texture view draws schemes at, when it differs from the level the window's frame
/// drew at ([`crate::TextureViewSettings::material_level`]); `None` when the view keeps the
/// frame's materials.
pub(crate) fn view_level(
    settings: &crate::TextureViewSettings,
    renderer: &FrameRenderer,
    profile: Option<&RenderProfile>,
) -> Option<MaterialQualityLevel> {
    let want = settings.material_level?;
    let (frame_level, _) = effective_level(Some(renderer), profile);
    (want != frame_level).then_some(want)
}

/// Points the schemed meshes of one texture view's `meshes` at the slot `level` resolves to, for
/// that view only: the extracted frame (and the window) keep their materials. `scheme_of` gives the
/// scheme of an extracted mesh's entity. Returns how many meshes changed material.
pub(crate) fn swap_view_materials<'a>(
    meshes: &mut [FrameMesh<'a>],
    extracted: &ExtractedFrame,
    scheme_of: impl Fn(Entity) -> Option<&'a MaterialScheme>,
    level: MaterialQualityLevel,
) -> u32 {
    // One hash lookup per extracted mesh, per view that asks for its own level.
    let _span = tracing::debug_span!("swap_view_materials").entered();
    // Object key (as `frame_scene` derives it) -> the material and its registry key.
    let mut by_key: HashMap<u64, (&'a Arc<CpuMaterial>, u64)> = HashMap::new();
    let mut keys: HashMap<*const CpuMaterial, u64> = HashMap::new();
    for mesh in &extracted.meshes {
        let Some((_, material)) = scheme_of(mesh.entity).and_then(|scheme| scheme.resolve(level)) else {
            continue;
        };
        let key = *keys
            .entry(Arc::as_ptr(material))
            .or_insert_with(|| crate::runtime::material_key(material));
        by_key.insert(mesh.entity.to_bits() ^ mesh.object_key_xor, (material, key));
    }
    if by_key.is_empty() {
        return 0;
    }
    let mut swapped = 0u32;
    for mesh in meshes.iter_mut() {
        if let Some(&(material, key)) = by_key.get(&mesh.object_key)
            && mesh.material_key != key
        {
            mesh.material = material.as_ref();
            mesh.material_key = key;
            swapped += 1;
        }
    }
    swapped
}

impl FrameRenderer {
    /// Sets the level [`MaterialScheme`]s draw at (high by default). The next extracted frame
    /// draws each schemed mesh with the slot [`MaterialScheme::resolve`] picks; a level whose
    /// materials were warmed ([`Self::prewarm_material_scheme`]) builds no pipeline on the switch.
    /// Ignored while [`Self::set_material_scheme_follows_shadows`] is on, and kept for when it is
    /// turned off. The agent's `render.set_material_quality`.
    pub fn set_material_scheme_level(&mut self, level: MaterialQualityLevel) {
        self.material_scheme_level = level;
    }

    /// The level [`Self::set_material_scheme_level`] set.
    #[must_use]
    pub fn material_scheme_level(&self) -> MaterialQualityLevel {
        self.material_scheme_level
    }

    /// On: schemes draw at the level the profile's sun shadows map to ([`level_for_shadow_profile`];
    /// shadows off is [`MaterialQualityLevel::Lowest`]), so a shadow setting change also changes
    /// the material level. Off (the default): the level [`Self::set_material_scheme_level`] set.
    pub fn set_material_scheme_follows_shadows(&mut self, follows: bool) {
        self.material_scheme_follows_shadows = follows;
    }

    /// Whether [`Self::set_material_scheme_follows_shadows`] is on.
    #[must_use]
    pub fn material_scheme_follows_shadows(&self) -> bool {
        self.material_scheme_follows_shadows
    }

    /// Warms `mesh` drawn with each material `scheme` resolves to at `levels` ([`Self::prewarm`]:
    /// uploads, pins and pipeline variants), so a later switch to one of those levels builds
    /// nothing on the frame path. `mesh` is the mesh as the frame draws it (its own material is
    /// replaced). Returns how many distinct materials were warmed.
    ///
    /// # Errors
    ///
    /// The pipelines failed to build ([`Self::prewarm`]).
    pub fn prewarm_material_scheme(
        &mut self,
        device: &RenderDevice,
        mesh: &FrameMesh<'_>,
        scheme: &MaterialScheme,
        levels: &[MaterialQualityLevel],
    ) -> Result<usize, RenderError> {
        let mut materials: Vec<&Arc<CpuMaterial>> = Vec::new();
        for level in levels {
            if let Some((_, material)) = scheme.resolve(*level)
                && !materials.iter().any(|known| Arc::ptr_eq(known, material))
            {
                materials.push(material);
            }
        }
        let meshes: Vec<FrameMesh<'_>> = materials
            .iter()
            .map(|&material| FrameMesh {
                material_key: crate::runtime::material_key(material),
                material,
                ..*mesh
            })
            .collect();
        if !meshes.is_empty() {
            self.prewarm(device, &meshes, 0)?;
        }
        Ok(meshes.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Camera;
    use crate::lab_frame::LabVertex;
    use crate::profile::RenderProfilePreset;
    use crate::render_override::{ExtractedRenderOverrides, RenderOverride, extract_render_overrides};
    use crate::runtime::{CpuMesh, MeshRenderer, extract_frame};
    use regia_core::math::Vec3;
    use regia_scene::{GlobalTransform, Transform};

    fn place(pos: Vec3) -> (Transform, GlobalTransform) {
        let transform = Transform::from_translation(pos);
        (transform, GlobalTransform(transform.compute_affine()))
    }

    /// An app running the extract chain the render plugin runs (extract, schemes, overrides),
    /// one mesh in front of a camera with `scheme` and a tint override, and the plain material.
    fn app_with(scheme: MaterialScheme) -> (App, Entity, Arc<CpuMaterial>) {
        let mut app = App::new();
        app.init_resource::<ExtractedFrame>();
        app.init_resource::<MaterialQualityStats>();
        app.init_resource::<ExtractedRenderOverrides>();
        app.init_resource::<RuntimeRenderer>();
        app.insert_resource(RenderSettings::from_profile(RenderProfilePreset::DesktopHigh));
        app.add_systems(
            Render,
            (extract_frame, apply_material_schemes, extract_render_overrides).chain(),
        );
        let mesh = Arc::new(CpuMesh {
            vertices: vec![LabVertex::from_pos_normal_uv(
                [0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0],
                [0.0, 0.0],
            )],
            indices: vec![0, 0, 0],
        });
        let plain = material(0.25);
        let entity = app
            .world_mut()
            .spawn((
                place(Vec3::ZERO),
                MeshRenderer::new(mesh, Arc::clone(&plain)),
                scheme,
                RenderOverride::tinted([0.0, 1.0, 0.0, 1.0]),
            ))
            .id();
        app.world_mut().spawn((
            place(Vec3::new(0.0, 0.0, 4.0)),
            Camera {
                fov_y: 0.9,
                near: 0.1,
                far: 500.0,
                ..Camera::default()
            },
        ));
        (app, entity, plain)
    }

    /// The drawn base color red channel and whether the tint override reaches the drawn object.
    fn drawn(app: &App) -> (f32, bool) {
        let extracted = app.world().resource::<ExtractedFrame>();
        let overrides = app.world().resource::<ExtractedRenderOverrides>();
        let scene = extracted.frame_scene(0, 1920, 1080);
        assert_eq!(scene.meshes.len(), 1, "one mesh draws");
        let mesh = &scene.meshes[0];
        let tinted = overrides
            .keys
            .iter()
            .any(|(key, o)| *key == mesh.object_key && o.tint.is_some());
        (mesh.material.base_color[0], tinted)
    }

    fn set_level(app: &mut App, level: MaterialQualityLevel) {
        app.world_mut()
            .resource_mut::<RuntimeRenderer>()
            .0
            .set_material_scheme_level(level);
    }

    #[test]
    fn a_level_switch_swaps_the_drawn_material_on_the_next_frame() {
        let scheme = MaterialScheme::default()
            .with(MaterialQualityLevel::High, material(1.0))
            .with(MaterialQualityLevel::Low, material(0.5));
        let (mut app, _, _) = app_with(scheme);
        app.update();
        assert_eq!(drawn(&app), (1.0, true), "high draws first, tinted");
        let stats = app.world().resource::<MaterialQualityStats>().clone();
        assert_eq!(stats.level, MaterialQualityLevel::High);
        assert_eq!((stats.schemed_entities, stats.meshes_swapped), (1, 1));
        assert_eq!(stats.resolutions, [1, 0, 0, 0]);

        // An unchanged level and scheme resolve nothing.
        app.update();
        assert_eq!(
            app.world().resource::<MaterialQualityStats>().resolutions,
            [1, 0, 0, 0]
        );

        set_level(&mut app, MaterialQualityLevel::Low);
        app.update();
        assert_eq!(
            drawn(&app),
            (0.5, true),
            "low draws on the next frame, and the tint follows it"
        );
        let stats = app.world().resource::<MaterialQualityStats>().clone();
        assert_eq!(stats.level, MaterialQualityLevel::Low);
        assert_eq!(stats.level_changes, 1);
        assert_eq!(stats.resolutions, [1, 0, 1, 0]);

        // Medium falls back to high, lowest to low.
        set_level(&mut app, MaterialQualityLevel::Medium);
        app.update();
        assert_eq!(drawn(&app).0, 1.0, "medium resolves to high");
        set_level(&mut app, MaterialQualityLevel::Lowest);
        app.update();
        assert_eq!(drawn(&app).0, 0.5, "lowest resolves to low");
        app.update();
        let stats = app.world().resource::<MaterialQualityStats>().clone();
        assert_eq!(
            stats.resolutions,
            [2, 0, 2, 0],
            "the repeat frame resolved nothing"
        );
        assert_eq!(stats.level_changes, 3);
    }

    #[test]
    fn an_edited_scheme_is_resolved_again_at_the_same_level() {
        let (mut app, entity, _) =
            app_with(MaterialScheme::default().with(MaterialQualityLevel::High, material(1.0)));
        app.update();
        assert_eq!(drawn(&app).0, 1.0);
        app.world_mut()
            .get_mut::<MaterialScheme>(entity)
            .expect("the scheme is on the entity")
            .set(MaterialQualityLevel::High, Some(material(0.75)));
        app.update();
        assert_eq!(drawn(&app).0, 0.75, "the edited slot draws");
    }

    #[test]
    fn following_shadows_with_shadows_off_draws_the_lowest_level() {
        let scheme = MaterialScheme::default()
            .with(MaterialQualityLevel::High, material(1.0))
            .with(MaterialQualityLevel::Lowest, material(0.125));
        let (mut app, _, _) = app_with(scheme);
        app.world_mut()
            .resource_mut::<RuntimeRenderer>()
            .0
            .set_material_scheme_follows_shadows(true);
        app.update();
        assert_eq!(drawn(&app).0, 1.0, "desktop high shadows map to high");
        app.world_mut()
            .resource_mut::<RenderSettings>()
            .profile
            .csm_cascade_count = 0;
        app.update();
        assert_eq!(drawn(&app).0, 0.125, "shadows off maps to lowest");
        let stats = app.world().resource::<MaterialQualityStats>().clone();
        assert!(stats.follows_shadows);
        assert_eq!(stats.level, MaterialQualityLevel::Lowest);
        // The held level stays for when following is turned off.
        assert_eq!(
            app.world()
                .resource::<RuntimeRenderer>()
                .0
                .material_scheme_level(),
            MaterialQualityLevel::High
        );
    }

    #[test]
    fn an_all_empty_scheme_draws_the_mesh_renderer_material() {
        let (mut app, _, plain) = app_with(MaterialScheme::default());
        app.update();
        assert_eq!(drawn(&app), (plain.base_color[0], true));
        let stats = app.world().resource::<MaterialQualityStats>().clone();
        assert_eq!(
            (stats.schemed_entities, stats.empty_schemes, stats.meshes_swapped),
            (1, 1, 0)
        );
        assert_eq!(stats.resolutions, [0; 4]);
    }

    #[test]
    fn removing_the_scheme_restores_the_mesh_renderer_material() {
        let (mut app, entity, plain) =
            app_with(MaterialScheme::default().with(MaterialQualityLevel::High, material(1.0)));
        app.update();
        assert_eq!(drawn(&app).0, 1.0);
        app.world_mut().entity_mut(entity).remove::<MaterialScheme>();
        app.update();
        assert_eq!(drawn(&app).0, plain.base_color[0]);
        assert_eq!(app.world().resource::<MaterialQualityStats>().schemed_entities, 0);
    }

    fn material(r: f32) -> Arc<CpuMaterial> {
        Arc::new(CpuMaterial {
            base_color: [r, 0.0, 0.0, 1.0],
            ..CpuMaterial::default()
        })
    }

    #[test]
    fn an_empty_slot_falls_back_to_higher_quality_first_then_lower() {
        let high = material(1.0);
        let low = material(0.5);
        let scheme = MaterialScheme::default()
            .with(MaterialQualityLevel::High, Arc::clone(&high))
            .with(MaterialQualityLevel::Low, Arc::clone(&low));
        let slot = |level| scheme.resolve(level).map(|(slot, _)| slot);
        assert_eq!(slot(MaterialQualityLevel::High), Some(MaterialQualityLevel::High));
        assert_eq!(
            slot(MaterialQualityLevel::Medium),
            Some(MaterialQualityLevel::High)
        );
        assert_eq!(slot(MaterialQualityLevel::Low), Some(MaterialQualityLevel::Low));
        assert_eq!(
            slot(MaterialQualityLevel::Lowest),
            Some(MaterialQualityLevel::Low)
        );

        // Only lowest filled: every level falls to it (nothing better exists).
        let lowest_only = MaterialScheme::default().with(MaterialQualityLevel::Lowest, Arc::clone(&low));
        for level in MaterialQualityLevel::ALL {
            assert_eq!(
                lowest_only.resolve(level).map(|(slot, _)| slot),
                Some(MaterialQualityLevel::Lowest)
            );
        }
        // Medium and lowest filled: high has nothing better, so it takes the nearest lower (medium).
        let mid = MaterialScheme::default()
            .with(MaterialQualityLevel::Medium, Arc::clone(&high))
            .with(MaterialQualityLevel::Lowest, Arc::clone(&low));
        assert_eq!(
            mid.resolve(MaterialQualityLevel::High).map(|(slot, _)| slot),
            Some(MaterialQualityLevel::Medium)
        );
        assert_eq!(
            mid.resolve(MaterialQualityLevel::Low).map(|(slot, _)| slot),
            Some(MaterialQualityLevel::Medium)
        );
        assert!(
            MaterialScheme::default()
                .resolve(MaterialQualityLevel::High)
                .is_none()
        );
        assert!(MaterialScheme::default().is_empty());
    }

    #[test]
    fn level_names_round_trip() {
        for level in MaterialQualityLevel::ALL {
            assert_eq!(MaterialQualityLevel::parse(level.name()), Some(level));
            assert_eq!(MaterialQualityLevel::from_index(level.index()), Some(level));
        }
        assert_eq!(
            MaterialQualityLevel::parse(" LOW "),
            Some(MaterialQualityLevel::Low)
        );
        assert_eq!(MaterialQualityLevel::parse("ultra"), None);
        assert_eq!(MaterialQualityLevel::from_index(4), None);
    }

    #[test]
    fn shadows_off_maps_to_lowest() {
        let mut profile = RenderProfile::from_preset(RenderProfilePreset::DesktopHigh);
        assert!(
            profile.csm_cascade_count >= 3,
            "desktop high draws three or more cascades"
        );
        assert_eq!(level_for_shadow_profile(&profile), MaterialQualityLevel::High);
        profile.csm_cascade_count = 2;
        assert_eq!(level_for_shadow_profile(&profile), MaterialQualityLevel::Medium);
        profile.csm_cascade_count = 1;
        assert_eq!(level_for_shadow_profile(&profile), MaterialQualityLevel::Low);
        profile.csm_cascade_count = 0;
        assert_eq!(level_for_shadow_profile(&profile), MaterialQualityLevel::Lowest);
        profile.csm_cascade_count = 4;
        profile.csm_resolution = 0;
        assert_eq!(level_for_shadow_profile(&profile), MaterialQualityLevel::Lowest);
    }
}
