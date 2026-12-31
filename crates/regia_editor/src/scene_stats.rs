// SPDX-License-Identifier: MPL-2.0
//! Scene statistics (ADR-13396): what the selection, the current level or the whole scene costs,
//! as four tables (textures, meshes, lights, entities), each row with its cost and each table with
//! its totals in the header. A row click selects the row's entities.
//!
//! Costs come from what the editor measures without decoding uncompressed pixels:
//!
//! - meshes: triangles drawn at once (LOD 0) per model file, times its instances, from the model
//!   reports [`crate::budget::ReportCache`] keeps;
//! - textures: resolved runtime materials (`ResolvedMesh`, `MeshRenderer`, `ResolvedPrimitive`),
//!   scene-assigned material overrides (`.material.ron`, `.matgraph.ron`, `.matinst.ron`,
//!   `embedded:`) and non-overridden model files, sized from each texture's actual GPU format and
//!   mip level count (block-compressed chains, partial mips, 1-mip dynamic textures and RGBA8
//!   chains) and deduplicated so shared images, compressed chains, overrides and model maps count
//!   once (ADR-16629);
//! - lights: the shadow views a light renders each frame (cascades for a directional light, six
//!   cube faces for a point light, one for a spot or rect light), 0 without shadows;
//! - entities: components, children, triangles of the entity's own mesh.
//!
//! [`SceneStats`] is recomputed only when its key changes (scope, entity count, undo history,
//! selection, current level, resolved/override material state), so drawing the window costs a
//! cached read; every list is virtual. Nothing here is a document edit: the scope and the
//! selection are view state.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_render::MeshSource;
use regia_render::{DirectionalLight, PointLight, RectLight, SpotLight};
use regia_scene::level::{LevelManager, LevelMember};
use serde_json::{Value, json};

use crate::budget::{Measure, ReportCache};
use crate::model_report::ModelReport;
use crate::selection::{SelectMode, Selection};
use crate::viewport_agent::Handler;

mod textures;

/// Entity ids a row answers at most in `editor.scene_stats` (the row's count is exact).
pub const ROW_ENTITIES_MAX: usize = 64;
/// Rows per table `editor.scene_stats` answers by default.
pub const ROWS_DEFAULT: u64 = 100;
/// Shadow views of a directional light with shadows (its cascades).
pub const DIRECTIONAL_SHADOW_VIEWS: u32 = regia_render::forward::CASCADE_COUNT;

/// Which entities the statistics cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StatsScope {
    /// The selected entities.
    Selection,
    /// The current level's entities.
    Level,
    /// Every scene entity (editor-internal entities never count).
    #[default]
    All,
}

impl StatsScope {
    /// Every scope, in the panel's order.
    pub const ALL: [Self; 3] = [Self::Selection, Self::Level, Self::All];

    /// `selection`, `level` or `all`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Selection => "selection",
            Self::Level => "level",
            Self::All => "all",
        }
    }

    /// The scope named `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }

    fn label(self) -> String {
        match self {
            Self::Selection => tr!("ed-scene-stats-scope-selection", "Selection"),
            Self::Level => tr!("ed-scene-stats-scope-level", "Current level"),
            Self::All => tr!("ed-scene-stats-scope-all", "Everything"),
        }
    }
}

/// One of the four tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StatsTable {
    /// Images of the scope's model files.
    Textures,
    /// Model files.
    #[default]
    Meshes,
    /// Light entities.
    Lights,
    /// Every entity of the scope.
    Entities,
}

impl StatsTable {
    /// Every table, in the panel's order.
    pub const ALL: [Self; 4] = [Self::Textures, Self::Meshes, Self::Lights, Self::Entities];

    /// `textures`, `meshes`, `lights` or `entities`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Textures => "textures",
            Self::Meshes => "meshes",
            Self::Lights => "lights",
            Self::Entities => "entities",
        }
    }

    /// The table named `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.name() == name)
    }

    fn label(self) -> String {
        match self {
            Self::Textures => tr!("ed-scene-stats-table-textures", "Textures"),
            Self::Meshes => tr!("ed-scene-stats-table-meshes", "Meshes"),
            Self::Lights => tr!("ed-scene-stats-table-lights", "Lights"),
            Self::Entities => tr!("ed-scene-stats-table-entities", "Entities"),
        }
    }
}

/// One texture used by a model file, scene-assigned material override or resolved material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextureRow {
    /// The model file, texture path or material label as the scene names it.
    pub model: String,
    /// The image's index in the model (or material slot index for resolved runtime materials).
    pub image: usize,
    /// The material slots that read it (`material/slot`).
    pub slots: Vec<String>,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// GPU texture format (`wgpu::TextureFormat` name, e.g. `Bc7RgbaUnormSrgb`, `Rgba8UnormSrgb`).
    pub format: String,
    /// Mip levels counted in [`Self::bytes`] (actual chain length, including partial chains and
    /// 1-mip dynamic textures).
    pub mips: u32,
    /// Estimated GPU bytes for [`Self::format`] and [`Self::mips`] (the cost).
    pub bytes: u64,
    /// The entities that draw with this texture.
    pub entities: Vec<Entity>,
}

/// One model file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshRow {
    /// The model file as the scene names it.
    pub mesh: String,
    /// Entities that draw it.
    pub instances: u64,
    /// Triangles of one instance (LOD 0).
    pub triangles: u64,
    /// Vertices of one instance.
    pub vertices: u64,
    /// Materials the model uses.
    pub materials: u64,
    /// `triangles × instances` (the cost).
    pub triangles_total: u64,
    /// Why the file could not be measured (its costs read 0).
    pub error: Option<String>,
    /// The entities that draw it.
    pub entities: Vec<Entity>,
}

/// One light entity.
#[derive(Debug, Clone, PartialEq)]
pub struct LightRow {
    /// The light.
    pub entity: Entity,
    /// The entity's display name.
    pub name: String,
    /// `directional`, `point`, `spot` or `rect`.
    pub kind: &'static str,
    /// It casts shadows.
    pub shadows: bool,
    /// Shadow views rendered per frame (the cost).
    pub shadow_views: u32,
    /// Lux for a directional light, lumens for point and rect, candela for spot.
    pub intensity: f32,
    /// Radius or range in meters; `None` for a directional light.
    pub reach: Option<f32>,
}

/// One entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityRow {
    /// The entity.
    pub entity: Entity,
    /// The entity's display name.
    pub name: String,
    /// Components on it.
    pub components: usize,
    /// Direct children.
    pub children: usize,
    /// Triangles of its own mesh (the cost; 0 without a measured model file).
    pub triangles: u64,
    /// It is a light.
    pub light: bool,
}

/// The header totals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StatsTotals {
    /// Distinct images.
    pub textures: u64,
    /// Their estimated bytes.
    pub texture_bytes: u64,
    /// Distinct model files.
    pub meshes: u64,
    /// Entities drawing a model file.
    pub instances: u64,
    /// Triangles over every instance.
    pub triangles: u64,
    /// Light entities.
    pub lights: u64,
    /// Of them, casting shadows.
    pub shadowed_lights: u64,
    /// Shadow views per frame.
    pub shadow_views: u64,
    /// Entities in the scope.
    pub entities: u64,
    /// Components over them.
    pub components: u64,
}

/// The four tables of one scope, each sorted by cost (heaviest first, then by name).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SceneStats {
    /// The scope measured.
    pub scope: StatsScope,
    /// Textures.
    pub textures: Vec<TextureRow>,
    /// Meshes.
    pub meshes: Vec<MeshRow>,
    /// Lights.
    pub lights: Vec<LightRow>,
    /// Entities.
    pub entities: Vec<EntityRow>,
    /// Totals.
    pub totals: StatsTotals,
}

impl SceneStats {
    /// Rows of `table`.
    #[must_use]
    pub fn len(&self, table: StatsTable) -> usize {
        match table {
            StatsTable::Textures => self.textures.len(),
            StatsTable::Meshes => self.meshes.len(),
            StatsTable::Lights => self.lights.len(),
            StatsTable::Entities => self.entities.len(),
        }
    }

    /// The entities row `row` of `table` stands for (what a click selects).
    #[must_use]
    pub fn row_entities(&self, table: StatsTable, row: usize) -> Option<Vec<Entity>> {
        match table {
            StatsTable::Textures => self.textures.get(row).map(|r| r.entities.clone()),
            StatsTable::Meshes => self.meshes.get(row).map(|r| r.entities.clone()),
            StatsTable::Lights => self.lights.get(row).map(|r| vec![r.entity]),
            StatsTable::Entities => self.entities.get(row).map(|r| vec![r.entity]),
        }
    }
}

/// Every entity but resource holders (resources live on entities of their own) and
/// editor-internal ones.
fn scene_entities(world: &World) -> impl Iterator<Item = EntityRef<'_>> + '_ {
    world.iter_entities().filter(|e| {
        !e.contains::<regia_ecs::ecs::resource::IsResource>()
            && !e.contains::<crate::visibility::EditorHidden>()
    })
}

/// The entities `scope` covers, in world order, without editor-internal ones.
#[must_use]
pub fn scope_entities(world: &World, scope: StatsScope) -> Vec<Entity> {
    match scope {
        StatsScope::Selection => world
            .get_resource::<Selection>()
            .map(|s| {
                s.entities()
                    .iter()
                    .copied()
                    .filter(|e| world.get_entity(*e).is_ok() && !crate::visibility::is_hidden(world, *e))
                    .collect()
            })
            .unwrap_or_default(),
        StatsScope::Level => {
            let Some(level) = world
                .get_resource::<LevelManager>()
                .and_then(LevelManager::current)
            else {
                return Vec::new();
            };
            let member = LevelMember::from_level(level);
            scene_entities(world)
                .filter(|e| e.get::<LevelMember>() == Some(&member))
                .map(|e| e.id())
                .collect()
        }
        StatsScope::All => scene_entities(world).map(|e| e.id()).collect(),
    }
}

fn light_row(world: &World, entity: Entity) -> Option<LightRow> {
    let (kind, shadows, views, intensity, reach) = if let Some(l) = world.get::<DirectionalLight>(entity) {
        (
            "directional",
            l.cast_shadows,
            DIRECTIONAL_SHADOW_VIEWS,
            l.illuminance,
            None,
        )
    } else if let Some(l) = world.get::<PointLight>(entity) {
        ("point", l.cast_shadows, 6, l.intensity, Some(l.radius))
    } else if let Some(l) = world.get::<SpotLight>(entity) {
        ("spot", l.cast_shadows, 1, l.intensity, Some(l.range))
    } else {
        let l = world.get::<RectLight>(entity)?;
        ("rect", l.cast_shadows, 1, l.intensity, Some(l.range))
    };
    Some(LightRow {
        entity,
        name: crate::outliner::display_name(world, entity),
        kind,
        shadows,
        shadow_views: if shadows { views } else { 0 },
        intensity,
        reach,
    })
}

/// Measures `scope`. Model files resolve against `root` like the viewport's and are read through
/// `cache` (a file is read again only when it changed).
#[must_use]
pub fn measure(
    world: &World,
    scope: StatsScope,
    root: Option<&std::path::Path>,
    cache: &mut ReportCache,
) -> SceneStats {
    let _span = tracing::info_span!(target: "regia_editor", "scene_stats_measure").entered();
    let entities = scope_entities(world, scope);
    // Model files by the scene's spelling, then by resolved file so spellings of one file merge.
    let mut by_source: BTreeMap<&str, Vec<Entity>> = BTreeMap::new();
    for &e in &entities {
        if let Some(source) = world.get::<MeshSource>(e)
            && !source.mesh.is_empty()
            && !source.mesh.starts_with("builtin:")
        {
            by_source.entry(source.mesh.as_str()).or_default().push(e);
        }
    }
    let mut by_file: BTreeMap<PathBuf, (String, Vec<Entity>)> = BTreeMap::new();
    for (mesh, users) in by_source {
        let path = crate::mesh_source::resolve_asset_path(root, mesh);
        let path = path.canonicalize().unwrap_or(path);
        let entry = by_file
            .entry(path)
            .or_insert_with(|| (mesh.to_owned(), Vec::new()));
        entry.1.extend(users);
    }
    let mut stats = SceneStats {
        scope,
        ..SceneStats::default()
    };
    let mut entity_triangles: BTreeMap<Entity, u64> = BTreeMap::new();
    let mut model_reports: BTreeMap<PathBuf, (String, Arc<ModelReport>)> = BTreeMap::new();
    for (path, (mesh, users)) in by_file {
        let instances = users.len() as u64;
        let mut row = MeshRow {
            mesh: mesh.clone(),
            instances,
            triangles: 0,
            vertices: 0,
            materials: 0,
            triangles_total: 0,
            error: None,
            entities: users.clone(),
        };
        match cache.report(&path) {
            Ok(report) => {
                let one = Measure::of_report(&report, true);
                row.triangles = one.triangles;
                row.vertices = report.totals.vertices;
                row.materials = report.totals.materials_in_use;
                row.triangles_total = one.triangles.saturating_mul(instances);
                for &e in &users {
                    entity_triangles.insert(e, one.triangles);
                }
                model_reports.insert(path, (mesh, report));
            }
            Err(e) => row.error = Some(e),
        }
        stats.meshes.push(row);
    }
    stats.textures = textures::collect_textures(world, &entities, root, cache, &model_reports);
    for &e in &entities {
        let light = light_row(world, e);
        let components = world.inspect_entity(e).map_or(0, Iterator::count);
        stats.entities.push(EntityRow {
            entity: e,
            name: crate::outliner::display_name(world, e),
            components,
            children: world.get::<Children>(e).map_or(0, |c| c.len()),
            triangles: entity_triangles.get(&e).copied().unwrap_or(0),
            light: light.is_some(),
        });
        if let Some(row) = light {
            stats.lights.push(row);
        }
    }
    stats.textures.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| (&a.model, a.image, &a.slots).cmp(&(&b.model, b.image, &b.slots)))
    });
    stats.meshes.sort_by(|a, b| {
        b.triangles_total
            .cmp(&a.triangles_total)
            .then_with(|| a.mesh.cmp(&b.mesh))
    });
    stats.lights.sort_by(|a, b| {
        b.shadow_views
            .cmp(&a.shadow_views)
            .then_with(|| a.name.cmp(&b.name))
    });
    stats.entities.sort_by(|a, b| {
        b.triangles
            .cmp(&a.triangles)
            .then_with(|| b.components.cmp(&a.components))
            .then_with(|| a.name.cmp(&b.name))
    });
    stats.totals = StatsTotals {
        textures: stats.textures.len() as u64,
        texture_bytes: stats.textures.iter().map(|r| r.bytes).sum(),
        meshes: stats.meshes.len() as u64,
        instances: stats.meshes.iter().map(|r| r.instances).sum(),
        triangles: stats.meshes.iter().map(|r| r.triangles_total).sum(),
        lights: stats.lights.len() as u64,
        shadowed_lights: stats.lights.iter().filter(|r| r.shadows).count() as u64,
        shadow_views: stats.lights.iter().map(|r| u64::from(r.shadow_views)).sum(),
        entities: stats.entities.len() as u64,
        components: stats.entities.iter().map(|r| r.components as u64).sum(),
    };
    stats
}

// ---- cached view -------------------------------------------------------------------------------

type StatsKey = (StatsScope, usize, u64, u64, Vec<Entity>, Option<u128>, u64);

/// The statistics window's state: open, scope, table, and the last measurement with its key.
#[derive(Resource, Debug, Default)]
pub struct SceneStatsPanel {
    /// The window is open.
    pub open: bool,
    /// The scope shown.
    pub scope: StatsScope,
    /// The table shown.
    pub table: StatsTable,
    stats: Option<SceneStats>,
    key: Option<StatsKey>,
    /// Measurements taken (a cache hit takes none).
    pub measured: u64,
}

fn key_of(world: &World, scope: StatsScope) -> StatsKey {
    let (rev, state) = world
        .get_resource::<crate::command::UndoStack>()
        .map_or((0, 0), |stack| (stack.revision(), stack.state_id()));
    let selection = if scope == StatsScope::Selection {
        world
            .get_resource::<Selection>()
            .map(|s| s.entities().to_vec())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let level = world
        .get_resource::<LevelManager>()
        .and_then(LevelManager::current)
        .map(|l| l.0.as_u128());
    let entities = scope_entities(world, scope);
    let materials_hash = textures::material_state_hash(world, &entities);
    (
        scope,
        scene_entities(world).count(),
        rev,
        state,
        selection,
        level,
        materials_hash,
    )
}

/// The statistics of `scope`, measured again only when the key changes or `force`.
pub fn refresh(world: &mut World, scope: StatsScope, force: bool) -> SceneStats {
    let mut panel = world.remove_resource::<SceneStatsPanel>().unwrap_or_default();
    let key = key_of(world, scope);
    if force || panel.key.as_ref() != Some(&key) || panel.stats.is_none() {
        let root = crate::mesh_source::project_root(world);
        let mut cache = world.remove_resource::<ReportCache>().unwrap_or_default();
        panel.stats = Some(measure(world, scope, root.as_deref(), &mut cache));
        world.insert_resource(cache);
        panel.key = Some(key);
        panel.measured += 1;
    }
    let stats = panel.stats.clone().unwrap_or_default();
    world.insert_resource(panel);
    stats
}

/// Selects row `row`'s entities (the first becomes the primary). Returns them, or `None` for a
/// row out of range.
pub fn select_row(
    world: &mut World,
    stats: &SceneStats,
    table: StatsTable,
    row: usize,
) -> Option<Vec<Entity>> {
    let entities = stats.row_entities(table, row)?;
    let mut selection = world.get_resource_or_insert_with(Selection::default);
    if let [one] = entities.as_slice() {
        selection.select(*one, SelectMode::Replace);
    } else {
        selection.select_only(&entities);
    }
    Some(entities)
}

// ---- window ------------------------------------------------------------------------------------

fn human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= KIB * KIB {
        tr!(
            "ed-scene-stats-mib",
            "{ $n } MiB",
            n = format!("{:.1}", b / (KIB * KIB))
        )
    } else {
        tr!("ed-scene-stats-kib", "{ $n } KiB", n = bytes.div_ceil(1024))
    }
}

fn header(stats: &SceneStats, table: StatsTable) -> String {
    let t = &stats.totals;
    match table {
        StatsTable::Textures => tr!(
            "ed-scene-stats-head-textures",
            "{ $n } textures, { $bytes } estimated",
            n = t.textures,
            bytes = human_bytes(t.texture_bytes)
        ),
        StatsTable::Meshes => tr!(
            "ed-scene-stats-head-meshes",
            "{ $n } meshes, { $instances } instances, { $tris } triangles",
            n = t.meshes,
            instances = t.instances,
            tris = t.triangles
        ),
        StatsTable::Lights => tr!(
            "ed-scene-stats-head-lights",
            "{ $n } lights, { $shadowed } with shadows, { $views } shadow views",
            n = t.lights,
            shadowed = t.shadowed_lights,
            views = t.shadow_views
        ),
        StatsTable::Entities => tr!(
            "ed-scene-stats-head-entities",
            "{ $n } entities, { $components } components",
            n = t.entities,
            components = t.components
        ),
    }
}

fn row_text(stats: &SceneStats, table: StatsTable, i: usize) -> Option<String> {
    Some(match table {
        StatsTable::Textures => {
            let r = stats.textures.get(i)?;
            let base = tr!(
                "ed-scene-stats-row-texture",
                "{ $bytes }  { $w }×{ $h }  { $model } image { $image }  ({ $slots })",
                bytes = human_bytes(r.bytes),
                w = r.width,
                h = r.height,
                model = r.model,
                image = r.image,
                slots = r.slots.join(", ")
            );
            format!("{base}  [{} · {} mips]", r.format, r.mips)
        }
        StatsTable::Meshes => {
            let r = stats.meshes.get(i)?;
            match &r.error {
                Some(e) => tr!(
                    "ed-scene-stats-row-mesh-error",
                    "{ $mesh } ×{ $n }: not measured ({ $error })",
                    mesh = r.mesh,
                    n = r.instances,
                    error = e
                ),
                None => tr!(
                    "ed-scene-stats-row-mesh",
                    "{ $total } triangles  { $mesh } ×{ $n }  ({ $each } each)",
                    total = r.triangles_total,
                    mesh = r.mesh,
                    n = r.instances,
                    each = r.triangles
                ),
            }
        }
        StatsTable::Lights => {
            let r = stats.lights.get(i)?;
            tr!(
                "ed-scene-stats-row-light",
                "{ $views } shadow views  { $name } ({ $kind }, intensity { $intensity })",
                views = r.shadow_views,
                name = r.name,
                kind = r.kind,
                intensity = r.intensity
            )
        }
        StatsTable::Entities => {
            let r = stats.entities.get(i)?;
            tr!(
                "ed-scene-stats-row-entity",
                "{ $tris } triangles  { $name }  ({ $components } components, { $children } children)",
                tris = r.triangles,
                name = r.name,
                components = r.components,
                children = r.children
            )
        }
    })
}

/// The Scene Statistics window (Window menu): scope, table tabs, the header totals and the rows
/// heaviest first; a click selects the row's entities.
pub fn show(ctx: &egui::Context, world: &mut World) {
    let Some(panel) = world.get_resource::<SceneStatsPanel>() else {
        return;
    };
    if !panel.open {
        return;
    }
    let _span = tracing::trace_span!("scene_stats_window").entered();
    let (mut scope, mut table) = (panel.scope, panel.table);
    let stats = refresh(world, scope, false);
    let mut open = true;
    let mut force = false;
    let mut pick = None;
    egui::Window::new(tr!("ed-scene-stats-title", "Scene Statistics"))
        .open(&mut open)
        .default_width(520.0)
        .show(ctx, |ui| {
            (force, pick) = draw(ui, &stats, &mut scope, &mut table);
        });
    if let Some(row) = pick {
        let _ = select_row(world, &stats, table, row);
    }
    if force {
        let _ = refresh(world, scope, true);
    }
    let mut panel = world.resource_mut::<SceneStatsPanel>();
    panel.open = open;
    panel.scope = scope;
    panel.table = table;
}

/// The window's body; answers (re-measure clicked, row clicked).
fn draw(
    ui: &mut egui::Ui,
    stats: &SceneStats,
    scope: &mut StatsScope,
    table: &mut StatsTable,
) -> (bool, Option<usize>) {
    let mut force = false;
    ui.horizontal(|ui| {
        egui::ComboBox::from_label(tr!("ed-scene-stats-scope", "Scope"))
            .selected_text(scope.label())
            .show_ui(ui, |ui| {
                for s in StatsScope::ALL {
                    ui.selectable_value(scope, s, s.label());
                }
            });
        force = ui
            .button(tr!("ed-scene-stats-refresh", "Measure again"))
            .on_hover_text(tr!(
                "ed-scene-stats-refresh-hint",
                "Read the model files again (they are measured when the scene changes)"
            ))
            .clicked();
    });
    ui.horizontal(|ui| {
        for t in StatsTable::ALL {
            let text = tr!(
                "ed-scene-stats-tab",
                "{ $table } ({ $n })",
                table = t.label(),
                n = stats.len(t)
            );
            ui.selectable_value(table, t, text);
        }
    });
    ui.separator();
    if stats.scope != *scope {
        // The scope changed this frame: the next frame measures it.
        return (force, None);
    }
    ui.strong(header(stats, *table));
    let count = stats.len(*table);
    if count == 0 {
        let muted = crate::theme::ui_tokens(ui.ctx()).muted;
        ui.colored_label(muted, tr!("ed-scene-stats-empty", "Nothing in this scope"));
        return (force, None);
    }
    let mut pick = None;
    let t = *table;
    crate::virtual_list::rows(ui, ("scene-stats-rows", t.name()), count, 480.0, |ui, i| {
        if let Some(text) = row_text(stats, t, i)
            && ui
                .selectable_label(false, text)
                .on_hover_text(tr!("ed-scene-stats-row-hint", "Select in the scene"))
                .clicked()
        {
            pick = Some(i);
        }
    });
    (force, pick)
}

// ---- agent methods -----------------------------------------------------------------------------

fn ids(entities: &[Entity]) -> Vec<u64> {
    entities
        .iter()
        .take(ROW_ENTITIES_MAX)
        .map(|e| e.to_bits())
        .collect()
}

fn table_json(stats: &SceneStats, table: StatsTable, limit: usize) -> Value {
    let rows: Vec<Value> = match table {
        StatsTable::Textures => stats
            .textures
            .iter()
            .take(limit)
            .map(|r| {
                json!({ "model": r.model, "image": r.image, "slots": r.slots, "width": r.width,
                        "height": r.height, "format": r.format, "mips": r.mips, "bytes": r.bytes,
                        "instances": r.entities.len(), "entities": ids(&r.entities) })
            })
            .collect(),
        StatsTable::Meshes => stats
            .meshes
            .iter()
            .take(limit)
            .map(|r| {
                json!({ "mesh": r.mesh, "instances": r.instances, "triangles": r.triangles, "vertices": r.vertices,
                        "materials": r.materials, "triangles_total": r.triangles_total, "error": r.error,
                        "entities": ids(&r.entities) })
            })
            .collect(),
        StatsTable::Lights => stats
            .lights
            .iter()
            .take(limit)
            .map(|r| {
                json!({ "entity": r.entity.to_bits(), "name": r.name, "kind": r.kind, "shadows": r.shadows,
                        "shadow_views": r.shadow_views, "intensity": r.intensity, "reach": r.reach })
            })
            .collect(),
        StatsTable::Entities => stats
            .entities
            .iter()
            .take(limit)
            .map(|r| {
                json!({ "entity": r.entity.to_bits(), "name": r.name, "components": r.components,
                        "children": r.children, "triangles": r.triangles, "light": r.light })
            })
            .collect(),
    };
    Value::Array(rows)
}

fn scope_param(params: &Value) -> Result<StatsScope, RpcError> {
    match params.get("scope") {
        None | Some(Value::Null) => Ok(StatsScope::All),
        Some(Value::String(s)) => StatsScope::parse(s).ok_or_else(|| bad_name("scope", s)),
        Some(_) => Err(RpcError::invalid_params(
            "`scope` must be \"selection\", \"level\" or \"all\"",
        )),
    }
}

fn table_param(params: &Value, required: bool) -> Result<Option<StatsTable>, RpcError> {
    match params.get("table") {
        None | Some(Value::Null) if !required => Ok(None),
        Some(Value::String(s)) => StatsTable::parse(s).map(Some).ok_or_else(|| bad_name("table", s)),
        _ => Err(RpcError::invalid_params(
            "`table` must be \"textures\", \"meshes\", \"lights\" or \"entities\"",
        )),
    }
}

fn bad_name(key: &str, got: &str) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "scene_stats_unknown_name",
        format!("unknown {key} {got:?}"),
        "scope: selection, level or all; table: textures, meshes, lights or entities",
    )
}

fn opt_bool(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(RpcError::invalid_params(format!("`{key}` must be a boolean"))),
    }
}

/// `editor.scene_stats`.
fn scene_stats(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let scope = scope_param(params)?;
    let only = table_param(params, false)?;
    let limit = match params.get("limit") {
        None | Some(Value::Null) => ROWS_DEFAULT,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| RpcError::invalid_params("`limit` must be a whole number"))?,
    };
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let force = opt_bool(params, "refresh")?.unwrap_or(false);
    let open = opt_bool(params, "open")?;
    let stats = refresh(world, scope, force);
    if let Some(open) = open {
        let mut panel = world.resource_mut::<SceneStatsPanel>();
        panel.open = open;
        panel.scope = scope;
        if let Some(t) = only {
            panel.table = t;
        }
    }
    let t = &stats.totals;
    let mut out = json!({
        "scope": scope.name(),
        "open": world.get_resource::<SceneStatsPanel>().is_some_and(|p| p.open),
        "totals": {
            "textures": t.textures, "texture_bytes": t.texture_bytes, "meshes": t.meshes,
            "instances": t.instances, "triangles": t.triangles, "lights": t.lights,
            "shadowed_lights": t.shadowed_lights, "shadow_views": t.shadow_views,
            "entities": t.entities, "components": t.components,
        },
    });
    for table in StatsTable::ALL {
        if only.is_none_or(|o| o == table) {
            out[table.name()] = table_json(&stats, table, limit);
        }
    }
    Ok(out)
}

/// `editor.scene_stats_select`.
fn scene_stats_select(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let scope = scope_param(params)?;
    let table = table_param(params, true)?.unwrap_or_default();
    let row = params
        .get("row")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::invalid_params("`row` is required: a row index from editor.scene_stats"))?;
    let stats = refresh(world, scope, false);
    let selected = usize::try_from(row)
        .ok()
        .and_then(|row| select_row(world, &stats, table, row))
        .ok_or_else(|| {
            RpcError::new(
                INVALID_PARAMS,
                "scene_stats_row_out_of_range",
                format!(
                    "the {} table of scope {} has {} rows",
                    table.name(),
                    scope.name(),
                    stats.len(table)
                ),
                "rows are numbered from 0 in editor.scene_stats order (heaviest first)",
            )
        })?;
    Ok(json!({ "selected": selected.len(), "entities": ids(&selected) }))
}

const P_SCOPE: ParamSchema = ParamSchema {
    name: "scope",
    kind: "string",
    required: false,
    description: "\"selection\", \"level\" (the current level's entities) or \"all\" (default).",
};

/// The `editor.scene_stats` and `editor.scene_stats_select` methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.scene_stats",
                tool: "scene_stats",
                description: "Scene statistics of a scope: textures (estimated bytes), meshes (triangles × instances), lights (shadow views per frame) and entities (components, children, triangles), each table heaviest first, with totals. `open` shows or hides the Scene Statistics window. Unknown scope or table: `scene_stats_unknown_name`.",
                params: &[
                    P_SCOPE,
                    ParamSchema {
                        name: "table",
                        kind: "string",
                        required: false,
                        description: "Answer only this table: \"textures\", \"meshes\", \"lights\" or \"entities\".",
                    },
                    ParamSchema {
                        name: "limit",
                        kind: "integer",
                        required: false,
                        description: "Rows per table (default 100); totals always cover every row.",
                    },
                    ParamSchema {
                        name: "refresh",
                        kind: "boolean",
                        required: false,
                        description: "Measure again even when the scene did not change.",
                    },
                    ParamSchema {
                        name: "open",
                        kind: "boolean",
                        required: false,
                        description: "Open (true) or close (false) the window on this scope and table.",
                    },
                ],
                result: "{ scope, open, totals: { textures, texture_bytes, meshes, instances, triangles, lights, shadowed_lights, shadow_views, entities, components }, textures?: [{ model, image, slots, width, height, format, mips, bytes, instances, entities }], meshes?: [{ mesh, instances, triangles, vertices, materials, triangles_total, error, entities }], lights?: [{ entity, name, kind, shadows, shadow_views, intensity, reach }], entities?: [{ entity, name, components, children, triangles, light }] }",
                mutating: false,
                permission: Permission::Read,
            },
            scene_stats as Handler,
        ),
        (
            MethodSchema {
                name: "editor.scene_stats_select",
                tool: "scene_stats_select",
                description: "Select a statistics row's entities, as a click on the row does: a light or entity row selects that entity, a mesh or texture row every entity drawing the model. Selection is view state (no undo entry). A row past the table: `scene_stats_row_out_of_range`.",
                params: &[
                    P_SCOPE,
                    ParamSchema {
                        name: "table",
                        kind: "string",
                        required: true,
                        description: "\"textures\", \"meshes\", \"lights\" or \"entities\".",
                    },
                    ParamSchema {
                        name: "row",
                        kind: "integer",
                        required: true,
                        description: "Row index in editor.scene_stats order (0 is the heaviest).",
                    },
                ],
                result: "{ selected, entities }",
                mutating: true,
                permission: Permission::EditScene,
            },
            scene_stats_select as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests;
