// SPDX-License-Identifier: MPL-2.0
//! Drag-and-drop payloads and target verdicts shared by the editor panels.
//!
//! egui payloads must be `Any + Send + Sync`; entities and asset paths cross as plain data.

use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::World;
use regia_ecs::reflect::{AppTypeRegistry, PartialReflect, ReflectComponent, ReflectRef, TypeInfo};

use crate::command::entity_from_bits;
use crate::data_panels::PanelError;
use crate::inspector::impls::asset_drop_verdict;
use crate::selection::Selection;

/// An entity dragged from the Outliner (drop on another row to reparent).
#[derive(Debug, Clone)]
pub struct EntityDrag {
    /// The dragged entity as bits.
    pub entity: u64,
}

impl EntityDrag {
    /// The dragged entity, when the id is still valid.
    #[must_use]
    pub fn entity(&self) -> Option<Entity> {
        entity_from_bits(self.entity)
    }
}

/// What kind of asset a content-browser drag carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContentKind {
    /// A `.level.ron` (drop → open).
    Level,
    /// A `.prefab.ron` (drop → spawn an instance).
    Prefab,
    /// A `.gltf` or `.glb` (drop → an entity with `MeshSource`; a hidden part gets the renderer).
    Mesh,
    /// A material, a sound, or any other asset. A material assigns the mesh under the cursor.
    /// A sound spawns an emitter. Anything else is not placed and gives no toast.
    Other,
}

/// An asset dragged from the Content Browser (drop into the viewport to spawn/open).
#[derive(Debug, Clone)]
pub struct ContentDrag {
    /// Project-relative path (`assets/...`).
    pub path: String,
    /// What the asset is.
    pub kind: ContentKind,
}

/// Maps a project-relative asset path to its drag kind by extension.
#[must_use]
pub fn kind_of_path(path: &str) -> ContentKind {
    // Import lowercases the extension check, so `Hero.GLB` is a mesh like `hero.glb`.
    let path = path.to_ascii_lowercase();
    if path.ends_with(".level.ron") {
        ContentKind::Level
    } else if path.ends_with(".prefab.ron") || path.ends_with(".variant.ron") {
        ContentKind::Prefab
    } else if path.ends_with(".gltf") || path.ends_with(".glb") {
        ContentKind::Mesh
    } else {
        ContentKind::Other
    }
}

/// The stable name of a drag kind (`level`, `prefab`, `mesh`, `other`).
#[must_use]
pub fn kind_name(kind: ContentKind) -> &'static str {
    match kind {
        ContentKind::Level => "level",
        ContentKind::Prefab => "prefab",
        ContentKind::Mesh => "mesh",
        ContentKind::Other => "other",
    }
}

/// One of the two payloads the Content Browser and Outliner send to editor targets.
#[derive(Debug, Clone, Copy)]
pub enum DropPayload<'a> {
    /// A Content Browser asset.
    Asset(&'a ContentDrag),
    /// The source Outliner row. A hierarchy target can expand it to the current selection.
    Entity(Entity),
}

/// Where a drop is being considered. The receiving panel owns its screen coordinates.
#[derive(Debug, Clone, Copy)]
pub enum DropTarget<'a> {
    /// Drop onto an entity row in the Outliner.
    OutlinerRow {
        /// The destination entity.
        entity: Entity,
        /// Selection used to expand an entity drag.
        selection: &'a Selection,
    },
    /// An Outliner grouping row without a destination entity.
    OutlinerHeading,
    /// A single asset field, using its `@AssetFilter`.
    AssetField(&'a str),
    /// The material graph canvas.
    MaterialGraph,
    /// The logic graph canvas. Its asset filter comes from the available node fields.
    LogicGraph {
        /// The accepted asset filter, if the target offers an asset field.
        asset_filter: Option<&'a str>,
    },
    /// The sequence timeline.
    SequenceTimeline,
    /// The animation blend space grid.
    BlendSpace {
        /// The filter for the clips the grid can use.
        clip_filter: &'a str,
    },
    /// An effect graph mesh drop zone.
    EffectGraph,
    /// The procedural graph canvas. A mesh becomes one `spawn.mesh` node.
    ProceduralGraph,
    /// The DSP graph canvas. An audio patch becomes one patch-parameter modulator.
    DspGraph,
    /// The animation blend-tree graph canvas. A cooked clip becomes one clip node.
    AnimBlendGraph,
}

/// An asset that can be placed as an entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildAsset {
    /// A prefab or prefab variant instance.
    Prefab,
    /// A mesh source with the asset's import settings.
    Mesh,
    /// A spatial sound emitter.
    Sound,
}

/// A writable string field matching an asset.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct AssetField {
    /// The registered component type path.
    pub component: &'static str,
    /// The dotted path of the field within the component.
    pub field: String,
}

/// Work the receiving panel may perform when the drop is committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropAction {
    /// Move the given entities under the destination row.
    Reparent(Vec<Entity>),
    /// Spawn a child, or spawn and bind a sequence track for a timeline target.
    Spawn(ChildAsset),
    /// Assign the asset to one of these fields on the destination row.
    Assign(Vec<AssetField>),
    /// Use the asset in the target field, graph, or blend space.
    UseAsset,
    /// Create a material function call.
    CallMaterialFunction,
    /// Use the entity as a graph reference or timeline binding.
    UseEntity(Entity),
}

/// The proposed action for a drop, or a stable reason and a human-readable refusal.
pub type DropVerdict = Result<DropAction, PanelError>;

/// Checks a payload against a target without editing the world or reading files.
///
/// # Errors
///
/// Returns a refusal when the target or payload is unavailable or they are incompatible.
pub fn drop_verdict(world: &World, target: DropTarget<'_>, payload: DropPayload<'_>) -> DropVerdict {
    match (target, payload) {
        (DropTarget::OutlinerRow { entity, .. }, DropPayload::Asset(asset)) => {
            outliner_asset_verdict(world, entity, asset)
        }
        (DropTarget::OutlinerHeading, DropPayload::Asset(_)) => Err(PanelError::new(
            "drop_requires_entity_row",
            tr!("ed-dnd-requires-entity-row", "Drop the asset onto an entity row."),
        )),
        (DropTarget::OutlinerRow { entity, selection }, DropPayload::Entity(dragged)) => {
            check_entity(world, entity)?;
            check_entity(world, dragged)?;
            let entities = crate::hierarchy_ops::drag_set(selection, dragged);
            if entities
                .iter()
                .any(|&child| crate::outliner::reparent_creates_cycle(world, child, entity))
            {
                return Err(PanelError::new(
                    "drop_reparent_cycle",
                    tr!(
                        "ed-dnd-reparent-cycle",
                        "This move would create a hierarchy cycle."
                    ),
                ));
            }
            Ok(DropAction::Reparent(entities))
        }
        (DropTarget::AssetField(filter), DropPayload::Asset(asset))
        | (
            DropTarget::LogicGraph {
                asset_filter: Some(filter),
            },
            DropPayload::Asset(asset),
        )
        | (DropTarget::BlendSpace { clip_filter: filter }, DropPayload::Asset(asset)) => {
            filtered_asset(asset, filter).map(|()| DropAction::UseAsset)
        }
        (DropTarget::MaterialGraph, DropPayload::Asset(asset)) => {
            filtered_asset(asset, "texture, *.matfunc.ron")?;
            if asset_drop_verdict("*.matfunc.ron", &asset.path, asset.kind).is_ok() {
                Ok(DropAction::CallMaterialFunction)
            } else {
                Ok(DropAction::UseAsset)
            }
        }
        (DropTarget::SequenceTimeline, DropPayload::Asset(asset)) => {
            filtered_asset(asset, "prefab").map(|()| DropAction::Spawn(ChildAsset::Prefab))
        }
        (DropTarget::EffectGraph, DropPayload::Asset(asset)) => {
            filtered_asset(asset, "mesh").map(|()| DropAction::UseAsset)
        }
        (DropTarget::ProceduralGraph, DropPayload::Asset(asset)) => {
            filtered_asset(asset, "mesh").map(|()| DropAction::UseAsset)
        }
        (DropTarget::DspGraph, DropPayload::Asset(asset)) => {
            filtered_asset(asset, "*.audiopatch.ron").map(|()| DropAction::UseAsset)
        }
        (DropTarget::AnimBlendGraph, DropPayload::Asset(asset)) => {
            filtered_asset(asset, "*.cooked").map(|()| DropAction::UseAsset)
        }
        (DropTarget::LogicGraph { .. } | DropTarget::SequenceTimeline, DropPayload::Entity(entity)) => {
            check_entity(world, entity)?;
            Ok(DropAction::UseEntity(entity))
        }
        _ => Err(PanelError::new(
            "drop_incompatible_payload",
            tr!(
                "ed-dnd-incompatible-payload",
                "This target cannot use the dragged item."
            ),
        )),
    }
}

fn check_entity(world: &World, entity: Entity) -> Result<(), PanelError> {
    if world.get_entity(entity).is_ok() && !crate::visibility::is_hidden(world, entity) {
        Ok(())
    } else {
        Err(PanelError::new(
            "drop_entity_not_found",
            tr!("ed-dnd-entity-not-found", "The Outliner entity is unavailable."),
        ))
    }
}

fn filtered_asset(asset: &ContentDrag, filter: &str) -> Result<(), PanelError> {
    asset_drop_verdict(filter, &asset.path, asset.kind).map_err(|_| {
        PanelError::new(
            "drop_asset_filter",
            tr!(
                "ed-dnd-asset-filter",
                "{ $path } does not match the asset filter { $filter }.",
                path = &asset.path,
                filter = filter
            ),
        )
    })
}

fn outliner_asset_verdict(world: &World, entity: Entity, asset: &ContentDrag) -> DropVerdict {
    check_entity(world, entity)?;
    match asset.kind {
        ContentKind::Prefab => return Ok(DropAction::Spawn(ChildAsset::Prefab)),
        ContentKind::Mesh => return Ok(DropAction::Spawn(ChildAsset::Mesh)),
        ContentKind::Other if crate::content::is_sound_path(&asset.path) => {
            return Ok(DropAction::Spawn(ChildAsset::Sound));
        }
        _ => {}
    }
    let fields = matching_fields(world, entity, asset);
    if fields.is_empty() {
        Err(PanelError::new(
            "drop_no_matching_field",
            tr!(
                "ed-dnd-no-matching-field",
                "This entity has no editable field that accepts { $path }.",
                path = &asset.path
            ),
        ))
    } else {
        Ok(DropAction::Assign(fields))
    }
}

fn matching_fields(world: &World, entity: Entity, asset: &ContentDrag) -> Vec<AssetField> {
    let (Ok(entity), Some(types)) = (world.get_entity(entity), world.get_resource::<AppTypeRegistry>())
    else {
        return Vec::new();
    };
    let registry = types.read();
    let mut matching = Vec::new();
    let mut path = String::new();
    for id in entity.archetype().components().iter() {
        let Some(type_id) = world
            .components()
            .get_info(*id)
            .filter(|info| info.mutable())
            .and_then(|info| info.type_id())
        else {
            continue;
        };
        let Some(registration) = registry.get(type_id) else {
            continue;
        };
        let component = registration.type_info().type_path();
        if crate::inspector::is_structural(component) {
            continue;
        }
        if let Some(value) = registration
            .data::<ReflectComponent>()
            .and_then(|data| data.reflect(entity))
        {
            visit_asset_fields(
                value.as_partial_reflect(),
                component,
                asset,
                &mut path,
                &mut matching,
            );
        }
    }
    matching.sort_unstable();
    matching
}

fn visit_asset_fields(
    value: &dyn PartialReflect,
    component: &'static str,
    asset: &ContentDrag,
    path: &mut String,
    matching: &mut Vec<AssetField>,
) {
    let (Some(TypeInfo::Struct(info)), ReflectRef::Struct(fields)) =
        (value.get_represented_type_info(), value.reflect_ref())
    else {
        return;
    };
    for field in info.iter() {
        let attrs = regia_ecs::attrs::EditorAttrs::from_custom(field.custom_attributes());
        if attrs.hidden
            || attrs.read_only
            || attrs.button.is_some()
            || attrs.edit_condition.is_some_and(|condition| {
                crate::inspector::condition::evaluate(condition, value) == Some(false)
            })
        {
            continue;
        }
        let Some(child) = fields.field(field.name()) else {
            continue;
        };
        let prefix_len = path.len();
        if prefix_len != 0 {
            path.push('.');
        }
        path.push_str(field.name());
        if child.try_downcast_ref::<String>().is_some()
            && attrs
                .asset_filter
                .is_some_and(|filter| asset_drop_verdict(filter, &asset.path, asset.kind).is_ok())
        {
            matching.push(AssetField {
                component,
                field: path.clone(),
            });
        } else if matches!(child.reflect_ref(), ReflectRef::Struct(_)) {
            visit_asset_fields(child, component, asset, path, matching);
        }
        path.truncate(prefix_len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_of_path_ignores_extension_case() {
        assert_eq!(kind_of_path("assets/Arena.LEVEL.RON"), ContentKind::Level);
        assert_eq!(kind_of_path("assets/Crate.PREFAB.RON"), ContentKind::Prefab);
        assert_eq!(kind_of_path("assets/Hero.GLB"), ContentKind::Mesh);
        assert_eq!(kind_of_path("assets/notes.txt"), ContentKind::Other);
    }

    #[test]
    fn drop_targets_share_asset_matching_and_choose_target_specific_actions() {
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let asset = |target, path: &str| {
            let drag = ContentDrag {
                path: path.to_owned(),
                kind: kind_of_path(path),
            };
            drop_verdict(&world, target, DropPayload::Asset(&drag))
        };
        assert_eq!(
            asset(DropTarget::MaterialGraph, "assets/A.PNG"),
            Ok(DropAction::UseAsset)
        );
        assert_eq!(
            asset(DropTarget::MaterialGraph, "assets/UV.matfunc.ron"),
            Ok(DropAction::CallMaterialFunction)
        );
        assert_eq!(
            asset(DropTarget::SequenceTimeline, "assets/Building.variant.ron"),
            Ok(DropAction::Spawn(ChildAsset::Prefab))
        );
        assert_eq!(
            asset(DropTarget::EffectGraph, "assets/Particle.GLB"),
            Ok(DropAction::UseAsset)
        );
        assert_eq!(
            asset(
                DropTarget::BlendSpace {
                    clip_filter: "*.clip.ron"
                },
                "assets/Run.clip.ron"
            ),
            Ok(DropAction::UseAsset)
        );
        assert_eq!(
            asset(
                DropTarget::LogicGraph {
                    asset_filter: Some("texture")
                },
                "assets/A.PNG"
            ),
            asset(DropTarget::AssetField("texture"), "assets/A.PNG")
        );
        assert_eq!(
            asset(DropTarget::SequenceTimeline, "assets/A.PNG")
                .expect_err("a sequence cannot bind a texture")
                .code,
            "drop_asset_filter"
        );
        assert_eq!(
            drop_verdict(&world, DropTarget::SequenceTimeline, DropPayload::Entity(entity)),
            Ok(DropAction::UseEntity(entity))
        );
        assert_eq!(
            drop_verdict(&world, DropTarget::EffectGraph, DropPayload::Entity(entity))
                .expect_err("a mesh asset is required")
                .code,
            "drop_incompatible_payload"
        );
        assert_eq!(
            asset(DropTarget::ProceduralGraph, "assets/Rock.GLB"),
            Ok(DropAction::UseAsset)
        );
        assert_eq!(
            asset(DropTarget::ProceduralGraph, "assets/A.PNG")
                .expect_err("a procedural graph takes a mesh")
                .code,
            "drop_asset_filter"
        );
        assert_eq!(
            asset(DropTarget::DspGraph, "assets/audio/rover.audiopatch.ron"),
            Ok(DropAction::UseAsset)
        );
        assert_eq!(
            asset(DropTarget::AnimBlendGraph, "assets/anim/Walk.cooked"),
            Ok(DropAction::UseAsset)
        );
        assert_eq!(
            asset(DropTarget::AnimBlendGraph, "assets/Rock.GLB")
                .expect_err("a blend graph takes a cooked clip")
                .code,
            "drop_asset_filter"
        );
    }
}
