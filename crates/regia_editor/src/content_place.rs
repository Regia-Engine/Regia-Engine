// SPDX-License-Identifier: MPL-2.0
//! Placing and replacing with the Content Browser's asset, and the modifier choices of a content
//! drop (`docs/specs/19-editor.md`, "Place, replace and drop modifiers"; ADR-14938).
//!
//! - **Place at the click.** A right click on a viewport pane opens a menu whose Place entry
//!   spawns the asset selected in the Content Browser at the clicked surface point: the mesh under
//!   the click, else the terrain, else the pane's orbit-target depth, the same aim a drop uses.
//! - **Replace.** Each selected entity is swapped for a new instance of that asset in one undo
//!   step. The new entity keeps the old one's guid, local transform, parent, sibling place, level
//!   and Outliner folder; the old entity's children move under it. References other entities held
//!   to entities the swap removed (the old prefab instance's members) are reported.
//! - **Drop modifiers.** Shift parents a dropped asset under the primary selection (the default
//!   stays the level root). Alt sets a dropped material on every mesh of the hit object instead of
//!   the hit mesh. A dropped texture offers to make a material from it. A hint line at the bottom
//!   of the hovered pane names the choice a release makes.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::id::Guid;
use regia_core::math::{Affine3A, Vec2, Vec3};
use regia_ecs::prelude::*;
use regia_ecs::reflect::PartialReflect;
use regia_render::MeshSource;
use regia_scene::components::EditorFolder;
use regia_scene::level::LevelMember;
use regia_scene::prefab::PrefabLink;
use regia_scene::prelude::{EntityGuid, PrefabInstance, Transform};
use serde_json::{Value, json};

use crate::command::{
    CommandGroup, DespawnEntities, EditorCommand, Reparent, SetProperty, SpawnEntities, SpawnedRoots,
};
use crate::content::{ViewportDropAim, drop_position, file_stem_name, is_material_path, is_sound_path};
use crate::data_panels::{PanelError, opt_bool, str_param};
use crate::dnd::{ContentDrag, ContentKind, kind_of_path};
use crate::level_io::OpenLevel;
use crate::selection::Selection;
use crate::viewport_agent::Handler;

const HINT: &str = "see book/agents/content-browser.md#place-and-replace";

/// The modifier choices of a Content Browser drop over a viewport pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DropChoice {
    /// Shift: parent a placed asset under the primary selection instead of the level root.
    pub under_selection: bool,
    /// Alt: set a dropped material on every mesh of the hit object instead of the hit mesh.
    pub whole_object: bool,
}

impl DropChoice {
    /// The choice the held modifiers make.
    #[must_use]
    pub fn from_modifiers(modifiers: egui::Modifiers) -> Self {
        Self {
            under_selection: modifiers.shift,
            whole_object: modifiers.alt,
        }
    }
}

/// Whether a drop of `path` spawns an entity (a mesh, a prefab or a sound).
fn places(kind: ContentKind, path: &str) -> bool {
    match kind {
        ContentKind::Mesh | ContentKind::Prefab => true,
        ContentKind::Other => is_sound_path(path),
        ContentKind::Level => false,
    }
}

/// Whether `path` is a texture source a drop can make a material from.
fn is_texture_path(path: &str) -> bool {
    regia_asset_pipeline::texture_lint::is_texture_path(path)
}

/// The primary selected entity, when it is alive.
fn primary_selection(world: &World) -> Option<Entity> {
    world
        .get_resource::<Selection>()?
        .primary()
        .filter(|entity| world.get_entity(*entity).is_ok())
}

/// The hint line a drag of `path` shows with `choice` held: what a release does and which
/// modifier changes it. `None` for an asset a drop does nothing with.
#[must_use]
pub fn drop_hint(path: &str, kind: ContentKind, choice: DropChoice, has_selection: bool) -> Option<String> {
    if kind == ContentKind::Level {
        return Some(tr!("ed-content-place-hint-level", "Release to open this level"));
    }
    if places(kind, path) {
        return Some(match (choice.under_selection, has_selection) {
            (true, true) => tr!("ed-content-place-hint-under", "Place under the selected entity"),
            (true, false) => tr!(
                "ed-content-place-hint-under-none",
                "Place at the level root: nothing is selected to parent under"
            ),
            (false, _) => tr!(
                "ed-content-place-hint-root",
                "Place at the level root · Shift: under the selected entity"
            ),
        });
    }
    if is_material_path(path) {
        return Some(if choice.whole_object {
            tr!(
                "ed-content-place-hint-material-whole",
                "Set this material on every mesh of the object"
            )
        } else {
            tr!(
                "ed-content-place-hint-material-one",
                "Set this material on this mesh · Alt: every mesh of the object"
            )
        });
    }
    if is_texture_path(path) {
        return Some(tr!(
            "ed-content-place-hint-texture",
            "Release to make a material from this texture"
        ));
    }
    None
}

/// Draws the hint line at the bottom of the pane `rect` while a Content Browser drag is over
/// it. Text and fill come from the theme's visuals; the font follows the UI scale.
pub fn hint_ui(ui: &egui::Ui, world: &World, rect: egui::Rect) {
    let _span = tracing::info_span!(target: "regia_editor", "drop_hint").entered();
    let Some(drag) = egui::DragAndDrop::payload::<ContentDrag>(ui.ctx()) else {
        return;
    };
    let choice = DropChoice::from_modifiers(ui.input(|i| i.modifiers));
    let Some(text) = drop_hint(&drag.path, drag.kind, choice, primary_selection(world).is_some()) else {
        return;
    };
    let painter = ui.painter_at(rect);
    let visuals = ui.visuals();
    let color = visuals.strong_text_color();
    let font = egui::TextStyle::Body.resolve(ui.style());
    let galley = painter.layout_no_wrap(text, font, color);
    let pad = ui.spacing().button_padding;
    let size = galley.size() + pad * 2.0;
    let min = egui::pos2(rect.center().x - size.x * 0.5, rect.bottom() - size.y - pad.y);
    painter.rect_filled(
        egui::Rect::from_min_size(min, size),
        visuals.widgets.noninteractive.corner_radius,
        visuals.extreme_bg_color,
    );
    painter.galley(min + pad, galley, color);
}

/// [`crate::content::apply_content_drop`] with the drop's modifier choices: Shift places under
/// the primary selection, Alt puts a material on the whole hit object, and a texture opens the
/// make-a-material offer ([`TextureMaterialOffer`]). Without a modifier that changes anything,
/// the drop is the plain one. Returns the status-bar line.
pub fn apply_content_drop_with(
    world: &mut World,
    open: &mut OpenLevel,
    project_root: &Path,
    path: &str,
    kind: ContentKind,
    choice: DropChoice,
) -> String {
    if places(kind, path)
        && choice.under_selection
        && let Some(parent) = primary_selection(world)
    {
        let at = drop_position(world).0;
        return match place_asset(world, project_root, path, at, Some(parent)) {
            Ok(entity) => tr!(
                "ed-content-place-placed-under",
                "Placed { $name } under { $parent }",
                name = entity_name(world, entity),
                parent = entity_name(world, parent)
            ),
            Err(err) => err.message,
        };
    }
    if kind == ContentKind::Other && is_material_path(path) && choice.whole_object {
        return match assign_material_at_aim(world, path, true) {
            Ok(count) => tr!(
                "ed-content-place-material-set",
                "Set { $path } on the object's meshes ({ $count })",
                path = path,
                count = count
            ),
            Err(err) => err.message,
        };
    }
    if kind == ContentKind::Other && is_texture_path(path) {
        let target = drop_position(world).1.map(Entity::to_bits);
        world.insert_resource(TextureMaterialOffer {
            texture: path.to_string(),
            target,
            whole_object: choice.whole_object,
            at: [0.0, 0.0],
            last_frame: u64::MAX,
        });
        return tr!(
            "ed-content-place-texture-offer",
            "Make a material from { $path }?",
            path = path
        );
    }
    crate::content::apply_content_drop(world, open, project_root, path, kind)
}

fn entity_name(world: &World, entity: Entity) -> String {
    world
        .get::<regia_scene::prelude::Name>(entity)
        .map_or_else(|| format!("{entity}"), |name| name.as_str().to_string())
}

/// The world affine of `entity`, composed from the local transforms up its parent chain (the
/// propagated global transform can be a frame behind an edit).
fn world_affine(world: &World, entity: Entity) -> Affine3A {
    let mut affine = Affine3A::IDENTITY;
    let mut current = Some(entity);
    // A parent chain longer than this is a cycle; stop rather than loop.
    for _ in 0..4096 {
        let Some(at) = current else { break };
        if let Some(transform) = world.get::<Transform>(at) {
            affine = transform.compute_affine() * affine;
        }
        current = world.get::<ChildOf>(at).map(ChildOf::parent);
    }
    affine
}

fn not_placeable(path: &str) -> PanelError {
    PanelError::new(
        "place_not_placeable",
        tr!(
            "ed-content-place-not-placeable",
            "{ $path } is not a mesh, prefab or sound, so it cannot be placed.",
            path = path
        ),
    )
}

fn spawn_failed(detail: impl std::fmt::Display) -> PanelError {
    PanelError::new(
        "place_spawn_failed",
        tr!(
            "ed-content-place-spawn-failed",
            "Could not create the entity. { $detail }",
            detail = detail.to_string()
        ),
    )
}

/// The spawn command for a mesh or sound asset with guid `guid` at local `transform`.
fn spawn_command(
    world: &World,
    path: &str,
    full: &Path,
    guid: Guid,
    transform: Transform,
) -> Result<SpawnEntities, PanelError> {
    let command = match kind_of_path(path) {
        ContentKind::Mesh => crate::content::mesh_spawn_command(
            world,
            guid,
            &file_stem_name(path, "Mesh"),
            transform,
            path,
            full,
        ),
        ContentKind::Other if is_sound_path(path) => {
            crate::content::sound_spawn_command(world, guid, &file_stem_name(path, "Sound"), transform, path)
        }
        _ => return Err(not_placeable(path)),
    };
    command.map_err(spawn_failed)
}

/// The project file of `path`, refused when the asset is missing or not placeable.
fn placeable_file(project_root: &Path, path: &str) -> Result<std::path::PathBuf, PanelError> {
    if !places(kind_of_path(path), path) {
        return Err(not_placeable(path));
    }
    let full = project_root.join(path);
    if !full.is_file() {
        return Err(PanelError::new(
            "place_asset_not_found",
            tr!(
                "ed-content-place-asset-not-found",
                "The asset { $path } is unavailable.",
                path = path
            ),
        ));
    }
    Ok(full)
}

/// Spawns the mesh, prefab or sound at `path` as one undo step. Under `parent` its local
/// transform puts the world point `at` in the parent's space and it joins the parent's level.
/// Without one it lands at the level root of the active level, and the stored translation is
/// `at` in that level's file meters.
///
/// # Errors
/// `place_not_placeable`, `place_asset_not_found` or `place_spawn_failed`.
pub fn place_asset(
    world: &mut World,
    project_root: &Path,
    path: &str,
    at: Vec3,
    parent: Option<Entity>,
) -> Result<Entity, PanelError> {
    let _span = tracing::info_span!(target: "regia_editor", "place_asset").entered();
    let full = placeable_file(project_root, path)?;
    let parent = parent.filter(|parent| world.get_entity(*parent).is_ok());
    let placed = Transform::from_translation(at);
    let local = match parent {
        Some(parent) => {
            Transform::from_affine(world_affine(world, parent).inverse() * placed.compute_affine())
        }
        None => Transform::from_translation(crate::level_io::file_meters_of_viewport_point(world, at)),
    };
    let level = match parent {
        Some(parent) => world.get::<LevelMember>(parent).map(LevelMember::level),
        None => crate::level_io::spawn_target_level(world),
    };
    if kind_of_path(path) == ContentKind::Prefab {
        let root =
            crate::content::spawn_prefab_instance(world, &full, local, Guid::new_random(), level, parent)
                .map_err(spawn_failed)?;
        let mut command = SpawnedRoots {
            entities: vec![root.to_bits()],
            snapshot: None,
        };
        command.apply_or_unwind(world);
        crate::undo_agent::push_discrete(world, Box::new(command));
        return Ok(root);
    }
    let guid = Guid::new_random();
    let mut command = spawn_command(world, path, &full, guid, local)?;
    command.try_apply_in_level(world, level).map_err(spawn_failed)?;
    let entity = entity_of_guid(world, guid).ok_or_else(|| spawn_failed(path))?;
    // The undo entry's revert records the parent and sibling place, so a redo restores both.
    if let Some(parent) = parent {
        world.entity_mut(entity).insert(ChildOf(parent));
    }
    crate::undo_agent::push_discrete(world, Box::new(command));
    crate::mesh_source::resolve_mesh_sources(world);
    Ok(entity)
}

fn entity_of_guid(world: &mut World, guid: Guid) -> Option<Entity> {
    world
        .query::<(Entity, &EntityGuid)>()
        .iter(world)
        .find_map(|(entity, id)| (id.0 == guid).then_some(entity))
}

/// The object a hit mesh belongs to: the nearest prefab instance at or above it, else the root
/// of its hierarchy.
fn object_root(world: &World, hit: Entity) -> Entity {
    let mut current = hit;
    for _ in 0..4096 {
        if world.get::<PrefabInstance>(current).is_some() {
            return current;
        }
        match world.get::<ChildOf>(current) {
            Some(parent) => current = parent.parent(),
            None => return current,
        }
    }
    current
}

/// `root` and every entity below it, depth first.
fn subtree(world: &World, root: Entity) -> Vec<Entity> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(entity) = stack.pop() {
        out.push(entity);
        if let Some(children) = world.get::<Children>(entity) {
            let children: &[Entity] = children;
            stack.extend(children.iter().rev());
        }
    }
    out
}

/// The meshes a material dropped on `hit` goes on: `hit` itself, or with `whole_object` every
/// mesh of the object it belongs to.
fn material_targets(world: &World, hit: Entity, whole_object: bool) -> Vec<Entity> {
    if !whole_object {
        return vec![hit];
    }
    subtree(world, object_root(world, hit))
        .into_iter()
        .filter(|entity| world.get::<MeshSource>(*entity).is_some())
        .collect()
}

/// Sets `MeshSource.material` to `material` on each of `targets` as one undo step. Returns how
/// many meshes changed.
fn assign_material(world: &mut World, material: &str, targets: &[Entity]) -> Result<usize, PanelError> {
    let mut group = CommandGroup::new(tr!("ed-content-place-set-material-group", "Set material"));
    for entity in targets {
        if world
            .get::<MeshSource>(*entity)
            .is_none_or(|source| source.material == material)
        {
            continue;
        }
        let value: Box<dyn PartialReflect> = Box::new(material.to_string());
        let command =
            SetProperty::capture(world, *entity, "MeshSource", "material", value).map_err(|err| {
                group.revert(world);
                PanelError::new(
                    "place_assign_failed",
                    tr!(
                        "ed-content-place-assign-failed",
                        "Could not set the material. { $detail }",
                        detail = err.to_string()
                    ),
                )
            })?;
        crate::command::apply_next(world, &mut group.commands, Box::new(command));
    }
    let count = group.commands.len();
    if count > 0 {
        crate::undo_agent::push_discrete(world, Box::new(group));
        crate::mesh_source::resolve_mesh_sources(world);
    }
    Ok(count)
}

fn no_mesh_hit(path: &str) -> PanelError {
    PanelError::new(
        "place_no_mesh",
        tr!(
            "ed-content-place-no-mesh",
            "No mesh is under the cursor for { $path }.",
            path = path
        ),
    )
}

/// Sets the material `path` on the mesh under the current [`ViewportDropAim`] (or, with
/// `whole_object`, on every mesh of its object) as one undo step.
fn assign_material_at_aim(world: &mut World, path: &str, whole_object: bool) -> Result<usize, PanelError> {
    let (_, hit) = drop_position(world);
    let hit = hit.ok_or_else(|| no_mesh_hit(path))?;
    let targets = material_targets(world, hit, whole_object);
    assign_material(world, path, &targets)
}

/// A texture released over a viewport pane, waiting for the user to accept making a material
/// from it (view state: nothing is written until the offer is accepted).
#[derive(Resource, Clone, Debug, PartialEq)]
pub struct TextureMaterialOffer {
    /// The dropped texture, project-relative (`assets/...`).
    pub texture: String,
    /// The mesh under the drop (entity bits), which gets the new material.
    pub target: Option<u64>,
    /// Whether the material goes on every mesh of the target's object.
    pub whole_object: bool,
    /// Screen position of the offer (the release point).
    pub at: [f32; 2],
    /// The egui frame whose keys the offer last read.
    last_frame: u64,
}

/// What accepting a texture's material offer did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MadeMaterial {
    /// The new material, project-relative.
    pub material: String,
    /// How many meshes got it (one undo step).
    pub assigned: usize,
}

/// Makes `<folder>/<stem>.material.ron` (a free name) beside `texture` with the texture as its
/// base color map, then sets it on `target` (or its whole object) as one undo step. Writing the
/// material file is an asset operation, not a level edit, and stays on disk after an undo.
///
/// # Errors
/// `place_material_failed` when the material cannot be written; `place_assign_failed`.
pub fn make_material_from_texture(
    world: &mut World,
    project_root: &Path,
    texture: &str,
    target: Option<Entity>,
    whole_object: bool,
) -> Result<MadeMaterial, PanelError> {
    let failed = |detail: String| {
        PanelError::new(
            "place_material_failed",
            tr!(
                "ed-content-place-material-failed",
                "Could not make the material. { $detail }",
                detail = detail
            ),
        )
    };
    let texture_path = Path::new(texture);
    let folder = texture_path
        .parent()
        .and_then(Path::to_str)
        .filter(|folder| !folder.is_empty())
        .unwrap_or("assets")
        .to_string();
    let stem = file_stem_name(texture, "material");
    let candidate = |n: usize| {
        if n == 0 {
            format!("{folder}/{stem}.material.ron")
        } else {
            format!("{folder}/{stem}_{n}.material.ron")
        }
    };
    let rel = (0..10_000)
        .map(candidate)
        .find(|rel| !project_root.join(rel).exists())
        .ok_or_else(|| failed(format!("no free name for {stem}.material.ron")))?;
    let rel = crate::content::create_asset(project_root, crate::content::NewAssetKind::Material, &rel)
        .map_err(failed)?;
    let full = project_root.join(&rel);
    let bytes = regia_agent::confined_fs::read(&full).map_err(|err| failed(err.to_string()))?;
    let mut material =
        regia_asset::MaterialAssetRon::from_ron(&bytes).map_err(|err| failed(err.to_string()))?;
    // Texture slots name paths under `assets/`.
    let slot = texture.strip_prefix("assets/").unwrap_or(texture).to_string();
    material.base.base_color_map = Some(regia_asset::TextureSlot::Path(slot));
    let text = material.to_ron_string().map_err(|err| failed(err.to_string()))?;
    regia_agent::confined_fs::write(&full, text).map_err(|err| failed(err.to_string()))?;
    let assigned = match target.filter(|entity| world.get_entity(*entity).is_ok()) {
        Some(target) => {
            let targets = material_targets(world, target, whole_object);
            assign_material(world, &rel, &targets)?
        }
        None => 0,
    };
    Ok(MadeMaterial {
        material: rel,
        assigned,
    })
}

/// One entity a replace swapped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replaced {
    /// The removed entity (bits).
    pub old: u64,
    /// The entity that took its place (bits).
    pub new: u64,
    /// The guid of the new entity.
    pub guid: Guid,
    /// Whether the new entity kept the old one's guid.
    pub guid_kept: bool,
}

/// A reference a replace broke: a component of a live entity names a guid the replace removed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokenRef {
    /// The entity holding the reference (bits).
    pub entity: u64,
    /// Its name.
    pub name: Option<String>,
    /// The component type path holding it.
    pub component: String,
    /// The guid it names, which no live entity has now.
    pub guid: Guid,
}

/// What [`replace_with_asset`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplaceReport {
    /// The swaps, in selection order.
    pub replaced: Vec<Replaced>,
    /// References to removed entities that live entities still hold.
    pub broken: Vec<BrokenRef>,
}

/// The children of `root` that move to its replacement: the first entities below it that are
/// not members of its prefab instance (a member goes with the instance).
fn movable_children(world: &World, root: Entity) -> Vec<Entity> {
    let mut out = Vec::new();
    let mut stack: Vec<Entity> = world
        .get::<Children>(root)
        .map(|children| {
            let children: &[Entity] = children;
            children.iter().rev().copied().collect()
        })
        .unwrap_or_default();
    while let Some(entity) = stack.pop() {
        if world.get::<PrefabLink>(entity).is_some() {
            if let Some(children) = world.get::<Children>(entity) {
                let children: &[Entity] = children;
                stack.extend(children.iter().rev());
            }
        } else if world.get::<EntityGuid>(entity).is_some() {
            out.push(entity);
        }
    }
    out
}

/// Replaces each of `entities` with a new instance of the mesh, prefab or sound at `path`, as
/// one undo step. The new entity keeps the old one's guid, local transform, parent, sibling
/// place, level and Outliner folder, and the old entity's own children move under it. An entity
/// below another listed one is replaced with that one. The new entities become the selection.
///
/// # Errors
/// `replace_no_selection` when no listed entity can be replaced, `replace_prefab_member` for a
/// member of a prefab instance, the [`place_asset`] path errors, `place_spawn_failed` (then
/// nothing changed).
pub fn replace_with_asset(
    world: &mut World,
    project_root: &Path,
    path: &str,
    entities: &[Entity],
) -> Result<ReplaceReport, PanelError> {
    let _span = tracing::info_span!(target: "regia_editor", "replace_with_asset").entered();
    let full = placeable_file(project_root, path)?;
    let listed: HashSet<Entity> = entities
        .iter()
        .copied()
        .filter(|entity| world.get_entity(*entity).is_ok())
        .collect();
    let below_listed = |entity: Entity| {
        let mut current = world.get::<ChildOf>(entity).map(ChildOf::parent);
        while let Some(parent) = current {
            if listed.contains(&parent) {
                return true;
            }
            current = world.get::<ChildOf>(parent).map(ChildOf::parent);
        }
        false
    };
    let mut targets: Vec<Entity> = Vec::new();
    for entity in entities {
        if listed.contains(entity)
            && !targets.contains(entity)
            && world.get::<EntityGuid>(*entity).is_some()
            && !below_listed(*entity)
        {
            targets.push(*entity);
        }
    }
    if targets.is_empty() {
        return Err(PanelError::new(
            "replace_no_selection",
            tr!(
                "ed-content-place-replace-no-selection",
                "Select the entities to replace first."
            ),
        ));
    }
    if let Some(member) = targets.iter().find(|e| world.get::<PrefabLink>(**e).is_some()) {
        return Err(PanelError::new(
            "replace_prefab_member",
            tr!(
                "ed-content-place-replace-prefab-member",
                "{ $name } belongs to a prefab instance; replace the instance instead.",
                name = entity_name(world, *member)
            ),
        ));
    }
    let name = file_stem_name(path, "asset");
    let mut group = CommandGroup::new(tr!(
        "ed-content-place-replace-group",
        "Replace with { $name }",
        name = name.clone()
    ));
    let mut report = ReplaceReport::default();
    let mut removed: HashSet<Guid> = HashSet::new();
    for old in targets {
        match replace_one(world, path, &full, old, &mut group, &mut removed) {
            Ok(replaced) => report.replaced.push(replaced),
            Err(err) => {
                group.revert(world);
                return Err(err);
            }
        }
    }
    crate::undo_agent::push_discrete(world, Box::new(group));
    crate::mesh_source::resolve_mesh_sources(world);
    let new: Vec<Entity> = report
        .replaced
        .iter()
        .filter_map(|r| crate::command::entity_from_bits(r.new))
        .collect();
    world
        .get_resource_or_insert_with::<Selection>(Selection::default)
        .select_only(&new);
    report.broken = broken_refs(world, &removed);
    Ok(report)
}

/// Swaps `old` for a new instance of `path`, pushing the applied commands onto `group`. Notes
/// every guid of the removed subtree in `removed`.
fn replace_one(
    world: &mut World,
    path: &str,
    full: &Path,
    old: Entity,
    group: &mut CommandGroup,
    removed: &mut HashSet<Guid>,
) -> Result<Replaced, PanelError> {
    let guid = world
        .get::<EntityGuid>(old)
        .map(|id| id.0)
        .ok_or_else(|| spawn_failed("the entity has no guid"))?;
    let transform = world.get::<Transform>(old).copied().unwrap_or_default();
    let folder = world.get::<EditorFolder>(old).cloned();
    let level = world
        .get::<LevelMember>(old)
        .map(LevelMember::level)
        .or_else(|| crate::level_io::spawn_target_level(world));
    let children = movable_children(world, old);
    let kept: HashSet<Entity> = children.iter().flat_map(|child| subtree(world, *child)).collect();
    for entity in subtree(world, old) {
        if !kept.contains(&entity)
            && let Some(id) = world.get::<EntityGuid>(entity)
        {
            removed.insert(id.0);
        }
    }
    // The children step out first so the despawn leaves them alive.
    for child in &children {
        let command = Reparent::capture(world, *child, None);
        crate::command::apply_next(world, &mut group.commands, Box::new(command));
    }
    let despawn =
        DespawnEntities::prepared(world, vec![old.to_bits()]).map_err(|err| spawn_failed(err.reason))?;
    crate::command::apply_next(world, &mut group.commands, Box::new(despawn));
    // The replacement spawns with the old guid: the despawn's burial record then gives it the old
    // parent, sibling place and level, and maps the old id to it for earlier undo entries.
    let new = if kind_of_path(path) == ContentKind::Prefab {
        let root = crate::content::spawn_prefab_instance(world, full, transform, guid, level, None)
            .map_err(spawn_failed)?;
        if let Some(folder) = folder {
            world.entity_mut(root).insert(folder);
        }
        crate::command::exhume_guids(world, &[guid]);
        let command = SpawnedRoots {
            entities: vec![root.to_bits()],
            snapshot: None,
        };
        crate::command::apply_next(world, &mut group.commands, Box::new(command));
        root
    } else {
        let mut command = spawn_command(world, path, full, guid, transform)?;
        if let Some(folder) = &folder {
            command = command
                .with_component(world, folder.as_partial_reflect())
                .map_err(spawn_failed)?;
        }
        command.try_apply_in_level(world, level).map_err(spawn_failed)?;
        group.push(Box::new(command));
        entity_of_guid(world, guid).ok_or_else(|| spawn_failed(path))?
    };
    for child in &children {
        let command = Reparent::capture(world, *child, Some(new));
        crate::command::apply_next(world, &mut group.commands, Box::new(command));
    }
    let new_guid = world.get::<EntityGuid>(new).map_or(guid, |id| id.0);
    Ok(Replaced {
        old: old.to_bits(),
        new: new.to_bits(),
        guid: new_guid,
        guid_kept: new_guid == guid,
    })
}

/// Whether `text` holds `needle` with no hex digit or dash on either side (a whole guid or
/// integer, not part of a longer one).
fn holds_token(text: &str, needle: &str) -> bool {
    let token = |c: char| c.is_ascii_hexdigit() || c == '-';
    text.match_indices(needle).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + needle.len()..].chars().next();
        !before.is_some_and(token) && !after.is_some_and(token)
    })
}

/// The references live entities hold to guids of `removed` that no live entity has now. A
/// reference is a component value naming the guid in its text form or as its integer.
fn broken_refs(world: &mut World, removed: &HashSet<Guid>) -> Vec<BrokenRef> {
    let live: HashMap<Guid, Entity> = world
        .query::<(Entity, &EntityGuid)>()
        .iter(world)
        .map(|(entity, guid)| (guid.0, entity))
        .collect();
    let mut gone: Vec<Guid> = removed
        .iter()
        .copied()
        .filter(|guid| !live.contains_key(guid))
        .collect();
    if gone.is_empty() {
        return Vec::new();
    }
    gone.sort();
    let needles: Vec<(Guid, String, String)> = gone
        .iter()
        .map(|guid| (*guid, guid.to_string(), guid.0.to_string()))
        .collect();
    let filter = regia_scene::spawn::SnapshotFilter {
        level: None,
        resources: Vec::new(),
    };
    let Ok(file) = regia_scene::prelude::snapshot_scene(world, &filter) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut stack: Vec<&regia_scene::prelude::SceneEntity> = file.entities.iter().rev().collect();
    while let Some(record) = stack.pop() {
        for (component, raw) in &record.components {
            let text = raw.get_ron();
            for (guid, dashed, integer) in &needles {
                if holds_token(text, dashed) || holds_token(text, integer) {
                    out.push(BrokenRef {
                        entity: live.get(&record.guid).map_or(0, |entity| entity.to_bits()),
                        name: record.name.clone(),
                        component: component.clone(),
                        guid: *guid,
                    });
                }
            }
        }
        if let Some(instance) = &record.prefab_instance {
            stack.extend(instance.added_children.iter().rev());
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// The viewport's place menu and the texture offer

/// The menu a right click on a viewport pane opens: place the Content Browser's asset at the
/// clicked point, or replace the selection with it.
#[derive(Resource, Clone)]
pub struct PlaceMenu {
    /// Screen position of the menu (the click).
    pub at: [f32; 2],
    /// The ray through the clicked pixel.
    pub aim: ViewportDropAim,
    /// The egui frame whose keys the menu last read.
    last_frame: u64,
}

/// Opens the place menu at the screen point `at`, aiming along `aim`.
pub fn open_place_menu(world: &mut World, at: egui::Pos2, aim: ViewportDropAim) {
    world.remove_resource::<TextureMaterialOffer>();
    world.insert_resource(PlaceMenu {
        at: [at.x, at.y],
        aim,
        last_frame: u64::MAX,
    });
}

/// The Content Browser's single selected asset.
#[must_use]
pub fn selected_asset(world: &World) -> Option<String> {
    let [path] = world
        .get_resource::<crate::content_actions::ContentSelection>()?
        .paths()
    else {
        return None;
    };
    Some(path.clone())
}

/// Places `path` where `aim` hits (mesh, terrain, then target depth), as one undo step.
///
/// # Errors
/// As [`place_asset`].
pub fn place_at_aim(
    world: &mut World,
    project_root: &Path,
    path: &str,
    aim: ViewportDropAim,
    parent: Option<Entity>,
) -> Result<(Entity, Vec3), PanelError> {
    let previous = world.remove_resource::<ViewportDropAim>();
    world.insert_resource(aim);
    crate::mesh_source::resolve_mesh_sources(world);
    let at = drop_position(world).0;
    match previous {
        Some(previous) => world.insert_resource(previous),
        None => {
            world.remove_resource::<ViewportDropAim>();
        }
    }
    place_asset(world, project_root, path, at, parent).map(|entity| (entity, at))
}

/// Whether Escape was pressed this frame (read once per egui frame: the UI runs twice).
fn escape_once(ctx: &egui::Context, last_frame: &mut u64) -> bool {
    let frame = ctx.cumulative_frame_nr();
    if *last_frame == frame {
        return false;
    }
    *last_frame = frame;
    ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
}

/// Draws the open place menu and texture offer and runs their entries. Returns a status-bar
/// line when an entry ran.
pub fn popups_ui(ctx: &egui::Context, world: &mut World) -> Option<String> {
    let toast = place_menu_ui(ctx, world);
    texture_offer_ui(ctx, world).or(toast)
}

enum MenuPick {
    Place,
    Replace,
    Close,
}

fn place_menu_ui(ctx: &egui::Context, world: &mut World) -> Option<String> {
    let mut menu = world.get_resource::<PlaceMenu>()?.clone();
    if escape_once(ctx, &mut menu.last_frame) {
        world.remove_resource::<PlaceMenu>();
        return None;
    }
    world.insert_resource(menu.clone());
    let asset = selected_asset(world).filter(|path| places(kind_of_path(path), path));
    let has_selection = world
        .get_resource::<Selection>()
        .is_some_and(|selection| !selection.entities().is_empty());
    let mut pick = None;
    let area = egui::Area::new(egui::Id::new("content-place-menu"))
        .order(egui::Order::Foreground)
        .fixed_pos(egui::pos2(menu.at[0], menu.at[1]))
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                let name = asset.as_deref().map(|path| file_stem_name(path, "asset"));
                let place_text = name.as_ref().map_or_else(
                    || {
                        tr!(
                            "ed-content-place-here-none",
                            "Place here (select a mesh, prefab or sound)"
                        )
                    },
                    |name| tr!("ed-content-place-here", "Place { $name } here", name = name),
                );
                let place = crate::agent_parity::action_enabled(
                    ui,
                    asset.is_some(),
                    &crate::agent_parity::CONTENT_PLACE_AT_CLICK,
                    Some(place_text),
                );
                if !ui.ctx().memory(|m| m.focused().is_some()) {
                    place.request_focus();
                }
                if place.clicked() {
                    pick = Some(MenuPick::Place);
                }
                let replace_text = name.as_ref().map_or_else(
                    || tr!("ed-content-place-replace-selected-none", "Replace selected"),
                    |name| {
                        tr!(
                            "ed-content-place-replace-selected",
                            "Replace selected with { $name }",
                            name = name
                        )
                    },
                );
                if crate::agent_parity::action_enabled(
                    ui,
                    asset.is_some() && has_selection,
                    &crate::agent_parity::CONTENT_REPLACE_SELECTED,
                    Some(replace_text),
                )
                .clicked()
                {
                    pick = Some(MenuPick::Replace);
                }
            });
        });
    if pick.is_none()
        && ctx.input(|i| i.pointer.any_pressed())
        && ctx
            .input(|i| i.pointer.interact_pos())
            .is_some_and(|p| !area.response.rect.contains(p))
    {
        pick = Some(MenuPick::Close);
    }
    let pick = pick?;
    world.remove_resource::<PlaceMenu>();
    let root = crate::mesh_source::project_root(world)?;
    let path = asset?;
    let result = match pick {
        MenuPick::Close => return None,
        MenuPick::Place => place_at_aim(world, &root, &path, menu.aim, None).map(|(entity, _)| {
            tr!(
                "ed-content-place-placed",
                "Placed { $name }",
                name = entity_name(world, entity)
            )
        }),
        MenuPick::Replace => {
            let selected: Vec<Entity> = world
                .get_resource::<Selection>()
                .map(|selection| selection.entities().to_vec())
                .unwrap_or_default();
            replace_with_asset(world, &root, &path, &selected).map(|report| replace_toast(&report))
        }
    };
    Some(result.unwrap_or_else(|err| err.message))
}

fn replace_toast(report: &ReplaceReport) -> String {
    if report.broken.is_empty() {
        tr!(
            "ed-content-place-replace-done",
            "Replaced { $count } entities",
            count = report.replaced.len()
        )
    } else {
        tr!(
            "ed-content-place-replace-done-broken",
            "Replaced { $count } entities; { $broken } references now name removed entities",
            count = report.replaced.len(),
            broken = report.broken.len()
        )
    }
}

fn texture_offer_ui(ctx: &egui::Context, world: &mut World) -> Option<String> {
    let mut offer = world.get_resource::<TextureMaterialOffer>()?.clone();
    if escape_once(ctx, &mut offer.last_frame) {
        world.remove_resource::<TextureMaterialOffer>();
        return None;
    }
    world.insert_resource(offer.clone());
    let mut accept = None;
    egui::Area::new(egui::Id::new("content-texture-offer"))
        .order(egui::Order::Foreground)
        .fixed_pos(egui::pos2(offer.at[0], offer.at[1]))
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.label(tr!(
                    "ed-content-place-texture-offer",
                    "Make a material from { $path }?",
                    path = offer.texture.as_str()
                ));
                ui.horizontal(|ui| {
                    let make =
                        crate::agent_parity::action_button(ui, &crate::agent_parity::CONTENT_MAKE_MATERIAL);
                    if !ui.ctx().memory(|m| m.focused().is_some()) {
                        make.request_focus();
                    }
                    if make.clicked() {
                        accept = Some(true);
                    }
                    if crate::agent_parity::action_button(
                        ui,
                        &crate::agent_parity::CONTENT_MAKE_MATERIAL_CANCEL,
                    )
                    .clicked()
                    {
                        accept = Some(false);
                    }
                });
            });
        });
    let accept = accept?;
    world.remove_resource::<TextureMaterialOffer>();
    if !accept {
        return None;
    }
    let root = crate::mesh_source::project_root(world)?;
    let target = offer
        .target
        .and_then(|bits| crate::command::resolve_entity(world, bits));
    Some(
        match make_material_from_texture(world, &root, &offer.texture, target, offer.whole_object) {
            Ok(made) => tr!(
                "ed-content-place-material-made",
                "Made { $path }",
                path = made.material.as_str()
            ),
            Err(err) => err.message,
        },
    )
}

/// Notes the release point of a texture drop, where the offer opens.
pub fn place_offer_at(world: &mut World, at: egui::Pos2) {
    if let Some(mut offer) = world.get_resource_mut::<TextureMaterialOffer>() {
        offer.at = [at.x, at.y];
    }
}

// ---------------------------------------------------------------------------------------------
// Agent surface

fn rpc(err: PanelError) -> RpcError {
    err.rpc(HINT)
}

fn project(world: &World) -> Result<std::path::PathBuf, RpcError> {
    crate::mesh_source::project_root(world).ok_or_else(|| {
        rpc(PanelError::new(
            "place_no_project",
            tr!("ed-content-place-no-project", "Open a project to place assets."),
        ))
    })
}

/// The call's `path`, else the Content Browser's single selected asset; checked to stay inside
/// `assets/`.
fn asset_param(world: &World, root: &Path, params: &Value) -> Result<String, RpcError> {
    let path = match params.get("path") {
        None | Some(Value::Null) => selected_asset(world).ok_or_else(|| {
            rpc(PanelError::new(
                "place_no_asset",
                tr!(
                    "ed-content-place-no-asset",
                    "Select one asset in the Content Browser, or pass path."
                ),
            ))
        })?,
        Some(_) => str_param(params, "path")?.to_string(),
    };
    let full = crate::agent_ext::assets_request_path(root, "path", &path)?;
    let rel = full
        .strip_prefix(root)
        .map_err(|_| RpcError::invalid_params("`path` must be inside the project"))?
        .to_string_lossy()
        .replace('\\', "/");
    Ok(rel)
}

/// Sets [`ViewportDropAim`] to the ray through the call's pane pixel (`x`, `y`, `width`,
/// `height`, `view`; the pane center by default).
fn aim_from_params(world: &World, params: &Value) -> Result<ViewportDropAim, RpcError> {
    let coord = |name: &str, default: f32| {
        params
            .get(name)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .map_or(default, |v| v as f32)
    };
    let request = crate::viewport_agent::pane_request(world, params)?;
    let size = Vec2::new(request.width as f32, request.height as f32);
    let pixel = Vec2::new(coord("x", size.x * 0.5), coord("y", size.y * 0.5));
    let view = crate::views::ViewCamera::of(request.kind, &request.camera);
    let (origin, direction) = view.ray(pixel, size);
    Ok(ViewportDropAim {
        origin,
        direction,
        target_depth: (view.target - origin).dot(direction),
    })
}

fn optional_entity(world: &World, params: &Value, name: &str) -> Result<Option<Entity>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => crate::undo_agent::live_entity(world, params, name).map(Some),
    }
}

fn guid_of(world: &World, entity: Entity) -> Option<String> {
    world.get::<EntityGuid>(entity).map(|id| id.0.to_string())
}

/// `editor.place_asset`.
fn place_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = project(world)?;
    let path = asset_param(world, &root, params)?;
    let aim = aim_from_params(world, params)?;
    let parent = match optional_entity(world, params, "parent")? {
        Some(parent) => Some(parent),
        None if opt_bool(params, "under_selection")?.unwrap_or(false) => primary_selection(world),
        None => None,
    };
    let (entity, at) = place_at_aim(world, &root, &path, aim, parent).map_err(rpc)?;
    Ok(json!({
        "path": path,
        "entity": entity.to_bits(),
        "guid": guid_of(world, entity),
        "name": entity_name(world, entity),
        "position": at.to_array(),
        "parent": parent.map(Entity::to_bits),
    }))
}

/// `editor.replace_with_asset`.
fn replace_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = project(world)?;
    let path = asset_param(world, &root, params)?;
    let entities: Vec<Entity> = match params.get("entities") {
        None | Some(Value::Null) => world
            .get_resource::<Selection>()
            .map(|selection| selection.entities().to_vec())
            .unwrap_or_default(),
        Some(Value::Array(ids)) => {
            let mut out = Vec::new();
            for id in ids {
                let bits = id
                    .as_u64()
                    .ok_or_else(|| RpcError::invalid_params("`entities` must be entity ids"))?;
                out.push(crate::undo_agent::live_entity(
                    world,
                    &json!({ "entity": bits }),
                    "entity",
                )?);
            }
            out
        }
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`entities` must be an array of entity ids",
            ));
        }
    };
    let report = replace_with_asset(world, &root, &path, &entities).map_err(rpc)?;
    Ok(json!({
        "path": path,
        "replaced": report.replaced.iter().map(|r| json!({
            "old": r.old,
            "new": r.new,
            "guid": r.guid.to_string(),
            "guid_kept": r.guid_kept,
        })).collect::<Vec<_>>(),
        "broken_refs": report.broken.iter().map(|b| json!({
            "entity": b.entity,
            "name": b.name,
            "component": b.component,
            "guid": b.guid.to_string(),
        })).collect::<Vec<_>>(),
    }))
}

fn choice_params(params: &Value) -> Result<DropChoice, RpcError> {
    Ok(DropChoice {
        under_selection: opt_bool(params, "under_selection")?.unwrap_or(false),
        whole_object: opt_bool(params, "whole_object")?.unwrap_or(false),
    })
}

/// `editor.drop_asset`.
fn drop_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = project(world)?;
    let path = asset_param(world, &root, params)?;
    let choice = choice_params(params)?;
    let make_material = opt_bool(params, "make_material")?.unwrap_or(false);
    let kind = kind_of_path(&path);
    let hint = drop_hint(&path, kind, choice, primary_selection(world).is_some());
    let aim = aim_from_params(world, params)?;
    world.insert_resource(aim);
    crate::mesh_source::resolve_mesh_sources(world);
    let mut open = world.get_resource::<OpenLevel>().cloned().ok_or_else(|| {
        rpc(PanelError::new(
            "place_no_level",
            tr!("ed-content-place-no-level", "Open a level to drop assets into."),
        ))
    })?;
    let toast = apply_content_drop_with(world, &mut open, &root, &path, kind, choice);
    world.insert_resource(open);
    let mut out = json!({ "path": path, "hint": hint, "toast": toast, "offer": Value::Null });
    if let Some(offer) = world.get_resource::<TextureMaterialOffer>().cloned() {
        if make_material {
            world.remove_resource::<TextureMaterialOffer>();
            let target = offer
                .target
                .and_then(|bits| crate::command::resolve_entity(world, bits));
            let made = make_material_from_texture(world, &root, &offer.texture, target, offer.whole_object)
                .map_err(rpc)?;
            out["material"] = json!(made.material);
            out["assigned"] = json!(made.assigned);
        } else {
            out["offer"] = json!({ "texture": offer.texture, "target": offer.target });
        }
    }
    Ok(out)
}

/// `editor.drop_hint`.
fn hint_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = str_param(params, "path")?;
    let choice = choice_params(params)?;
    let hint = drop_hint(
        path,
        kind_of_path(path),
        choice,
        primary_selection(world).is_some(),
    );
    Ok(json!({ "path": path, "hint": hint }))
}

const P_PATH: ParamSchema = ParamSchema {
    name: "path",
    kind: "string",
    required: false,
    description: "The asset, project-relative (assets/...); default the Content Browser's single selected asset.",
};
const P_X: ParamSchema = ParamSchema {
    name: "x",
    kind: "number",
    required: false,
    description: "Pane pixel x (default the pane center).",
};
const P_Y: ParamSchema = ParamSchema {
    name: "y",
    kind: "number",
    required: false,
    description: "Pane pixel y (default the pane center).",
};
const P_UNDER: ParamSchema = ParamSchema {
    name: "under_selection",
    kind: "boolean",
    required: false,
    description: "Parent under the primary selection (the drop's Shift).",
};
const P_WHOLE: ParamSchema = ParamSchema {
    name: "whole_object",
    kind: "boolean",
    required: false,
    description: "A material goes on every mesh of the hit object (the drop's Alt).",
};

/// The agent methods of place and replace and the drop modifiers.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    use crate::viewport_agent::{P_HEIGHT, P_VIEW, P_WIDTH};
    vec![
        (
            MethodSchema {
                name: "editor.place_asset",
                tool: "place_asset",
                description: "Places a mesh, prefab or sound at the surface point under a pane pixel (the viewport's \
                    right-click Place here): the mesh hit, else the terrain, else the orbit-target depth. One undo \
                    step.",
                params: &[
                    P_PATH,
                    P_X,
                    P_Y,
                    P_WIDTH,
                    P_HEIGHT,
                    P_VIEW,
                    ParamSchema {
                        name: "parent",
                        kind: "integer",
                        required: false,
                        description: "Entity to parent under (default the level root).",
                    },
                    P_UNDER,
                ],
                result: "{ path, entity, guid, name, position, parent }; error codes place_no_project, place_no_asset, \
                    place_not_placeable, place_asset_not_found, place_spawn_failed",
                mutating: true,
                permission: Permission::EditScene,
            },
            place_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.replace_with_asset",
                tool: "replace_with_asset",
                description: "Replaces each entity (default the selection) with a new instance of a mesh, prefab or \
                    sound, keeping its guid, transform, parent, level and folder; its children move to the new \
                    entity. One undo step. Lists references live entities hold to removed entities.",
                params: &[
                    P_PATH,
                    ParamSchema {
                        name: "entities",
                        kind: "array",
                        required: false,
                        description: "Entity ids to replace (default the selection).",
                    },
                ],
                result: "{ path, replaced: [{ old, new, guid, guid_kept }], broken_refs: [{ entity, name, component, \
                    guid }] }; error codes replace_no_selection, replace_prefab_member, place_*",
                mutating: true,
                permission: Permission::EditScene,
            },
            replace_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.drop_asset",
                tool: "drop_asset",
                description: "Drops an asset on a pane pixel as a Content Browser release does, with the drop \
                    modifiers: under_selection (Shift) parents under the selection, whole_object (Alt) sets a \
                    material on every mesh of the hit object, and a texture opens the make-material offer \
                    (make_material: true accepts it). One undo step.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: true,
                        description: "The asset, project-relative (assets/...).",
                    },
                    P_X,
                    P_Y,
                    P_WIDTH,
                    P_HEIGHT,
                    P_VIEW,
                    P_UNDER,
                    P_WHOLE,
                    ParamSchema {
                        name: "make_material",
                        kind: "boolean",
                        required: false,
                        description: "For a texture: make the material and set it on the hit mesh.",
                    },
                ],
                result: "{ path, hint, toast, offer: { texture, target } | null, material?, assigned? }; error codes \
                    place_no_project, place_no_level, place_material_failed, place_assign_failed",
                mutating: true,
                permission: Permission::EditScene,
            },
            drop_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.drop_hint",
                tool: "drop_hint",
                description: "The hint line a Content Browser drag of an asset shows over a pane with the given \
                    modifiers (what a release does).",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: true,
                        description: "The asset, project-relative (assets/...).",
                    },
                    P_UNDER,
                    P_WHOLE,
                ],
                result: "{ path, hint: string | null }",
                mutating: false,
                permission: Permission::Read,
            },
            hint_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests;
