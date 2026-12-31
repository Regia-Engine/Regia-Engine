// SPDX-License-Identifier: MPL-2.0
//! The physics layer matrix editor (`docs/specs/19-editor.md` § 2 "Physics layer matrix editor",
//! `docs/specs/15-physics.md` § 3, ADR-7233): the project's collision layers, the symmetric
//! collision matrix and the query matrix of `config/physics.ron`, edited in a Project Settings
//! section and by `editor.physics_layers_get` / `editor.physics_layers_edit`
//! (`book/agents/physics-layers.md`).
//!
//! Every edit rewrites the file at once in canonical RON ([`LayerFile::to_ron`]; comments are not
//! kept, the file is created when it is missing) and is one undo step. Pairs are written in
//! canonical order: a collision pair with the lower layer index first, then sorted; query pairs
//! sorted by (query layer, seen layer). A batch is all or nothing and is validated the way the
//! runtime builds the table ([`PhysicsLayers::from_file`]), so the file the editor writes is one a
//! game loads unchanged.
//!
//! Colliders store a layer's stable *id* (`CollisionLayer::index`, ADR-10531), so a layer can be
//! renamed freely, and any layer, the middle ones included, can be removed without moving another
//! layer's colliders: ids are never renumbered. A new layer takes one past the highest id in use
//! (the lowest free id once id 31 is taken). Removing a layer is refused with `layer_in_use` while
//! anything in the project names its id ([`layer_uses`]: every saved level, level directory and
//! prefab and variant under `assets/`, prefab instance overrides included; the agent method also checks the
//! open level's unsaved entities).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_physics::{
    Collider, CollisionLayer, LAYER_CONFIG_PATH, LayerEntry, LayerFile, MAX_LAYERS, PhysicsLayers,
};
use regia_scene::prelude::Name;
use serde_json::{Value, json};

use crate::file_swap::FileSwap;

/// The longest layer name the editor accepts.
pub const MAX_LAYER_NAME: usize = 64;

/// One edit of the layer matrix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatrixEdit {
    /// Append a layer (it collides with nothing until a pair is set).
    AddLayer {
        /// The new layer's name.
        name: String,
    },
    /// Remove a layer and every pair that names it; the other layers keep their ids. Refused
    /// with `layer_in_use` while anything in the project names the layer's id.
    RemoveLayer {
        /// The layer's name.
        name: String,
    },
    /// Rename a layer; its pairs follow it.
    RenameLayer {
        /// The current name.
        from: String,
        /// The new name.
        to: String,
    },
    /// Switch a collision pair on or off (symmetric: `a, b` and `b, a` are one pair).
    SetCollides {
        /// One layer.
        a: String,
        /// The other layer.
        b: String,
        /// Whether the pair collides.
        on: bool,
    },
    /// Switch a query-matrix cell: whether queries belonging to `from` see colliders on `seen`.
    SetQuery {
        /// The query's layer (the matrix row).
        from: String,
        /// The seen layer (the matrix column).
        seen: String,
        /// Whether the cell is set.
        on: bool,
    },
}

/// A refused matrix edit or an unreadable config, with its agent error code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixEditError {
    /// `bad_physics_edit`, `bad_layer_name`, `duplicate_layer`, `unknown_layer`,
    /// `layer_in_use`, `too_many_layers`, `physics_config_invalid` or `physics_config_write`.
    pub code: &'static str,
    /// What is wrong.
    pub message: String,
    /// For `layer_in_use`: what names the layer (empty otherwise).
    pub uses: Vec<LayerUse>,
}

/// One thing in the project that names a layer id: a collider or a `CollisionLayer` component.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LayerUse {
    /// The project-relative file (`assets/levels/a.level.ron`), or `(open level)` for the open
    /// level's unsaved entities.
    pub file: String,
    /// The entity's guid (or its name, or the ECS entity for the open level).
    pub entity: String,
    /// The component's full type path.
    pub component: String,
}

/// Layer id → what names it.
pub type LayerUses = BTreeMap<u16, Vec<LayerUse>>;

impl std::fmt::Display for MatrixEditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for MatrixEditError {}

fn refuse(code: &'static str, message: impl Into<String>) -> MatrixEditError {
    MatrixEditError {
        code,
        message: message.into(),
        uses: Vec::new(),
    }
}

/// `<root>/config/physics.ron`.
#[must_use]
pub fn config_path(root: &Path) -> PathBuf {
    root.join(LAYER_CONFIG_PATH)
}

/// Loads the project's layer config: the file when it exists (validated as the runtime builds
/// it), the engine default otherwise. The flag says whether the file exists.
///
/// # Errors
///
/// `physics_config_invalid` when the file cannot be read, parsed or built.
pub fn load_matrix(root: &Path) -> Result<(LayerFile, bool), MatrixEditError> {
    let path = config_path(root);
    if !path.exists() {
        return Ok((LayerFile::default(), false));
    }
    let file = LayerFile::load(&path).map_err(|e| refuse("physics_config_invalid", e.to_string()))?;
    PhysicsLayers::from_file(&file).map_err(|e| refuse("physics_config_invalid", e.to_string()))?;
    Ok((file, true))
}

/// The layer names indexed by layer id (the bit order of a physics layer mask), with `Layer <id>`
/// for an id no layer has (a removed layer's gap); the list ends at the highest id in use.
#[must_use]
pub fn names_by_id(file: &LayerFile) -> Vec<String> {
    let len = file
        .layers
        .iter()
        .map(|l| usize::from(l.id) + 1)
        .max()
        .unwrap_or(0)
        .min(MAX_LAYERS);
    (0..len)
        .map(|id| {
            u16::try_from(id)
                .ok()
                .and_then(|id| file.name_of(id))
                .map_or_else(|| format!("Layer {id}"), str::to_owned)
        })
        .collect()
}

/// The layer part of a serialized `CollisionLayer` (absent fields take the component's default,
/// as the reflected loader does).
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct LayerProbe {
    index: u16,
}

/// The layer part of a serialized `Collider`.
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct ColliderProbe {
    layer: LayerProbe,
}

/// The layer id a component value names, when the component is a `Collider` or a
/// `CollisionLayer` (by the last segment of its type path) and `path` (a prefab override's field
/// path; empty for a whole value) reaches the layer.
fn named_layer(component: &str, path: &str, raw: &str) -> Option<u16> {
    let short = component.rsplit("::").next().unwrap_or(component);
    let path = path.trim_start_matches('.');
    match (short, path) {
        ("Collider", "") => ron::from_str::<ColliderProbe>(raw).ok().map(|c| c.layer.index),
        ("Collider", "layer") | ("CollisionLayer", "") => {
            ron::from_str::<LayerProbe>(raw).ok().map(|l| l.index)
        }
        ("Collider", "layer.index") | ("CollisionLayer", "index") => ron::from_str::<u16>(raw).ok(),
        _ => None,
    }
}

/// Records the layer uses of one scene entity, its prefab instance's overrides and added
/// components, and its added children.
fn entity_uses(file: &str, entity: &regia_scene::format::SceneEntity, out: &mut LayerUses) {
    let label = entity.name.clone().map_or_else(
        || entity.guid.to_string(),
        |name| format!("{name} ({})", entity.guid),
    );
    let mut add = |id: u16, component: &str| {
        out.entry(id).or_default().push(LayerUse {
            file: file.to_owned(),
            entity: label.clone(),
            component: component.to_owned(),
        });
    };
    for (component, raw) in &entity.components {
        if let Some(id) = named_layer(component, "", raw.get_ron()) {
            add(id, component);
        }
    }
    if let Some(instance) = &entity.prefab_instance {
        for o in &instance.overrides {
            if let Some(id) = named_layer(&o.component, &o.path, o.value.get_ron()) {
                add(id, &o.component);
            }
        }
        for a in &instance.added_components {
            if let Some(id) = named_layer(&a.component, "", a.value.get_ron()) {
                add(id, &a.component);
            }
        }
        for child in &instance.added_children {
            entity_uses(file, child, out);
        }
    }
}

/// Records component overrides and additions shared by prefab instances and both variant kinds.
fn edit_uses(
    file: &str,
    overrides: &[regia_scene::format::PrefabOverride],
    additions: &[regia_scene::format::PrefabComponentAdd],
    out: &mut LayerUses,
) {
    for o in overrides {
        if let Some(id) = named_layer(&o.component, &o.path, o.value.get_ron()) {
            out.entry(id).or_default().push(LayerUse {
                file: file.to_owned(),
                entity: o.target.to_string(),
                component: o.component.clone(),
            });
        }
    }
    for a in additions {
        if let Some(id) = named_layer(&a.component, "", a.value.get_ron()) {
            out.entry(id).or_default().push(LayerUse {
                file: file.to_owned(),
                entity: a.target.to_string(),
                component: a.component.clone(),
            });
        }
    }
}

fn instance_uses(file: &str, instance: &regia_scene::format::PrefabInstanceData, out: &mut LayerUses) {
    edit_uses(file, &instance.overrides, &instance.added_components, out);
    for child in &instance.added_children {
        entity_uses(file, child, out);
    }
}

/// Reads references stored directly in a variant without requiring its base assets to resolve.
fn variant_uses(path: &Path, file: &str, out: &mut LayerUses) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    if file.ends_with(regia_scene::level_variant::LEVEL_VARIANT_SUFFIX) {
        let variant =
            regia_scene::level_variant::LevelVariantFile::from_ron_str(&text).map_err(|e| e.to_string())?;
        edit_uses(file, &variant.overrides, &variant.added_components, out);
        for entity in &variant.added_entities {
            entity_uses(file, entity, out);
        }
        for edit in &variant.record_edits {
            if edit.field == "prefab_instance" {
                let instance: Option<regia_scene::format::PrefabInstanceData> =
                    ron::from_str(edit.value.get_ron()).map_err(|e| e.to_string())?;
                if let Some(instance) = instance {
                    instance_uses(file, &instance, out);
                }
            }
        }
    } else {
        let variant =
            regia_scene::prefab_variant::PrefabVariantFile::from_ron_str(&text).map_err(|e| e.to_string())?;
        instance_uses(file, &variant.base, out);
    }
    Ok(())
}

/// Every collider and `CollisionLayer` component the project's saved scenes name, by layer id: the
/// levels (`.level.ron` files and `.level.d` directories), prefabs (`.prefab.ron`), and variants
/// (`.variant.ron`, `.levelvariant.ron`) under
/// `<root>/assets`, entity values, prefab instance overrides, added components and added children
/// included. A scene that does not read is skipped with a warning.
#[must_use]
pub fn layer_uses(root: &Path) -> LayerUses {
    let _span = tracing::info_span!("physics_layer_uses").entered();
    let mut out = LayerUses::new();
    let mut stack = vec![root.join("assets")];
    let mut scenes: Vec<PathBuf> = Vec::new();
    // A folder linked into its own subtree, or linked twice, is read once.
    let mut read = std::collections::HashSet::new();
    while let Some(dir) = stack.pop() {
        if !read.insert(dir.canonicalize().unwrap_or_else(|_| dir.clone())) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            if path.is_dir() {
                if name.ends_with(".level.d") {
                    scenes.push(path);
                } else {
                    stack.push(path);
                }
            } else if name.ends_with(".level.ron")
                || name.ends_with(".prefab.ron")
                || name.ends_with(regia_scene::prefab_variant::PREFAB_VARIANT_SUFFIX)
                || name.ends_with(regia_scene::level_variant::LEVEL_VARIANT_SUFFIX)
            {
                scenes.push(path);
            }
        }
    }
    scenes.sort();
    for path in scenes {
        let rel = path.strip_prefix(root).unwrap_or(&path).display().to_string();
        if rel.ends_with(regia_scene::prefab_variant::PREFAB_VARIANT_SUFFIX)
            || rel.ends_with(regia_scene::level_variant::LEVEL_VARIANT_SUFFIX)
        {
            if let Err(err) = variant_uses(&path, &rel, &mut out) {
                tracing::warn!(target: "regia_editor", "physics layer scan: {rel} not checked: {err}");
            }
            continue;
        }
        let scene = if path.is_dir() || rel.ends_with(".level.ron") {
            regia_scene::level_dir::read_level_source(&path).map_err(|e| e.to_string())
        } else {
            std::fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|text| {
                    regia_scene::format::SceneFile::from_ron_str(&text).map_err(|e| e.to_string())
                })
        };
        match scene {
            Ok(scene) => {
                for entity in &scene.entities {
                    entity_uses(&rel, entity, &mut out);
                }
            }
            Err(err) => {
                tracing::warn!(target: "regia_editor", "physics layer scan: {rel} not checked: {err}")
            }
        }
    }
    out
}

/// The layer ids the open world's entities name now (their `Collider` and `CollisionLayer`
/// components), saved or not.
pub fn live_layer_uses(world: &mut World) -> LayerUses {
    let mut out = LayerUses::new();
    let mut add = |world: &World, entity: Entity, id: u16, component: &str| {
        let label = world.get::<Name>(entity).map_or_else(
            || format!("{entity}"),
            |name| format!("{} ({entity})", name.as_str()),
        );
        out.entry(id).or_default().push(LayerUse {
            file: "(open level)".to_owned(),
            entity: label,
            component: component.to_owned(),
        });
    };
    let colliders: Vec<(Entity, u16)> = world
        .query::<(Entity, &Collider)>()
        .iter(world)
        .map(|(e, c)| (e, c.layer.index))
        .collect();
    for (entity, id) in colliders {
        add(world, entity, id, "regia_physics::components::Collider");
    }
    let layers: Vec<(Entity, u16)> = world
        .query::<(Entity, &CollisionLayer)>()
        .iter(world)
        .map(|(e, l)| (e, l.index))
        .collect();
    for (entity, id) in layers {
        add(world, entity, id, "regia_physics::components::CollisionLayer");
    }
    out
}

/// Whether `name` is a layer name the editor writes: 1 to [`MAX_LAYER_NAME`] characters of
/// letters, digits, `_`, `-`, `.` and inner spaces.
#[must_use]
pub fn valid_layer_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= MAX_LAYER_NAME
        && name.trim() == name
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ' '))
}

/// The config with its pairs in canonical order and without repeats (module docs). Pairs naming an
/// unknown layer are kept at the end in file order (validation reports them).
#[must_use]
pub fn canonical(file: &LayerFile) -> LayerFile {
    let mut layers = file.layers.clone();
    // Layers in id order (stable: two layers sharing an id keep file order; validation reports it).
    layers.sort_by_key(|l| l.id);
    let index = |name: &str| layers.iter().position(|l| l.name == name);
    let mut collides: Vec<(usize, usize)> = Vec::new();
    let mut queries: Vec<(usize, usize)> = Vec::new();
    let mut unknown_collides = Vec::new();
    let mut unknown_queries = Vec::new();
    for (a, b) in &file.collides {
        match (index(a), index(b)) {
            (Some(i), Some(j)) => collides.push((i.min(j), i.max(j))),
            _ => unknown_collides.push((a.clone(), b.clone())),
        }
    }
    for (from, seen) in &file.queries {
        match (index(from), index(seen)) {
            (Some(i), Some(j)) => queries.push((i, j)),
            _ => unknown_queries.push((from.clone(), seen.clone())),
        }
    }
    collides.sort_unstable();
    collides.dedup();
    queries.sort_unstable();
    queries.dedup();
    let named = |(i, j): (usize, usize)| (layers[i].name.clone(), layers[j].name.clone());
    LayerFile {
        layers: layers.clone(),
        collides: collides.into_iter().map(named).chain(unknown_collides).collect(),
        queries: queries.into_iter().map(named).chain(unknown_queries).collect(),
    }
}

/// Applies `edits` in order to `file`; the result is canonical and builds as a runtime table.
/// `uses` is what names each layer id ([`layer_uses`]): removing a layer whose id has a use is
/// refused with `layer_in_use`.
///
/// # Errors
///
/// The first refused edit (nothing of the batch applies).
pub fn apply_edits(
    file: &LayerFile,
    edits: &[MatrixEdit],
    uses: &LayerUses,
) -> Result<LayerFile, MatrixEditError> {
    let mut out = file.clone();
    let known = |out: &LayerFile, name: &str| -> Result<(), MatrixEditError> {
        if out.layers.iter().any(|l| l.name == name) {
            Ok(())
        } else {
            Err(refuse("unknown_layer", format!("no layer named {name:?}")))
        }
    };
    for edit in edits {
        match edit {
            MatrixEdit::AddLayer { name } => {
                if !valid_layer_name(name) {
                    return Err(refuse(
                        "bad_layer_name",
                        format!(
                            "{name:?} is not a layer name (letters, digits, _ - . and inner spaces, 1-{MAX_LAYER_NAME})"
                        ),
                    ));
                }
                if out.layers.iter().any(|l| l.name == *name) {
                    return Err(refuse(
                        "duplicate_layer",
                        format!("a layer named {name:?} exists"),
                    ));
                }
                let id = match out.next_free_id() {
                    Some(id) if out.layers.len() < MAX_LAYERS => id,
                    _ => {
                        return Err(refuse(
                            "too_many_layers",
                            format!("a project has at most {MAX_LAYERS} layers"),
                        ));
                    }
                };
                out.layers.push(LayerEntry::new(id, name.clone()));
            }
            MatrixEdit::RemoveLayer { name } => {
                known(&out, name)?;
                let id = out.id_of(name).unwrap_or(u16::MAX);
                if let Some(named) = uses.get(&id).filter(|u| !u.is_empty()) {
                    let first = &named[0];
                    return Err(MatrixEditError {
                        code: "layer_in_use",
                        message: format!(
                            "layer {name:?} (id {id}) is still named by {} collider(s), first {} in {} ({}): put them on another layer, then remove it",
                            named.len(),
                            first.entity,
                            first.file,
                            first.component
                        ),
                        uses: named.clone(),
                    });
                }
                out.remove_layer(name);
            }
            MatrixEdit::RenameLayer { from, to } => {
                known(&out, from)?;
                if from == to {
                    continue;
                }
                if !valid_layer_name(to) {
                    return Err(refuse("bad_layer_name", format!("{to:?} is not a layer name")));
                }
                if out.layers.iter().any(|l| l.name == *to) {
                    return Err(refuse("duplicate_layer", format!("a layer named {to:?} exists")));
                }
                let rename = |n: &mut String| {
                    if *n == *from {
                        n.clone_from(to);
                    }
                };
                out.layers.iter_mut().for_each(|l| rename(&mut l.name));
                for (a, b) in out.collides.iter_mut().chain(out.queries.iter_mut()) {
                    rename(a);
                    rename(b);
                }
            }
            MatrixEdit::SetCollides { a, b, on } => {
                known(&out, a)?;
                known(&out, b)?;
                out.collides
                    .retain(|(x, y)| !((x == a && y == b) || (x == b && y == a)));
                if *on {
                    out.collides.push((a.clone(), b.clone()));
                }
            }
            MatrixEdit::SetQuery { from, seen, on } => {
                known(&out, from)?;
                known(&out, seen)?;
                out.queries.retain(|(x, y)| !(x == from && y == seen));
                if *on {
                    out.queries.push((from.clone(), seen.clone()));
                }
            }
        }
    }
    let out = canonical(&out);
    PhysicsLayers::from_file(&out).map_err(|e| refuse("physics_config_invalid", e.to_string()))?;
    Ok(out)
}

/// The undo entry of one `config/physics.ron` write: the file's text before and after. Applying
/// it writes `after`, reverting writes `before` (or removes the file when there was none).
#[derive(Debug, Clone)]
pub struct PhysicsMatrixEdit {
    file: FileSwap,
    count: usize,
    /// The ids of the layers the batch removed (checked against the open level when the entry is
    /// pushed, [`push_matrix_undo`]).
    removed: Vec<u16>,
}

impl PhysicsMatrixEdit {
    /// Puts one side of the edit in the file; one that changed on disk since is left alone.
    fn step(&mut self, undo: bool) {
        if let Err(e) = self.file.step(undo) {
            tracing::warn!(target: "regia_editor", "physics layers: {e}");
        }
    }
}

impl crate::command::EditorCommand for PhysicsMatrixEdit {
    fn prepare_apply(&mut self, _world: &mut World) -> Result<(), crate::command::StepFailure> {
        self.file.prepare(false)
    }
    fn prepare_revert(&mut self, _world: &mut World) -> Result<(), crate::command::StepFailure> {
        self.file.prepare(true)
    }
    fn unprepare(&mut self) {
        self.file.cancel();
    }
    fn apply(&mut self, _world: &mut World) {
        self.step(false);
    }
    fn revert(&mut self, _world: &mut World) {
        self.step(true);
    }
    fn merge(&mut self, _next: &dyn crate::command::EditorCommand) -> bool {
        false
    }
    fn changes_level_state(&self) -> bool {
        // The level file is untouched: a project setting must not mark a saved level dirty.
        false
    }
    fn touched(&self) -> Vec<crate::command::CommandTouch> {
        // The Undo History panel names the project file this entry rewrites.
        vec![crate::command::CommandTouch::asset("config/physics.ron", None)]
    }
    fn description(&self) -> String {
        format!("Edit physics layers ({} change(s))", self.count)
    }
}

/// Applies `edits` to the project's config and writes it; returns the new config and the undo
/// entry. An empty batch writes nothing and has no undo entry. A batch that removes a layer scans
/// the project's saved files ([`layer_uses`]) first.
///
/// # Errors
///
/// A refused edit or an unreadable config (nothing is written), or `physics_config_write`.
pub fn edit_matrix(
    root: &Path,
    edits: &[MatrixEdit],
) -> Result<(LayerFile, Option<PhysicsMatrixEdit>), MatrixEditError> {
    edit_matrix_with(root, edits, &LayerUses::new())
}

/// [`edit_matrix`] with `live`, the uses of the open level's unsaved entities
/// ([`live_layer_uses`]), added to the project scan.
///
/// # Errors
///
/// As [`edit_matrix`].
pub fn edit_matrix_with(
    root: &Path,
    edits: &[MatrixEdit],
    live: &LayerUses,
) -> Result<(LayerFile, Option<PhysicsMatrixEdit>), MatrixEditError> {
    let (current, _) = load_matrix(root)?;
    if edits.is_empty() {
        return Ok((current, None));
    }
    let removes = edits.iter().any(|e| matches!(e, MatrixEdit::RemoveLayer { .. }));
    let mut uses = if removes {
        layer_uses(root)
    } else {
        LayerUses::new()
    };
    for (id, found) in live {
        uses.entry(*id).or_default().extend(found.iter().cloned());
    }
    let next = apply_edits(&current, edits, &uses)?;
    let removed: Vec<u16> = current
        .layers
        .iter()
        .filter(|l| next.layers.iter().all(|n| n.id != l.id))
        .map(|l| l.id)
        .collect();
    let path = config_path(root);
    let before = crate::atomic_write::DiskBase::read(&path)
        .map_err(|e| refuse("physics_config_write", e))?
        .bytes;
    let text = next
        .to_ron()
        .map_err(|e| refuse("physics_config_write", e.to_string()))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| refuse("physics_config_write", e.to_string()))?;
    }
    crate::level_io::write_atomic(&path, text.as_bytes()).map_err(|e| refuse("physics_config_write", e))?;
    Ok((
        next,
        Some(PhysicsMatrixEdit {
            file: FileSwap::new(&path, before, Some(text.into_bytes())),
            count: edits.len(),
            removed,
        }),
    ))
}

/// Pushes a matrix write's undo entry on the editor's undo stack, when there is one. A write that
/// removed a layer an entity of the open level still names (the Project Settings panel checks the
/// saved files only) is rolled back instead: the file gets its old text and a `layer_in_use`
/// warning is logged.
pub fn push_matrix_undo(world: &mut World, mut command: PhysicsMatrixEdit) {
    if !command.removed.is_empty() {
        let live = live_layer_uses(world);
        if let Some((id, named)) = command
            .removed
            .iter()
            .find_map(|id| live.get(id).filter(|u| !u.is_empty()).map(|u| (*id, u)))
        {
            command.step(true);
            tracing::warn!(
                target: "regia_editor",
                "layer_in_use: layer id {id} is still named by {} entity(ies) of the open level (first {}); the removal was undone",
                named.len(),
                named[0].entity
            );
            return;
        }
    }
    if let Some(mut stack) = world.get_resource_mut::<crate::command::UndoStack>() {
        stack.seal();
        stack.push(Box::new(command));
        stack.seal();
    }
}

/// The agent view of a config.
#[must_use]
pub fn matrix_json(file: &LayerFile, exists: bool) -> Value {
    let mut layers: Vec<_> = file.layers.iter().collect();
    layers.sort_by_key(|layer| layer.id);
    let pairs =
        |pairs: &[(String, String)]| -> Vec<Value> { pairs.iter().map(|(a, b)| json!([a, b])).collect() };
    json!({
        "path": LAYER_CONFIG_PATH,
        "exists": exists,
        "max_layers": MAX_LAYERS,
        "layers": layers.iter().map(|l| &l.name).collect::<Vec<_>>(),
        "ids": layers.iter().map(|l| l.id).collect::<Vec<_>>(),
        "collides": pairs(&file.collides),
        "queries": pairs(&file.queries),
    })
}

/// The section's draft state (egui memory).
#[derive(Clone, Debug, Default)]
struct MatrixDraft {
    new_layer: String,
    last_load_error: Option<String>,
}

/// Draws the physics layer matrix (`config/physics.ron`) in the Project Settings panel: the
/// collision matrix (lower triangle; it is symmetric), the query matrix, add layer and a remove
/// button per layer (refused with `layer_in_use` while a saved scene names the layer; the shell's
/// [`push_matrix_undo`] rolls a removal back when the open level names it). Each change writes the
/// file at once and leaves its undo entry in `undo` for the shell to push.
pub fn matrix_section(ui: &mut egui::Ui, root: &Path, undo: &mut Vec<PhysicsMatrixEdit>) {
    let mut ignored = Vec::new();
    matrix_section_with_notifications(ui, root, undo, &mut ignored);
}

/// [`matrix_section`], routing load and form errors into `notifications` for the shared
/// notification center instead of drawing inline error labels.
pub fn matrix_section_with_notifications(
    ui: &mut egui::Ui,
    root: &Path,
    undo: &mut Vec<PhysicsMatrixEdit>,
    notifications: &mut Vec<(crate::notifications::NotificationLevel, String)>,
) {
    let id = ui.make_persistent_id("physics_matrix_draft");
    let mut draft: MatrixDraft = ui.data_mut(|d| d.get_temp(id)).unwrap_or_default();
    let (file, exists) = match load_matrix(root) {
        Ok(loaded) => {
            draft.last_load_error = None;
            loaded
        }
        Err(err) => {
            let msg = err.to_string();
            if draft.last_load_error.as_deref() != Some(msg.as_str()) {
                draft.last_load_error = Some(msg.clone());
                notifications.push((crate::notifications::NotificationLevel::Error, msg));
            }
            ui.data_mut(|d| d.insert_temp(id, draft));
            return;
        }
    };
    if !exists {
        ui.weak(tr!(
            "ed-physics-matrix-no-config-physics-ron-yet",
            "No config/physics.ron yet: the engine default is shown; the first change writes the file."
        ));
    }
    let mut edits: Vec<MatrixEdit> = Vec::new();
    let names = &file.names();
    let collides = |a: &str, b: &str| {
        file.collides
            .iter()
            .any(|(x, y)| (x == a && y == b) || (x == b && y == a))
    };
    let sees = |from: &str, seen: &str| file.queries.iter().any(|(x, y)| x == from && y == seen);

    ui.strong(tr!(
        "ed-physics-matrix-collision-matrix-symmetric",
        "Collision matrix (symmetric)"
    ));
    egui::Grid::new("physics_matrix_collides")
        .striped(true)
        .show(ui, |ui| {
            ui.label("");
            for name in names {
                ui.label(name);
            }
            ui.end_row();
            for (i, a) in names.iter().enumerate() {
                ui.label(a);
                for (j, b) in names.iter().enumerate() {
                    if j > i {
                        ui.label("");
                        continue;
                    }
                    let mut on = collides(a, b);
                    if ui
                        .checkbox(&mut on, "")
                        .on_hover_text(tr!(
                            "ed-physics-matrix-collides-with",
                            "{ $a } collides with { $b }",
                            a = a,
                            b = b
                        ))
                        .changed()
                    {
                        edits.push(MatrixEdit::SetCollides {
                            a: a.clone(),
                            b: b.clone(),
                            on,
                        });
                    }
                }
                ui.end_row();
            }
        });

    ui.strong(tr!(
        "ed-physics-matrix-query-matrix-row-the-query",
        "Query matrix (row: the query's layer; column: what it sees)"
    ));
    egui::Grid::new("physics_matrix_queries")
        .striped(true)
        .show(ui, |ui| {
            ui.label("");
            for name in names {
                ui.label(name);
            }
            ui.end_row();
            for from in names {
                ui.label(from);
                for seen in names {
                    let mut on = sees(from, seen);
                    if ui
                        .checkbox(&mut on, "")
                        .on_hover_text(tr!(
                            "ed-physics-matrix-queries-on-see",
                            "queries on { $from } see { $seen }",
                            from = from,
                            seen = seen
                        ))
                        .changed()
                    {
                        edits.push(MatrixEdit::SetQuery {
                            from: from.clone(),
                            seen: seen.clone(),
                            on,
                        });
                    }
                }
                ui.end_row();
            }
        });

    ui.strong(tr!("ed-physics-matrix-layers-id-name", "Layers (id: name)"));
    for layer in &file.layers {
        ui.horizontal(|ui| {
            ui.label(format!("{}: {}", layer.id, layer.name));
            if ui
                .add(crate::controls::floor_button(ui, tr!(
                    "ed-physics-matrix-remove",
                    "Remove { $last }",
                    last = layer.name.as_str()
                )))
                .on_hover_text(tr!(
                    "ed-physics-matrix-remove-this-layer-the-others",
                    "Remove this layer; the others keep their ids. Refused while a collider in the project names it"
                ))
                .clicked()
            {
                edits.push(MatrixEdit::RemoveLayer {
                    name: layer.name.clone(),
                });
            }
        });
    }
    ui.horizontal(|ui| {
        ui.add(crate::controls::floor_text_line(ui, &mut draft.new_layer));
        if ui
            .button(tr!("ed-physics-matrix-add-layer", "Add layer"))
            .clicked()
        {
            edits.push(MatrixEdit::AddLayer {
                name: draft.new_layer.trim().to_owned(),
            });
        }
    });
    if !edits.is_empty() {
        match edit_matrix(root, &edits) {
            Ok((_, command)) => {
                if edits.iter().any(|e| matches!(e, MatrixEdit::AddLayer { .. })) {
                    draft.new_layer.clear();
                }
                undo.extend(command);
            }
            Err(err) => {
                notifications.push((crate::notifications::NotificationLevel::Error, err.to_string()));
            }
        }
    }
    ui.data_mut(|d| d.insert_temp(id, draft));
}

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn bad(code: &str, message: impl Into<String>, hint: &str) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, hint)
}

fn project_root(world: &World) -> Result<PathBuf, RpcError> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
        .ok_or_else(|| {
            bad(
                "no_project",
                "no project is open",
                "open one with editor.open_project",
            )
        })
}

fn rpc(err: MatrixEditError) -> RpcError {
    let hint = if err.code == "layer_in_use" {
        "nothing was written; put the colliders in data.uses on another layer (or delete them), save, then retry"
    } else {
        "nothing was written; see editor.physics_layers_get"
    };
    let mut error = bad(err.code, err.message, hint);
    if !err.uses.is_empty()
        && let Some(Value::Object(data)) = error.data.as_mut()
    {
        data.insert(
            "uses".into(),
            err.uses
                .iter()
                .map(|u| json!({ "file": u.file, "entity": u.entity, "component": u.component }))
                .collect(),
        );
    }
    error
}

/// One `edits` entry of `editor.physics_layers_edit`.
fn edit_from_json(value: &Value) -> Result<MatrixEdit, RpcError> {
    let text = |key: &str| -> Result<String, RpcError> {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| bad("bad_physics_edit", format!("`{key}` must be a string"), ""))
    };
    let flag = || -> Result<bool, RpcError> {
        value
            .get("on")
            .and_then(Value::as_bool)
            .ok_or_else(|| bad("bad_physics_edit", "`on` must be a boolean", "true or false"))
    };
    match value.get("op").and_then(Value::as_str) {
        Some("add_layer") => Ok(MatrixEdit::AddLayer { name: text("name")? }),
        Some("remove_layer") => Ok(MatrixEdit::RemoveLayer { name: text("name")? }),
        Some("rename_layer") => Ok(MatrixEdit::RenameLayer {
            from: text("from")?,
            to: text("to")?,
        }),
        Some("set_collides") => Ok(MatrixEdit::SetCollides {
            a: text("a")?,
            b: text("b")?,
            on: flag()?,
        }),
        Some("set_query") => Ok(MatrixEdit::SetQuery {
            from: text("from")?,
            seen: text("seen")?,
            on: flag()?,
        }),
        _ => Err(bad(
            "bad_physics_edit",
            "`op` must be add_layer, remove_layer, rename_layer, set_collides or set_query",
            "",
        )),
    }
}

/// `editor.physics_layers_get`.
fn physics_layers_get(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let root = project_root(world)?;
    let (file, exists) = load_matrix(&root).map_err(rpc)?;
    Ok(matrix_json(&file, exists))
}

/// `editor.physics_layers_edit { edits }`.
fn physics_layers_edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = project_root(world)?;
    let edits = params
        .get("edits")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            bad(
                "bad_physics_edit",
                "`edits` must be an array",
                "[{ op: \"set_collides\", a, b, on }]",
            )
        })?
        .iter()
        .map(edit_from_json)
        .collect::<Result<Vec<_>, _>>()?;
    let live = if edits.iter().any(|e| matches!(e, MatrixEdit::RemoveLayer { .. })) {
        live_layer_uses(world)
    } else {
        LayerUses::new()
    };
    let (file, command) = edit_matrix_with(&root, &edits, &live).map_err(rpc)?;
    let exists = config_path(&root).exists();
    if let Some(command) = command {
        push_matrix_undo(world, command);
    }
    Ok(matrix_json(&file, exists))
}

/// The physics layer matrix agent methods.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.physics_layers_get",
                tool: "physics_layers_get",
                description: "The open project's collision layers (config/physics.ron, specs/15 § 3) as the Project Settings matrix shows them: layer names in id order with their stable ids (ids[i] is the id of layers[i]: the number colliders store, ADR-10531; a removed layer leaves a gap), the symmetric collision matrix and the query matrix as canonical pairs. Without the file, the engine default (one self-colliding layer) with exists: false.",
                params: &[],
                result: "{ path, exists, max_layers, layers: [name], ids: [id], collides: [[a, b]], queries: [[from, seen]] }",
                mutating: false,
                permission: Permission::Read,
            },
            physics_layers_get as Handler,
        ),
        (
            MethodSchema {
                name: "editor.physics_layers_edit",
                tool: "physics_layers_edit",
                description: "Edit the open project's collision layers (config/physics.ron) as the Project Settings matrix does: add, rename or remove layers (a new layer takes a fresh id; removing any layer keeps the other layers' ids, refused with layer_in_use and data.uses while a saved level or prefab under assets/ or an entity of the open level names its id) and switch collision pairs (symmetric) and query cells, in order, all or nothing, validated as the runtime builds the table. The file is created when missing and rewritten in canonical RON (comments are lost). Undoable with editor.undo.",
                params: &[ParamSchema {
                    name: "edits",
                    kind: "array",
                    required: true,
                    description: "[{ op: \"add_layer\", name } | { op: \"remove_layer\", name } | { op: \"rename_layer\", from, to } | { op: \"set_collides\", a, b, on } | { op: \"set_query\", from, seen, on }]",
                }],
                result: "the editor.physics_layers_get result after the edits",
                mutating: true,
                permission: Permission::EditScene,
            },
            physics_layers_edit as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(layers: &[&str], collides: &[(&str, &str)], queries: &[(&str, &str)]) -> LayerFile {
        let own = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
                .collect()
        };
        LayerFile {
            layers: LayerEntry::from_names(layers.iter().copied()),
            collides: own(collides),
            queries: own(queries),
        }
    }

    #[test]
    fn canonical_orders_and_dedups_pairs() {
        let messy = file(
            &["world", "player", "enemy"],
            &[
                ("enemy", "world"),
                ("world", "enemy"),
                ("player", "world"),
                ("world", "world"),
            ],
            &[("enemy", "player"), ("player", "world"), ("enemy", "player")],
        );
        let tidy = canonical(&messy);
        assert_eq!(
            tidy.collides,
            file(
                &[],
                &[("world", "world"), ("world", "player"), ("world", "enemy")],
                &[]
            )
            .collides
        );
        assert_eq!(
            tidy.queries,
            file(&[], &[], &[("player", "world"), ("enemy", "player")]).queries
        );
        // The runtime table is the same before and after.
        assert_eq!(
            PhysicsLayers::from_file(&messy).ok(),
            PhysicsLayers::from_file(&tidy).ok()
        );
    }

    #[test]
    fn rename_carries_pairs_and_switching_off_removes_both_directions() {
        let start = file(&["a", "b"], &[("b", "a")], &[("a", "b")]);
        let out = apply_edits(
            &start,
            &[MatrixEdit::RenameLayer {
                from: "a".into(),
                to: "ground".into(),
            }],
            &LayerUses::new(),
        )
        .expect("rename");
        assert_eq!(out.collides, file(&[], &[("ground", "b")], &[]).collides);
        assert_eq!(out.queries, file(&[], &[], &[("ground", "b")]).queries);
        let off = apply_edits(
            &out,
            &[MatrixEdit::SetCollides {
                a: "ground".into(),
                b: "b".into(),
                on: false,
            }],
            &LayerUses::new(),
        )
        .expect("off");
        assert!(off.collides.is_empty());
    }

    #[test]
    fn layer_names_are_checked() {
        for good in ["world", "Player 2", "fx.debris", "a-b_c", "ébène"] {
            assert!(valid_layer_name(good), "{good}");
        }
        let long = "x".repeat(MAX_LAYER_NAME + 1);
        for bad in ["", " ", " lead", "trail ", "a\"b", "a\\b", "a/b", long.as_str()] {
            assert!(!valid_layer_name(bad), "{bad:?}");
        }
    }

    fn ids(file: &LayerFile) -> Vec<(u16, &str)> {
        file.layers.iter().map(|l| (l.id, l.name.as_str())).collect()
    }

    #[test]
    fn removing_a_middle_layer_keeps_the_other_ids_and_a_new_layer_takes_a_fresh_id() {
        let start = file(
            &["world", "props", "debris"],
            &[("world", "props"), ("props", "debris"), ("world", "debris")],
            &[("debris", "props")],
        );
        let out = apply_edits(
            &start,
            &[
                MatrixEdit::RemoveLayer { name: "props".into() },
                MatrixEdit::AddLayer { name: "fx".into() },
            ],
            &LayerUses::new(),
        )
        .expect("an unnamed middle layer is removable");
        assert_eq!(ids(&out), vec![(0, "world"), (2, "debris"), (3, "fx")]);
        assert_eq!(out.collides, file(&[], &[("world", "debris")], &[]).collides);
        assert!(out.queries.is_empty());
        assert_eq!(names_by_id(&out), vec!["world", "Layer 1", "debris", "fx"]);
    }

    #[test]
    fn a_named_layer_is_refused_with_its_uses() {
        let start = file(&["world", "props", "debris"], &[], &[]);
        let mut uses = LayerUses::new();
        uses.entry(1).or_default().push(LayerUse {
            file: "assets/levels/a.level.ron".into(),
            entity: "Crate".into(),
            component: "regia_physics::components::Collider".into(),
        });
        let err = apply_edits(&start, &[MatrixEdit::RemoveLayer { name: "props".into() }], &uses)
            .expect_err("props is named");
        assert_eq!(err.code, "layer_in_use");
        assert_eq!(err.uses.len(), 1);
        assert!(err.message.contains("Crate"), "{}", err.message);
        // Another layer's uses do not block it.
        let out = apply_edits(
            &start,
            &[MatrixEdit::RemoveLayer {
                name: "debris".into(),
            }],
            &uses,
        )
        .expect("debris is not named");
        assert_eq!(ids(&out), vec![(0, "world"), (1, "props")]);
    }

    #[test]
    fn scene_values_name_their_layer() {
        let collider = "regia_physics::components::Collider";
        let layer = "regia_physics::components::CollisionLayer";
        let whole =
            "(shape: Box(half_extents: (1.0, 1.0, 1.0)), sensor: false, layer: (index: 2), friction: 0.5)";
        assert_eq!(named_layer(collider, "", whole), Some(2));
        // A collider without a layer field is on the component's default layer, 0.
        assert_eq!(named_layer(collider, "", "(sensor: true)"), Some(0));
        assert_eq!(named_layer(layer, "", "(index: 5)"), Some(5));
        assert_eq!(named_layer(layer, ".index", "7"), Some(7));
        assert_eq!(named_layer(collider, ".layer", "(index: 3)"), Some(3));
        assert_eq!(named_layer(collider, ".layer.index", "4"), Some(4));
        // Other fields and other components name no layer.
        assert_eq!(named_layer(collider, ".friction", "0.2"), None);
        assert_eq!(named_layer("regia_scene::Transform", "", "(index: 1)"), None);
        assert_eq!(named_layer(collider, "", "not ron ("), None);
    }

    /// A collider value the scene probe already reads (same shape as [`scene_values_name_their_layer`]).
    const COLLIDER_ON_1: &str =
        "(shape: Box(half_extents: (1.0, 1.0, 1.0)), sensor: false, layer: (index: 1), friction: 0.5)";
    const COLLIDER_ON_2: &str =
        "(shape: Box(half_extents: (1.0, 1.0, 1.0)), sensor: false, layer: (index: 2), friction: 0.5)";

    fn write_project(root: &std::path::Path) {
        std::fs::create_dir_all(root.join("config")).expect("config dir");
        std::fs::create_dir_all(root.join("assets")).expect("assets");
        std::fs::write(
            root.join("config/physics.ron"),
            r#"(
                format_version: 2,
                layers: [
                    (id: 0, name: "world"),
                    (id: 1, name: "props"),
                    (id: 2, name: "debris"),
                    (id: 3, name: "fx"),
                ],
                collides: [("world", "world")],
                queries: [],
            )"#,
        )
        .expect("config");
    }

    /// Spec 15 § 3: removal is allowed only once no saved scene under `assets/` names the id.
    /// A prefab variant (`.variant.ron`) stores the same collider records a prefab instance does.
    #[test]
    fn a_prefab_variant_collider_keeps_its_layer_from_being_removed() {
        let collider = "regia_physics::components::Collider";
        assert_eq!(named_layer(collider, "", COLLIDER_ON_1), Some(1));
        let root = regia_test_utils::TempDir::new("physics-layer-prefab-variant");
        write_project(&root);
        let text = format!(
            r#"PrefabVariant(
                format_version: 1,
                base: (
                    prefab: "asset:00000000-0000-4000-8000-0000000000a1",
                    added_children: [(
                        guid: "00000000-0000-4000-8000-0000000000b1",
                        name: "Crate",
                        components: {{ "{collider}": {COLLIDER_ON_1} }},
                    )],
                ),
            )"#
        );
        regia_scene::prefab_variant::PrefabVariantFile::from_ron_str(&text)
            .expect("the variant is a real file");
        std::fs::write(root.join("assets/crates.variant.ron"), &text).expect("variant");

        edit_matrix(&root, &[MatrixEdit::RemoveLayer { name: "fx".into() }]).expect("fx is named by nothing");
        let kept = std::fs::read_to_string(root.join("config/physics.ron")).expect("config");
        let err = edit_matrix(&root, &[MatrixEdit::RemoveLayer { name: "props".into() }])
            .expect_err("props is named by the variant's Crate");
        assert_eq!(err.code, "layer_in_use");
        assert!(
            err.uses
                .iter()
                .any(|u| u.file.ends_with("crates.variant.ron") && u.entity.contains("Crate")),
            "{:?}",
            err.uses
        );
        assert_eq!(
            std::fs::read_to_string(root.join("config/physics.ron")).expect("config"),
            kept,
            "a refusal writes nothing"
        );
    }

    /// A level variant (`.levelvariant.ron`) can add a collider the base level does not have.
    #[test]
    fn a_level_variant_collider_keeps_its_layer_from_being_removed() {
        let collider = "regia_physics::components::Collider";
        assert_eq!(named_layer(collider, "", COLLIDER_ON_2), Some(2));
        let root = regia_test_utils::TempDir::new("physics-layer-level-variant");
        write_project(&root);
        let text = format!(
            r#"LevelVariant(
                format_version: 1,
                base: "asset:00000000-0000-4000-8000-0000000000c1",
                added_entities: [(
                    guid: "00000000-0000-4000-8000-0000000000d1",
                    name: "Chunk",
                    components: {{ "{collider}": {COLLIDER_ON_2} }},
                )],
            )"#
        );
        regia_scene::level_variant::LevelVariantFile::from_ron_str(&text)
            .expect("the level variant is a real file");
        std::fs::write(root.join("assets/night.levelvariant.ron"), &text).expect("level variant");

        edit_matrix(&root, &[MatrixEdit::RemoveLayer { name: "fx".into() }]).expect("fx is named by nothing");
        let kept = std::fs::read_to_string(root.join("config/physics.ron")).expect("config");
        let err = edit_matrix(
            &root,
            &[MatrixEdit::RemoveLayer {
                name: "debris".into(),
            }],
        )
        .expect_err("debris is named by the level variant's Chunk");
        assert_eq!(err.code, "layer_in_use");
        assert!(
            err.uses
                .iter()
                .any(|u| u.file.ends_with("night.levelvariant.ron") && u.entity.contains("Chunk")),
            "{:?}",
            err.uses
        );
        assert_eq!(
            std::fs::read_to_string(root.join("config/physics.ron")).expect("config"),
            kept,
            "a refusal writes nothing"
        );
    }
    #[test]
    fn agent_matrix_orders_names_and_ids_together() {
        let file = LayerFile {
            layers: vec![LayerEntry::new(9, "props"), LayerEntry::new(2, "world")],
            collides: vec![],
            queries: vec![],
        };
        let view = matrix_json(&file, true);
        assert_eq!(view["ids"], json!([2, 9]));
        assert_eq!(view["layers"], json!(["world", "props"]));
        assert_eq!(file.layers[0].id, 9, "a read does not reorder the input");
    }

    #[test]
    fn variant_edits_name_layers_without_resolving_their_base() {
        let collider = "regia_physics::components::Collider";
        let layer = "regia_physics::components::CollisionLayer";
        let target = "00000000-0000-4000-8000-0000000000d1";
        let base = "asset:00000000-0000-4000-8000-0000000000c1";
        let instance = format!(
            r#"(prefab: "{base}",
                overrides: [(target: "{target}", component: "{collider}", path: ".layer.index", value: 4)],
                added_components: [(target: "{target}", component: "{layer}", value: (index: 5))],
                added_children: [(guid: "{target}", components: {{"{collider}": (layer: (index: 6))}})],
            )"#
        );
        let fixtures = [
            (
                "prefab.variant.ron",
                format!("PrefabVariant(format_version: 1, base: {instance})"),
                vec![4, 5, 6],
            ),
            (
                "level.levelvariant.ron",
                format!(
                    r#"LevelVariant(format_version: 1, base: "{base}",
                    overrides: [(target: "{target}", component: "{collider}", path: ".layer", value: (index: 7))],
                    added_components: [(target: "{target}", component: "{collider}", value: (layer: (index: 8)))],
                    record_edits: [(target: "{target}", field: "prefab_instance", value: Some({instance}))],
                )"#
                ),
                vec![4, 5, 6, 7, 8],
            ),
        ];
        for (name, text, expected) in fixtures {
            let root = regia_test_utils::TempDir::new("physics-variant-edits");
            std::fs::create_dir_all(root.join("assets")).expect("assets");
            std::fs::write(root.join("assets").join(name), &text).expect("variant");
            if name.ends_with(".levelvariant.ron") {
                regia_scene::level_variant::LevelVariantFile::from_ron_str(&text)
                    .expect("real level variant");
            } else {
                regia_scene::prefab_variant::PrefabVariantFile::from_ron_str(&text)
                    .expect("real prefab variant");
            }
            let uses = layer_uses(&root);
            assert_eq!(
                uses.keys().copied().collect::<Vec<_>>(),
                expected,
                "{name}: {uses:?}"
            );
            for records in uses.values() {
                assert!(
                    records
                        .iter()
                        .all(|u| u.file.ends_with(name) && u.entity.contains(target))
                );
            }
        }
    }

    /// Undo and redo of a matrix edit refuse when `config/physics.ron` changed on disk since the
    /// step wrote it (deleted included): the file is left alone and the step stays.
    #[test]
    fn undo_and_redo_never_overwrite_a_config_changed_on_disk() {
        use crate::command::{redo_world, undo_world};
        let root = regia_test_utils::unique_temp_dir("physics-matrix-undo-changed");
        let path = config_path(&root);
        let mut world = World::new();
        world.insert_resource(crate::command::UndoStack::new());
        let add = |name: &str| [MatrixEdit::AddLayer { name: name.into() }];
        let (_, command) = edit_matrix(&root, &add("props")).expect("edit");
        push_matrix_undo(&mut world, command.expect("an undo step"));
        let ours = std::fs::read(&path).expect("written");

        // The step created the file: its undo would delete it.
        std::fs::write(&path, "// from elsewhere").expect("outside change");
        assert!(!undo_world(&mut world), "the file changed on disk");
        assert_eq!(std::fs::read(&path).expect("file"), b"// from elsewhere");
        std::fs::write(&path, &ours).expect("back as it was");

        let (_, command) = edit_matrix(&root, &add("debris")).expect("second edit");
        push_matrix_undo(&mut world, command.expect("an undo step"));
        let second = std::fs::read(&path).expect("written");
        std::fs::remove_file(&path).expect("outside delete");
        assert!(!undo_world(&mut world), "the file is gone");
        assert!(!path.exists());
        std::fs::write(&path, &second).expect("back as it was");
        assert!(undo_world(&mut world));
        assert_eq!(std::fs::read(&path).expect("file"), ours);
        assert!(undo_world(&mut world));
        assert!(!path.exists(), "the step removes the file it created");

        std::fs::write(&path, "// from elsewhere").expect("outside create");
        assert!(!redo_world(&mut world), "a file appeared");
        assert_eq!(std::fs::read(&path).expect("file"), b"// from elsewhere");
        std::fs::remove_file(&path).expect("gone again");
        assert!(redo_world(&mut world));
        assert_eq!(std::fs::read(&path).expect("file"), ours);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The scan of the project's saved scenes ends when a folder links back to one above it, reads
    /// each scene once, and still reads the scenes of a linked folder.
    #[cfg(unix)]
    #[test]
    fn the_layer_scan_ends_on_a_folder_that_links_to_its_parent() {
        let root = regia_test_utils::unique_temp_dir("physics-matrix-link-loop");
        let shared = root.join("shared");
        let assets = root.join("assets");
        std::fs::create_dir_all(assets.join("a/b")).expect("dirs");
        std::fs::create_dir_all(&shared).expect("dirs");
        let scene = format!(
            r#"SceneFile(format_version: {}, entities: [(guid: "5a00000a-0000-4000-8000-00000000000a", components: {{ "regia_physics::components::Collider": (layer: (index: 3)) }})], resources: {{}})"#,
            regia_scene::format::SCENE_FORMAT_VERSION
        );
        std::fs::write(assets.join("a/one.level.ron"), &scene).expect("scene");
        std::fs::write(shared.join("two.level.ron"), &scene).expect("scene");
        for (target, link) in [
            (assets.clone(), assets.join("a/up")),
            (assets.clone(), assets.join("a/b/up")),
            (assets.join("a"), assets.join("a/b/again")),
            (shared.clone(), assets.join("linked")),
        ] {
            std::os::unix::fs::symlink(target, link).expect("link");
        }
        let uses = layer_uses(&root);
        let mut files: Vec<&str> = uses[&3].iter().map(|u| u.file.as_str()).collect();
        files.sort_unstable();
        assert_eq!(files, ["assets/a/one.level.ron", "assets/linked/two.level.ron"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
