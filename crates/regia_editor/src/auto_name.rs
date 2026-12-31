// SPDX-License-Identifier: MPL-2.0
//! Names entities after what they are (ADR-16857): the Outliner's Name from content and
//! `editor.outliner_auto_name`.
//!
//! An entity is named after the first of these it has:
//!
//! 1. its mesh: the file of a [`MeshSource`] without folder and extension, the named part of a
//!    `file.glb#mesh/part` reference, a built-in mesh ("Cube") or a [`Primitive`]'s shape;
//! 2. its material's file, when it names a material and no mesh;
//! 3. its main component: the role the Outliner's row icon shows ("Point Light").
//!
//! An entity with none of them, or without a level name, stays as it is. Names stay distinct: an
//! entity whose name some other entity of the level has gets the first free of `name 2`, `name 3`,
//! …, and one already named after its content keeps its number, so naming twice changes nothing.

use std::collections::{HashMap, HashSet};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_render::MeshSource;
use regia_render::primitives::Primitive;
use regia_scene::kind::roles::{Role, classify_entity};
use regia_scene::prelude::Name;
use serde_json::{Value, json};

use crate::command::UndoStack;
use crate::rename_many::{RenameManyError, RenameRow};

/// What a name was taken from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameSource {
    /// The mesh or primitive shape.
    Mesh,
    /// The material file.
    Material,
    /// The main component.
    Component,
}

impl NameSource {
    /// The protocol name (`mesh`, `material`, `component`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Mesh => "mesh",
            Self::Material => "material",
            Self::Component => "component",
        }
    }
}

/// The planned names of a batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoNamePlan {
    /// One row per entity, in order (duplicates dropped); a row never has an error.
    pub rows: Vec<RenameRow>,
    /// What each row's name was taken from; `None` = nothing to name it after, the name stays.
    pub sources: Vec<Option<NameSource>>,
}

impl AutoNamePlan {
    /// How many entities have nothing to be named after.
    #[must_use]
    pub fn skipped(&self) -> usize {
        self.sources.iter().filter(|source| source.is_none()).count()
    }
}

/// A file name without its extension; a `.ron` file also loses the kind before it
/// (`oak.material.ron` is `oak`).
fn stem(file: &str) -> &str {
    fn cut(name: &str) -> Option<(&str, &str)> {
        name.rsplit_once('.').filter(|(stem, _)| !stem.is_empty())
    }
    match cut(file) {
        Some((rest, extension)) if extension.eq_ignore_ascii_case("ron") => {
            cut(rest).map_or(rest, |(stem, _)| stem)
        }
        Some((stem, _)) => stem,
        None => file,
    }
}

/// The readable name in an asset reference; `None` for an empty one and for an asset id.
fn asset_name(reference: &str) -> Option<String> {
    let reference = reference.trim();
    if let Some(shape) = reference.strip_prefix("builtin:") {
        return title(shape);
    }
    if reference.starts_with("asset:") {
        return None;
    }
    let (path, fragment) = reference.split_once('#').unwrap_or((reference, ""));
    // `mesh/Body/primitive_0`: the kind, then names; an index says less than the file does.
    let part = fragment.split('/').skip(1).filter(|part| {
        !part.trim().is_empty()
            && !part.starts_with("primitive_")
            && !part.bytes().all(|byte| byte.is_ascii_digit())
    });
    let name = match part.last() {
        Some(part) => part,
        None => stem(path.rsplit(['/', '\\']).next().unwrap_or(path)),
    };
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// `conical_frustum` as "Conical Frustum"; `None` when nothing is left.
fn title(id: &str) -> Option<String> {
    let words: Vec<String> = id
        .split(['_', ' '])
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect::<String>()
            })
        })
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

/// The name an entity of this role gets.
const fn role_name(role: Role) -> &'static str {
    match role {
        Role::Sun => "Directional Light",
        Role::Spot => "Spot Light",
        Role::Point => "Point Light",
        Role::Camera => "Camera",
        Role::Decal => "Decal",
        Role::Audio => "Audio",
        Role::Character => "Character",
        Role::Vehicle => "Vehicle",
        Role::Trigger => "Trigger",
        Role::Body => "Body",
        Role::Mesh => "Mesh",
        Role::Collider => "Collider",
        Role::Terrain => "Terrain",
        Role::Probe => "Reflection Probe",
        Role::Spline => "Spline",
        Role::Volume => "Volume",
        Role::Ui => "UI",
    }
}

/// What `entity` would be called after its content, before numbering.
#[must_use]
pub fn content_name(world: &World, entity: Entity) -> Option<(String, NameSource)> {
    let source = world.get::<MeshSource>(entity);
    let mesh = source.and_then(|source| asset_name(&source.mesh)).or_else(|| {
        world
            .get::<Primitive>(entity)
            .and_then(|primitive| title(primitive.shape.kind()))
    });
    if let Some(name) = mesh {
        return Some((name, NameSource::Mesh));
    }
    if let Some(name) = source.and_then(|source| asset_name(&source.material)) {
        return Some((name, NameSource::Material));
    }
    classify_entity(world, entity)
        .role
        .map(|role| (role_name(role).to_string(), NameSource::Component))
}

/// Whether `name` is `base` or a numbered `base` (`base 2`, `base 3`, …).
fn is_numbered(name: &str, base: &str) -> bool {
    match name.strip_prefix(base) {
        Some("") => true,
        Some(rest) => rest.strip_prefix(' ').is_some_and(|digits| {
            digits
                .parse::<usize>()
                .is_ok_and(|n| n >= 2 && n.to_string() == digits)
        }),
        None => false,
    }
}

/// The names `entities` get from their content (in order, duplicates dropped).
///
/// # Errors
/// When no entity is given or one is missing.
pub fn plan_auto_name(world: &World, entities: &[Entity]) -> Result<AutoNamePlan, RenameManyError> {
    let _span = tracing::info_span!("auto_name::plan", entities = entities.len()).entered();
    if entities.is_empty() {
        return Err(RenameManyError::NoEntities);
    }
    let mut seen = HashSet::with_capacity(entities.len());
    let mut rows: Vec<RenameRow> = Vec::with_capacity(entities.len());
    let mut found: Vec<Option<(String, NameSource)>> = Vec::with_capacity(entities.len());
    for &entity in entities {
        if world.get_entity(entity).is_err() || crate::visibility::is_hidden(world, entity) {
            return Err(RenameManyError::EntityMissing(entity.to_bits()));
        }
        if !seen.insert(entity) {
            continue;
        }
        let old = crate::outliner::display_name(world, entity);
        let named = world.get::<Name>(entity).is_some();
        found.push(named.then(|| content_name(world, entity)).flatten());
        rows.push(RenameRow {
            entity,
            new: old.clone(),
            old,
            error: None,
        });
    }

    // Names that stay: those of the rest of the level and of the entities with nothing to name
    // them after.
    let renamed: HashSet<Entity> = rows
        .iter()
        .zip(&found)
        .filter(|(_, content)| content.is_some())
        .map(|(row, _)| row.entity)
        .collect();
    let mut taken: HashSet<String> = world
        .iter_entities()
        .filter(|entity| !renamed.contains(&entity.id()))
        .filter_map(|entity| entity.get::<Name>().map(|name| name.as_str().to_string()))
        .collect();
    let mut open: Vec<bool> = Vec::with_capacity(rows.len());
    for (row, content) in rows.iter().zip(&found) {
        let keeps = match content {
            Some((base, _)) => is_numbered(&row.old, base) && taken.insert(row.old.clone()),
            None => true,
        };
        open.push(!keeps);
    }
    // The next number to try per name, so naming a thousand copies is not quadratic.
    let mut next: HashMap<&str, usize> = HashMap::new();
    for ((row, content), open) in rows.iter_mut().zip(&found).zip(open) {
        let Some((base, _)) = content.as_ref().filter(|_| open) else {
            continue;
        };
        let number = next.entry(base.as_str()).or_insert(1);
        row.new = loop {
            let name = if *number == 1 {
                base.clone()
            } else {
                format!("{base} {number}")
            };
            *number += 1;
            if taken.insert(name.clone()) {
                break name;
            }
        };
    }
    drop(next);
    Ok(AutoNamePlan {
        rows,
        sources: found
            .into_iter()
            .map(|content| content.map(|(_, source)| source))
            .collect(),
    })
}

/// Names `entities` after their content as one undo step; nothing is pushed when no name changes.
/// Returns the plan it carried out.
///
/// # Errors
/// As [`plan_auto_name`], and [`RenameManyError::Command`] (nothing renamed) when an undo command
/// could not be built.
pub fn auto_name(world: &mut World, entities: &[Entity]) -> Result<AutoNamePlan, RenameManyError> {
    let plan = plan_auto_name(world, entities)?;
    crate::rename_many::apply_rows(world, &plan.rows, "Auto-name")?;
    Ok(plan)
}

/// The Outliner menu's Name from content on `entities`.
pub fn run(world: &mut World, entities: &[Entity]) -> String {
    match auto_name(world, entities) {
        Ok(plan) => {
            let count = plan.rows.iter().filter(|row| row.changes()).count();
            format!("Named {count}")
        }
        Err(err) => {
            tracing::warn!(target: "regia_editor", "name from content: {err} ({})", err.code());
            err.to_string()
        }
    }
}

/// Names the editor selection (the `outliner.auto_name` palette command).
pub fn run_on_selection(world: &mut World) -> String {
    let selected: Vec<Entity> = world
        .get_resource::<crate::selection::Selection>()
        .map(|selection| selection.entities().to_vec())
        .unwrap_or_default();
    if selected.is_empty() {
        return "Nothing selected".to_owned();
    }
    run(world, &selected)
}

/// `editor.outliner_auto_name`: preview or apply names taken from the content.
fn auto_name_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entities = crate::hierarchy_agent::entities_param(world, params)?;
    crate::hierarchy_ops::validate_entities(world, &entities)
        .map_err(|err| crate::hierarchy_agent::hierarchy_rpc_error(&err))?;
    let preview = crate::rename_many::bool_param(params, "preview", false)?;
    let plan = if preview {
        plan_auto_name(world, &entities)
    } else {
        auto_name(world, &entities)
    }
    .map_err(|err| crate::rename_many::rename_rpc_error(&err, None))?;
    let renamed = if preview {
        0
    } else {
        plan.rows.iter().filter(|row| row.changes()).count()
    };
    let rows: Vec<Value> = plan
        .rows
        .iter()
        .zip(&plan.sources)
        .map(|(row, source)| {
            json!({
                "entity": row.entity.to_bits(),
                "old": row.old,
                "new": row.new,
                "from": source.map(NameSource::name),
            })
        })
        .collect();
    Ok(json!({
        "rows": rows,
        "renamed": renamed,
        "skipped": plan.skipped(),
        "preview": preview,
        "undoable": world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth),
    }))
}

/// Naming from content (`editor.outliner_auto_name`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    vec![(
        MethodSchema {
            name: "editor.outliner_auto_name",
            tool: "outliner_auto_name",
            description: "Name entities after their content, as the Outliner's Name from content does: the mesh \
                (file, part or shape), else the material file, else the main component (Point Light). A name \
                another entity of the level has gets a number (rock, rock 2). An entity with none of these \
                keeps its name (from: null, counted in skipped). Applies as one undo step, or with preview: \
                true only returns the rows. Invalid entities carry data.hierarchy_error.",
            params: &[
                ParamSchema {
                    name: "entities",
                    kind: "array",
                    required: false,
                    description: "Entity ids, in numbering order; absent = the editor selection.",
                },
                ParamSchema {
                    name: "preview",
                    kind: "boolean",
                    required: false,
                    description: "Only plan: return the rows, rename nothing (default false).",
                },
            ],
            result: "{ rows: [{ entity, old, new, from: mesh | material | component | null }], renamed, skipped, \
                preview, undoable }",
            mutating: true,
            permission: Permission::EditScene,
        },
        auto_name_method as crate::viewport_agent::Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{redo_world, undo_world};
    use regia_render::primitives::PrimitiveShape;
    use regia_scene::prelude::{EntityGuid, Transform};

    fn app() -> regia_app::App {
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        app.init_resource::<UndoStack>();
        app
    }

    fn spawn(world: &mut World, name: &str, content: impl Bundle) -> Entity {
        world
            .spawn((
                Name::new(name.to_string()),
                Transform::default(),
                EntityGuid::new_random(),
                content,
            ))
            .id()
    }

    fn mesh(path: &str) -> MeshSource {
        MeshSource::new(path, "")
    }

    fn names(world: &World, entities: &[Entity]) -> Vec<String> {
        entities
            .iter()
            .map(|&entity| crate::outliner::display_name(world, entity))
            .collect()
    }

    #[test]
    fn asset_references_give_readable_names() {
        for (reference, expected) in [
            ("assets/props/wooden_crate.glb", Some("wooden_crate")),
            ("assets/rock.v2.glb", Some("rock.v2")),
            ("assets/mat/oak.material.ron", Some("oak")),
            ("assets/mat/oak.matgraph.ron", Some("oak")),
            ("assets/plain.ron", Some("plain")),
            ("assets/no_extension", Some("no_extension")),
            ("assets/.hidden", Some(".hidden")),
            ("assets/robot.glb#mesh/body/primitive_0", Some("body")),
            ("assets/robot.glb#mesh/0", Some("robot")),
            ("assets/robot.glb#", Some("robot")),
            ("builtin:cube", Some("Cube")),
            ("builtin:", None),
            ("asset:0123456789abcdef", None),
            ("assets/", None),
            ("  ", None),
            ("", None),
        ] {
            assert_eq!(asset_name(reference).as_deref(), expected, "{reference:?}");
        }
    }

    #[test]
    fn the_mesh_comes_before_the_material_and_the_material_before_the_component() {
        let mut app = app();
        let world = app.world_mut();
        let both = spawn(
            world,
            "a",
            MeshSource::new("assets/a.glb", "assets/b.material.ron"),
        );
        let shape = spawn(
            world,
            "b",
            Primitive {
                shape: PrimitiveShape::Sphere {
                    radius: 1.0,
                    sectors: 16,
                    stacks: 8,
                },
                ..Primitive::default()
            },
        );
        let unreadable = spawn(
            world,
            "c",
            MeshSource::new("asset:0123456789abcdef", "assets/b.material.ron"),
        );
        assert_eq!(
            content_name(world, both),
            Some(("a".to_string(), NameSource::Mesh))
        );
        assert_eq!(
            content_name(world, shape),
            Some(("Sphere".to_string(), NameSource::Mesh))
        );
        assert_eq!(
            content_name(world, unreadable),
            Some(("b".to_string(), NameSource::Material))
        );
        let empty = spawn(world, "d", ());
        assert_eq!(content_name(world, empty), None);
    }

    #[test]
    fn names_avoid_the_rest_of_the_level_and_number_in_order() {
        let mut app = app();
        let world = app.world_mut();
        let outside = spawn(world, "rock", ());
        // Has nothing to be named after, so its name stays and is not given away.
        let kept = spawn(world, "rock 3", ());
        let rocks: Vec<Entity> = (0..3)
            .map(|i| spawn(world, &format!("Entity {i}"), mesh("assets/rock.glb")))
            .collect();
        let batch = [rocks[0], kept, rocks[1], rocks[0], rocks[2]];
        let plan = auto_name(world, &batch).expect("named");
        assert_eq!(plan.rows.len(), 4, "a repeated entity is named once");
        assert_eq!(plan.skipped(), 1);
        assert_eq!(names(world, &rocks), ["rock 2", "rock 4", "rock 5"]);
        assert_eq!(names(world, &[outside, kept]), ["rock", "rock 3"]);
    }

    #[test]
    fn an_entity_named_after_its_content_keeps_its_number() {
        let mut app = app();
        let world = app.world_mut();
        let new = spawn(world, "Entity", mesh("assets/rock.glb"));
        let first = spawn(world, "rock", mesh("assets/rock.glb"));
        let ninth = spawn(world, "rock 9", mesh("assets/rock.glb"));
        let twin = spawn(world, "rock 9", mesh("assets/rock.glb"));
        let batch = [new, first, ninth, twin];
        auto_name(world, &batch).expect("named");
        assert_eq!(names(world, &batch), ["rock 2", "rock", "rock 9", "rock 3"]);
        let depth = world.resource::<UndoStack>().undo_depth();
        // Any order: nothing left to change, and no empty undo step.
        let plan = auto_name(world, &[twin, ninth, first, new]).expect("named");
        assert!(plan.rows.iter().all(|row| !row.changes()));
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
        for (name, numbered) in [
            ("rock", true),
            ("rock 2", true),
            ("rock 1", false),
            ("rock 02", false),
            ("rock two", false),
            ("rocket", false),
        ] {
            assert_eq!(is_numbered(name, "rock"), numbered, "{name}");
        }
    }

    #[test]
    fn a_batch_is_one_undo_step() {
        let mut app = app();
        let world = app.world_mut();
        let batch: Vec<Entity> = (0..20)
            .map(|i| spawn(world, &format!("Entity {i}"), mesh("builtin:cube")))
            .collect();
        let old = names(world, &batch);
        auto_name(world, &batch).expect("named");
        let new = names(world, &batch);
        assert_eq!(
            (new[0].as_str(), new[1].as_str(), new[19].as_str()),
            ("Cube", "Cube 2", "Cube 20")
        );
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
        undo_world(world);
        assert_eq!(names(world, &batch), old);
        redo_world(world);
        assert_eq!(names(world, &batch), new);
    }

    #[test]
    fn nothing_and_a_missing_entity_are_refused() {
        let mut app = app();
        let world = app.world_mut();
        assert_eq!(plan_auto_name(world, &[]), Err(RenameManyError::NoEntities));
        let rock = spawn(world, "Entity", mesh("assets/rock.glb"));
        let gone = spawn(world, "Gone", ());
        world.despawn(gone);
        assert_eq!(
            auto_name(world, &[rock, gone]),
            Err(RenameManyError::EntityMissing(gone.to_bits()))
        );
        assert_eq!(names(world, &[rock]), ["Entity"]);
    }
}
