// SPDX-License-Identifier: MPL-2.0
//! Paste attributes by category (ADR-16776): copy one entity's components, then write only the
//! chosen categories of them ([`Category`]) onto other entities, as one undo step.
//!
//! The Edit menu's **Copy attributes** and **Paste attributes…** and the agent methods
//! `editor.copy_attributes` and `editor.paste_attributes` call [`copy`] and [`paste`].
//!
//! A component belongs to one category, except the few in `SPLITS`, whose fields belong to
//! different ones (a mesh component names both its mesh and its material). Components that say
//! which entity this is, or that the engine derives, are never copied (`never_copied`). A target
//! keeps every component that the source does not have.

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_ecs::reflect::std_traits::ReflectDefault;
use regia_ecs::reflect::{AppTypeRegistry, PartialReflect, ReflectComponent, ReflectPath};
use serde_json::{Value, json};

use super::multi::{
    EditError, map_command, must_clone, prefab_override_commands, refuse_feed_owned, require_alive, roll_back,
};
use super::reflect_ui::clone_concrete;
use crate::command::{AddComponent, CommandGroup, EditorCommand, SetProperty, apply_next, read_property};
use crate::l10n::EdStr;

/// An agent method handler.
type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// A group of attributes that is pasted together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Category {
    /// Position, rotation and scale, relative to the parent.
    Transform,
    /// Which mesh or primitive shape is drawn.
    Mesh,
    /// The material or material graph, and a primitive's color, roughness and metalness.
    Material,
    /// Lights and lightmap settings.
    Lighting,
    /// Visibility, cameras, volumes and other drawing settings.
    Rendering,
    /// Bodies, colliders, joints and physics materials.
    Physics,
    /// Sound sources and listeners.
    Audio,
    /// Animation players and rigs.
    Animation,
    /// Particle effects.
    Effects,
    /// Behavior and navigation.
    Ai,
    /// Everything else: tags, layers, gameplay and the game's own components.
    Gameplay,
}

impl Category {
    /// Every category, in the order the dialog lists them.
    pub const ALL: [Self; 11] = [
        Self::Transform,
        Self::Mesh,
        Self::Material,
        Self::Lighting,
        Self::Rendering,
        Self::Physics,
        Self::Audio,
        Self::Animation,
        Self::Effects,
        Self::Ai,
        Self::Gameplay,
    ];

    /// The name in the agent protocol.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Transform => "transform",
            Self::Mesh => "mesh",
            Self::Material => "material",
            Self::Lighting => "lighting",
            Self::Rendering => "rendering",
            Self::Physics => "physics",
            Self::Audio => "audio",
            Self::Animation => "animation",
            Self::Effects => "effects",
            Self::Ai => "ai",
            Self::Gameplay => "gameplay",
        }
    }

    /// The category named `id`.
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|category| category.id() == id)
    }

    /// The name in the dialog.
    #[must_use]
    pub fn label(self) -> EdStr {
        match self {
            Self::Transform => ed_str!("ed-inspector-paste-attributes-transform", "Transform"),
            Self::Mesh => ed_str!("ed-inspector-paste-attributes-mesh", "Mesh"),
            Self::Material => ed_str!("ed-inspector-paste-attributes-material", "Material"),
            Self::Lighting => ed_str!("ed-inspector-paste-attributes-lighting", "Lighting"),
            Self::Rendering => ed_str!("ed-inspector-paste-attributes-rendering", "Rendering"),
            Self::Physics => ed_str!("ed-inspector-paste-attributes-physics", "Physics"),
            Self::Audio => ed_str!("ed-inspector-paste-attributes-audio", "Audio"),
            Self::Animation => ed_str!("ed-inspector-paste-attributes-animation", "Animation"),
            Self::Effects => ed_str!("ed-inspector-paste-attributes-effects", "Effects"),
            Self::Ai => ed_str!("ed-inspector-paste-attributes-ai", "AI and navigation"),
            Self::Gameplay => ed_str!("ed-inspector-paste-attributes-gameplay", "Gameplay and other"),
        }
    }
}

/// A component whose fields belong to different categories.
struct Split {
    /// The component's type path.
    component: &'static str,
    /// Each copied field and its category; a field that is not listed (a format version) stays.
    fields: &'static [(&'static str, Category)],
}

/// The components that are pasted field by field.
const SPLITS: &[Split] = &[
    Split {
        component: "regia_render::runtime::MeshSource",
        fields: &[("mesh", Category::Mesh), ("material", Category::Material)],
    },
    Split {
        component: "regia_render::primitives::Primitive",
        fields: &[
            ("shape", Category::Mesh),
            ("color", Category::Material),
            ("roughness", Category::Material),
            ("metallic", Category::Material),
        ],
    },
];

fn split_of(component: &str) -> Option<&'static Split> {
    SPLITS.iter().find(|split| split.component == component)
}

/// Whether `component` (a type path) says which entity this is, where it belongs or what the
/// engine derived from it: copying it would make two entities claim one identity, or be
/// overwritten on the next frame.
fn never_copied(component: &str) -> bool {
    let (module, name) = component.rsplit_once("::").unwrap_or(("", component));
    let krate = module.split("::").next().unwrap_or(module);
    match krate {
        // Hierarchy links, the editor's own markers, and content-feed bookkeeping.
        "bevy_ecs" | "regia_editor" | "regia_agent" => true,
        "regia_scene" => matches!(
            name,
            "EntityGuid"
                | "Name"
                | "UniqueName"
                | "CreationOrdinal"
                | "EditorFolder"
                | "GlobalTransform"
                | "PreviousGlobalTransform"
                | "InheritedVisibility"
                | "ViewVisibility"
                | "ChildOrder"
                | "PrefabInstance"
                | "PrefabLink"
                | "PendingPrefab"
                | "PlacedLevel"
                | "LevelMember"
                | "Persistent"
                | "UnregisteredComponents"
                | "EmbeddedAssets"
                | "FeedOwned"
                | "FeedAttach"
                | "VisCell"
                | "CellMember"
                | "CellRenderHidden"
                | "StreamAutoMember"
                | "StreamFrozen"
                | "StreamGuarded"
                | "TerrainTileCollision"
        ),
        "regia_framework" => matches!(name, "SimId" | "LedgerSlot" | "HostChunk" | "HostChunkSocket"),
        "regia_nav" => name == "NavAgentState",
        "regia_render" => name == "MeshLodFade",
        _ => false,
    }
}

/// The category of a component that is pasted as a whole.
fn category_of(component: &str) -> Category {
    let (module, name) = component.rsplit_once("::").unwrap_or(("", component));
    let krate = module.split("::").next().unwrap_or(module);
    match (krate, name) {
        ("regia_scene", "Transform") => Category::Transform,
        ("regia_scene", "Visibility") => Category::Rendering,
        ("regia_scene", "LightmapSurface" | "GiMobility") => Category::Lighting,
        (
            "regia_render",
            "PointLight" | "DirectionalLight" | "SpotLight" | "RectLight" | "TubeLight" | "LightSourceSize"
            | "LightLayers" | "LightSourceLtc" | "LightProfile" | "LightmapReceiver",
        ) => Category::Lighting,
        ("regia_render", "MeshPaint") | ("regia_matgraph", _) => Category::Material,
        ("regia_render" | "regia_2d" | "regia_terrain", _) => Category::Rendering,
        ("regia_physics", _) => Category::Physics,
        ("regia_audio", _) => Category::Audio,
        ("regia_animation", _) => Category::Animation,
        ("regia_vfx", _) => Category::Effects,
        ("regia_ai" | "regia_nav", _) => Category::Ai,
        _ => Category::Gameplay,
    }
}

/// One copied component.
struct Part {
    /// The component's type path.
    component: String,
    /// The copied component.
    value: Box<dyn PartialReflect>,
}

impl Part {
    /// The categories this component's fields belong to, without repeats.
    fn categories(&self) -> Vec<Category> {
        let Some(split) = split_of(&self.component) else {
            return vec![category_of(&self.component)];
        };
        let mut out: Vec<Category> = split.fields.iter().map(|(_, category)| *category).collect();
        out.dedup();
        out
    }
}

/// The copied attributes. They stay until the next copy, for any number of pastes, also after the
/// source entity is gone.
#[derive(Resource, Default)]
pub struct AttributeClipboard {
    /// The source entity's name.
    source: String,
    parts: Vec<Part>,
}

impl AttributeClipboard {
    /// Whether nothing was copied.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    /// The name of the entity the attributes were copied from.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The categories that have something to paste, in [`Category::ALL`] order.
    #[must_use]
    pub fn categories(&self) -> Vec<Category> {
        Category::ALL
            .into_iter()
            .filter(|category| self.parts.iter().any(|part| part.categories().contains(category)))
            .collect()
    }

    /// Each category that has something to paste, with the type paths of its components.
    fn to_json(&self) -> Value {
        let categories: Vec<Value> = self
            .categories()
            .into_iter()
            .map(|category| {
                let components: Vec<&str> = self
                    .parts
                    .iter()
                    .filter(|part| part.categories().contains(&category))
                    .map(|part| part.component.as_str())
                    .collect();
                json!({ "category": category.id(), "components": components })
            })
            .collect();
        json!(categories)
    }
}

/// What a paste did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteReport {
    /// How many entities were pasted onto, each counted once.
    pub entities: usize,
    /// How many component or field values changed. `0` adds no undo step.
    pub changed: usize,
    /// The undo depth afterwards.
    pub undo_depth: usize,
}

/// Whether [`paste`] has something to write.
#[must_use]
pub fn can_paste(world: &World) -> bool {
    world
        .get_resource::<AttributeClipboard>()
        .is_some_and(|clip| !clip.is_empty())
}

/// Copies `entity`'s attributes for [`paste`]. The scene does not change.
///
/// # Errors
/// `not_found` when the entity does not exist, `nothing_to_copy` when it has no attribute that
/// can be copied; what was copied before stays.
pub fn copy(world: &mut World, entity: Entity) -> Result<(), EditError> {
    require_alive(world, &[entity])?;
    let registry = world.resource::<AppTypeRegistry>().clone();
    let registry = registry.read();
    let mut parts = Vec::new();
    let infos = world
        .inspect_entity(entity)
        .map_err(|_| EditError::new("not_found", format!("entity {} does not exist", entity.to_bits())))?;
    for info in infos.map(|(_, info)| info) {
        let Some(registration) = info.type_id().and_then(|id| registry.get(id)) else {
            continue;
        };
        let component = registration.type_info().type_path();
        let Some(data) = registration.data::<ReflectComponent>() else {
            continue;
        };
        if never_copied(component) {
            continue;
        }
        let Some(value) = world
            .get_entity(entity)
            .ok()
            .and_then(|entity| data.reflect(entity))
            .and_then(|value| clone_concrete(&registry, value.as_partial_reflect()))
        else {
            tracing::warn!(target: "regia_editor", "copy attributes: {component} cannot be cloned");
            continue;
        };
        parts.push(Part {
            component: component.to_owned(),
            value,
        });
    }
    if parts.is_empty() {
        return Err(EditError::new(
            "nothing_to_copy",
            "the entity has no attributes to copy",
        ));
    }
    parts.sort_by(|a, b| a.component.cmp(&b.component));
    let source = world
        .get::<regia_scene::prelude::Name>(entity)
        .map_or_else(|| entity.to_string(), |name| name.as_str().to_owned());
    world.insert_resource(AttributeClipboard { source, parts });
    Ok(())
}

/// The value at `path` of `value` (`""` = all of it).
fn at<'a>(value: &'a dyn PartialReflect, path: &str) -> Option<&'a dyn PartialReflect> {
    if path.is_empty() {
        Some(value)
    } else {
        path.reflect_element(value).ok()
    }
}

/// The writes of one paste, captured before any of them runs. A component's writes on every
/// target are kept together, for the prefab override lists.
#[derive(Default)]
struct Plan {
    writes: Vec<(String, Vec<SetProperty>)>,
    adds: Vec<AddComponent>,
}

impl Plan {
    fn new(world: &World, targets: &[Entity], categories: &[Category]) -> Result<Self, EditError> {
        let clip = world
            .get_resource::<AttributeClipboard>()
            .filter(|clip| !clip.is_empty())
            .ok_or_else(|| EditError::new("clipboard_empty", "no attributes were copied"))?;
        let mut plan = Self::default();
        for part in &clip.parts {
            let mut writes = Vec::new();
            let fields: Vec<&'static str> = match split_of(&part.component) {
                Some(split) => split
                    .fields
                    .iter()
                    .filter(|(_, category)| categories.contains(category))
                    .map(|(field, _)| *field)
                    .collect(),
                None if categories.contains(&category_of(&part.component)) => vec![""],
                None => Vec::new(),
            };
            if fields.is_empty() {
                continue;
            }
            for target in targets {
                let Ok(current) = read_property(world, *target, &part.component, "") else {
                    if let Some(value) = new_component(world, part, categories, &fields)? {
                        plan.adds.push(
                            AddComponent::capture(world, *target, &part.component, value)
                                .map_err(map_command)?,
                        );
                    }
                    continue;
                };
                for field in &fields {
                    let Some(new) = at(part.value.as_ref(), field) else {
                        continue;
                    };
                    let same = at(current.as_ref(), field)
                        .is_some_and(|old| old.reflect_partial_eq(new) == Some(true));
                    if same {
                        continue;
                    }
                    let mut write =
                        SetProperty::capture(world, *target, &part.component, field, must_clone(new)?)
                            .map_err(map_command)?;
                    write.coalesce = false;
                    writes.push(write);
                }
            }
            if !writes.is_empty() {
                plan.writes.push((part.component.clone(), writes));
            }
        }
        Ok(plan)
    }

    /// Runs every write. Returns the applied commands, oldest first.
    fn run(self, world: &mut World) -> Result<Vec<Box<dyn EditorCommand>>, EditError> {
        let mut done: Vec<Box<dyn EditorCommand>> = Vec::new();
        for (component, writes) in self.writes {
            // The override lists of the prefab instances are updated by this call already.
            match prefab_override_commands(world, &component, &writes) {
                Ok(overrides) => done.extend(overrides),
                Err(error) => {
                    roll_back(world, done);
                    return Err(error);
                }
            }
            for write in writes {
                apply_next(world, &mut done, Box::new(write));
            }
        }
        for add in self.adds {
            apply_next(world, &mut done, Box::new(add));
        }
        Ok(done)
    }
}

/// The component to add to a target that lacks `part`'s. A component pasted field by field is
/// added only for its first field, the one that makes it what it is (a material alone has nothing
/// to be drawn on), and starts from its default.
fn new_component(
    world: &World,
    part: &Part,
    categories: &[Category],
    fields: &[&'static str],
) -> Result<Option<Box<dyn PartialReflect>>, EditError> {
    let Some(split) = split_of(&part.component) else {
        return must_clone(part.value.as_ref()).map(Some);
    };
    if !split
        .fields
        .first()
        .is_some_and(|(_, category)| categories.contains(category))
    {
        return Ok(None);
    }
    let registry = world.resource::<AppTypeRegistry>().clone();
    let registry = registry.read();
    let mut value = registry
        .get_with_type_path(&part.component)
        .and_then(|registration| registration.data::<ReflectDefault>())
        .map(|default| default.default().into_partial_reflect())
        .ok_or_else(|| {
            EditError::new(
                "value_mismatch",
                format!("{} has no reflected default", part.component),
            )
        })?;
    for field in fields {
        let Some(new) = at(part.value.as_ref(), field) else {
            continue;
        };
        field
            .reflect_element_mut(value.as_mut())
            .map_err(|err| EditError::new("value_mismatch", err.to_string()))?
            .try_apply(new)
            .map_err(|err| EditError::new("value_mismatch", err.to_string()))?;
    }
    Ok(Some(value))
}

/// Writes the chosen `categories` of the copied attributes onto `targets` as one undo step. A
/// component that a target lacks is added; components and categories that were not chosen stay as
/// they are. On an error nothing changes.
///
/// # Errors
/// `entities_empty`, `categories_empty`, `clipboard_empty`, `not_found`, `feed_owned`, or
/// `value_mismatch` when a value cannot be written.
pub fn paste(
    world: &mut World,
    targets: &[Entity],
    categories: &[Category],
) -> Result<PasteReport, EditError> {
    let _span = tracing::debug_span!(target: "regia_editor", "paste_attributes").entered();
    if targets.is_empty() {
        return Err(EditError::new("entities_empty", "entities is empty"));
    }
    if categories.is_empty() {
        return Err(EditError::new("categories_empty", "categories is empty"));
    }
    let mut seen = std::collections::HashSet::new();
    let targets: Vec<Entity> = targets
        .iter()
        .copied()
        .filter(|target| seen.insert(*target))
        .collect();
    require_alive(world, &targets)?;
    refuse_feed_owned(world, &targets)?;
    let done = Plan::new(world, &targets, categories)?.run(world)?;
    // An override list that changes is part of the write beside it, not a changed value.
    let changed = done
        .iter()
        .filter(|command| {
            let command: &dyn std::any::Any = command.as_ref();
            command.is::<SetProperty>() || command.is::<AddComponent>()
        })
        .count();
    let undo_depth = if done.is_empty() {
        world
            .get_resource::<crate::command::UndoStack>()
            .map_or(0, crate::command::UndoStack::undo_depth)
    } else {
        let mut group = CommandGroup::new(format!("Paste attributes ({})", ids(categories).join(", ")));
        for command in done {
            group.push(command);
        }
        crate::undo_agent::push_discrete(world, Box::new(group))
    };
    Ok(PasteReport {
        entities: targets.len(),
        changed,
        undo_depth,
    })
}

fn ids(categories: &[Category]) -> Vec<&'static str> {
    categories.iter().map(|category| category.id()).collect()
}

// ---------------------------------------------------------------------------------------------
// The dialog

/// The Paste attributes dialog: open or not, and the categories that are off. A category is on
/// until it is switched off, and the choice is kept for the next paste.
#[derive(Resource, Debug, Clone, Default)]
pub struct PasteAttributesDialog {
    /// The dialog is on screen.
    pub open: bool,
    off: Vec<Category>,
}

/// Opens the Paste attributes dialog. Answers the categories it offers.
///
/// # Errors
/// `clipboard_empty` when no attributes were copied.
pub fn open_dialog(world: &mut World) -> Result<Vec<Category>, EditError> {
    let categories = world
        .get_resource::<AttributeClipboard>()
        .map(AttributeClipboard::categories)
        .filter(|categories| !categories.is_empty())
        .ok_or_else(|| EditError::new("clipboard_empty", "no attributes were copied"))?;
    world
        .get_resource_or_insert_with(PasteAttributesDialog::default)
        .open = true;
    Ok(categories)
}

/// Draws the Paste attributes dialog when it is open. It pastes onto the selection as it is when
/// Paste is pressed. Answers a toast line.
pub fn window(ctx: &egui::Context, world: &mut World) -> Option<String> {
    use crate::agent_parity as parity;
    if !world
        .get_resource::<PasteAttributesDialog>()
        .is_some_and(|dialog| dialog.open)
    {
        return None;
    }
    let (source, categories) = world
        .get_resource::<AttributeClipboard>()
        .map(|clip| (clip.source().to_owned(), clip.categories()))
        .unwrap_or_default();
    let mut dialog = world
        .get_resource::<PasteAttributesDialog>()
        .cloned()
        .unwrap_or_default();
    let targets: Vec<Entity> = world
        .get_resource::<crate::selection::Selection>()
        .map(|selection| selection.entities().to_vec())
        .unwrap_or_default();
    let mut paste_now = false;
    crate::dialog_chrome::dialog(tr!("ed-inspector-paste-attributes-title", "Paste attributes"))
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.label(tr!(
                "ed-inspector-paste-attributes-from-to",
                "From { $source } to the selection. Selected: { $count }",
                source = source,
                count = targets.len()
            ));
            for category in &categories {
                let mut on = !dialog.off.contains(category);
                if ui.checkbox(&mut on, category.label().text()).changed() {
                    dialog.off.retain(|other| other != category);
                    if !on {
                        dialog.off.push(*category);
                    }
                }
            }
            let ready = !targets.is_empty() && categories.iter().any(|c| !dialog.off.contains(c));
            crate::dialog_chrome::footer(ui, |ui| {
                let accept_first = crate::window_session::accept_first(world);
                for accept in [accept_first, !accept_first] {
                    let (action, kind) = if accept {
                        (
                            &parity::PASTE_ATTRIBUTES_APPLY,
                            crate::controls::ButtonKind::Primary,
                        )
                    } else {
                        (
                            &parity::PASTE_ATTRIBUTES_CANCEL,
                            crate::controls::ButtonKind::Secondary,
                        )
                    };
                    let clicked = ui
                        .add_enabled_ui(!accept || ready, |ui| {
                            parity::action_button_styled(ui, action, kind, None).clicked()
                        })
                        .inner;
                    if clicked {
                        paste_now = accept;
                        dialog.open = false;
                    }
                }
            });
        });
    let chosen: Vec<Category> = categories
        .into_iter()
        .filter(|category| !dialog.off.contains(category))
        .collect();
    world.insert_resource(dialog);
    if !paste_now {
        return None;
    }
    crate::command::pending_text::flush(world);
    if let Err(refused) = crate::command::write_check(world) {
        return Some(refused.to_string());
    }
    let done =
        crate::command::guarded_write(world, "Paste attributes", |world| paste(world, &targets, &chosen));
    Some(match done {
        Ok(Ok(report)) => tr!(
            "ed-inspector-paste-attributes-done",
            "Pasted attributes. Changed values: { $count }",
            count = report.changed
        ),
        Ok(Err(error)) => error.message,
        Err(refused) => refused.to_string(),
    })
}

// ---------------------------------------------------------------------------------------------
// Agent methods

/// The agent error for `err`, with its code as the `reason`.
fn rpc(err: EditError) -> RpcError {
    let mut rpc = if err.code == "not_found" {
        RpcError::not_found(
            err.message,
            "use scene.query_entities; an undo may have removed it (editor.history shows the stack)",
        )
    } else {
        RpcError::invalid_params(err.message)
    };
    if err.code != "not_found" {
        match rpc.data.as_mut() {
            Some(Value::Object(data)) => {
                data.insert("reason".into(), Value::String(err.code.to_owned()));
            }
            _ => rpc.data = Some(json!({ "reason": err.code })),
        }
    }
    rpc
}

fn live(world: &World, id: &Value) -> Result<Entity, RpcError> {
    let bits = id
        .as_u64()
        .ok_or_else(|| RpcError::invalid_params("an entity id must be an unsigned integer"))?;
    crate::command::resolve_entity(world, bits).ok_or_else(|| {
        rpc(EditError::new(
            "not_found",
            format!("entity {bits} does not exist"),
        ))
    })
}

/// The `name` array of the parameters.
fn array<'a>(params: &'a Value, name: &str) -> Result<&'a Vec<Value>, RpcError> {
    params
        .get(name)
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be an array")))
}

/// `editor.copy_attributes`.
fn editor_copy_attributes(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = live(world, params.get("entity").unwrap_or(&Value::Null))?;
    copy(world, entity).map_err(rpc)?;
    let categories = world
        .get_resource::<AttributeClipboard>()
        .map_or(Value::Null, AttributeClipboard::to_json);
    Ok(json!({ "entity": entity.to_bits(), "categories": categories }))
}

/// `editor.paste_attributes`.
fn editor_paste_attributes(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let targets = array(params, "entities")?
        .iter()
        .map(|id| live(world, id))
        .collect::<Result<Vec<_>, _>>()?;
    let mut categories = Vec::new();
    for item in array(params, "categories")? {
        let category = item.as_str().and_then(Category::parse).ok_or_else(|| {
            rpc(EditError::new(
                "unknown_category",
                format!(
                    "no category {item}; the categories are {}",
                    ids(&Category::ALL).join(", ")
                ),
            ))
        })?;
        if !categories.contains(&category) {
            categories.push(category);
        }
    }
    let report = paste(world, &targets, &categories).map_err(rpc)?;
    Ok(json!({
        "entities": report.entities,
        "categories": ids(&categories),
        "changed": report.changed,
        "undoable": report.undo_depth,
    }))
}

/// The agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.copy_attributes",
                tool: "copy_attributes",
                description: "Copies an entity's components for editor.paste_attributes (Edit > Copy \
                    attributes). Answers the categories that can be pasted and the components in \
                    each. The scene does not change.",
                params: &[ParamSchema {
                    name: "entity",
                    kind: "integer",
                    required: true,
                    description: "The entity to copy from.",
                }],
                result: "{ entity, categories: [{ category, components }] }",
                mutating: false,
                permission: Permission::Read,
            },
            editor_copy_attributes as Handler,
        ),
        (
            MethodSchema {
                name: "editor.paste_attributes",
                tool: "paste_attributes",
                description: "Writes the chosen categories of the copied attributes onto entities, one \
                    undo step for all of them. A component the target lacks is added; everything else \
                    stays. Refused with reason clipboard_empty, unknown_category, categories_empty, \
                    entities_empty or feed_owned, and then nothing changes.",
                params: &[
                    ParamSchema {
                        name: "entities",
                        kind: "array",
                        required: true,
                        description: "The entities to paste onto.",
                    },
                    ParamSchema {
                        name: "categories",
                        kind: "array",
                        required: true,
                        description: "Any of transform, mesh, material, lighting, rendering, physics, \
                            audio, animation, effects, ai, gameplay.",
                    },
                ],
                result: "{ entities, categories, changed, undoable }",
                mutating: true,
                permission: Permission::EditScene,
            },
            editor_paste_attributes as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use regia_core::math::Vec3;
    use regia_render::MeshSource;
    use regia_render::primitives::{Primitive, PrimitiveShape};
    use regia_scene::prelude::{Name, Transform};

    use super::*;
    use crate::command::{HistoryDirection, UndoStack};

    fn world() -> World {
        let mut world = World::new();
        let registry = AppTypeRegistry::default();
        {
            let mut registry = registry.write();
            registry.register::<Transform>();
            registry.register::<Name>();
            registry.register::<MeshSource>();
            registry.register::<Primitive>();
            registry.register::<regia_physics::RigidBody>();
        }
        world.insert_resource(registry);
        world.insert_resource(UndoStack::new());
        world
    }

    fn undo(world: &mut World) {
        let outcome = crate::command::step_world(world, HistoryDirection::Undo);
        assert!(
            matches!(outcome, crate::command::HistoryOutcome::Stepped(_)),
            "one step to undo"
        );
    }

    fn depth(world: &World) -> usize {
        world.resource::<UndoStack>().undo_depth()
    }

    #[test]
    fn a_mesh_and_its_material_are_pasted_apart() {
        let mut world = world();
        let source = world.spawn(MeshSource::new("a.gltf", "red.material.ron")).id();
        let target = world.spawn(MeshSource::new("b.gltf", "blue.material.ron")).id();
        copy(&mut world, source).expect("copy");
        let report = paste(&mut world, &[target, target], &[Category::Material]).expect("paste");
        assert_eq!((report.entities, report.changed, report.undo_depth), (1, 1, 1));
        assert_eq!(
            world.get::<MeshSource>(target),
            Some(&MeshSource::new("b.gltf", "red.material.ron"))
        );
        undo(&mut world);
        assert_eq!(
            world.get::<MeshSource>(target),
            Some(&MeshSource::new("b.gltf", "blue.material.ron"))
        );
    }

    #[test]
    fn a_missing_mesh_is_added_without_the_material_that_was_not_chosen() {
        let mut world = world();
        let source = world.spawn(MeshSource::new("a.gltf", "red.material.ron")).id();
        let target = world.spawn_empty().id();
        copy(&mut world, source).expect("copy");
        let report = paste(&mut world, &[target], &[Category::Material]).expect("paste");
        assert_eq!((report.changed, depth(&world)), (0, 0), "nothing to put it on");
        paste(&mut world, &[target], &[Category::Mesh]).expect("paste");
        assert_eq!(
            world.get::<MeshSource>(target),
            Some(&MeshSource::new("a.gltf", ""))
        );
        undo(&mut world);
        assert_eq!(world.get::<MeshSource>(target), None);
    }

    #[test]
    fn a_primitive_keeps_its_shape_when_its_look_is_pasted() {
        let mut world = world();
        let mut red = Primitive::new(PrimitiveShape::default());
        red.color = [1.0, 0.0, 0.0, 1.0];
        red.metallic = 1.0;
        let source = world.spawn(red.clone()).id();
        let plain = Primitive::default();
        let target = world.spawn(plain.clone()).id();
        copy(&mut world, source).expect("copy");
        paste(&mut world, &[target], &[Category::Material]).expect("paste");
        let pasted = world.get::<Primitive>(target).expect("primitive");
        assert_eq!(pasted.shape, plain.shape);
        assert_eq!((pasted.color, pasted.metallic), (red.color, red.metallic));
    }

    #[test]
    fn equal_values_add_no_undo_step_and_identity_is_not_copied() {
        let mut world = world();
        let source = world
            .spawn((
                Name::new("Source"),
                Transform::from_translation(Vec3::new(1.0, 2.0, 3.0)),
            ))
            .id();
        let target = world
            .spawn((
                Name::new("Target"),
                Transform::from_translation(Vec3::new(1.0, 2.0, 3.0)),
            ))
            .id();
        copy(&mut world, source).expect("copy");
        let report = paste(&mut world, &[target], &Category::ALL).expect("paste");
        assert_eq!((report.changed, depth(&world)), (0, 0));
        assert_eq!(world.get::<Name>(target).map(Name::as_str), Some("Target"));
    }

    #[test]
    fn a_refused_paste_changes_nothing() {
        let mut world = world();
        let source = world
            .spawn(Transform::from_translation(Vec3::new(1.0, 2.0, 3.0)))
            .id();
        let target = world.spawn(Transform::IDENTITY).id();
        let code = |result: Result<PasteReport, EditError>| result.expect_err("refused").code;
        assert_eq!(
            code(paste(&mut world, &[target], &[Category::Transform])),
            "clipboard_empty"
        );
        copy(&mut world, source).expect("copy");
        assert_eq!(
            code(paste(&mut world, &[], &[Category::Transform])),
            "entities_empty"
        );
        assert_eq!(code(paste(&mut world, &[target], &[])), "categories_empty");
        let gone = world.spawn_empty().id();
        world.despawn(gone);
        assert_eq!(
            code(paste(&mut world, &[target, gone], &[Category::Transform])),
            "not_found"
        );
        assert_eq!(world.get::<Transform>(target), Some(&Transform::IDENTITY));
        assert_eq!(depth(&world), 0);
        let unknown = editor_paste_attributes(
            &mut world,
            &json!({ "entities": [target.to_bits()], "categories": ["colour"] }),
        )
        .expect_err("refused");
        assert_eq!(
            unknown.data.and_then(|data| data.get("reason").cloned()),
            Some(json!("unknown_category"))
        );
    }

    #[test]
    fn copying_lists_the_categories_and_an_empty_entity_keeps_the_last_copy() {
        let mut world = world();
        let source = world
            .spawn((
                Transform::IDENTITY,
                MeshSource::new("a.gltf", "red.material.ron"),
                regia_physics::RigidBody::default(),
            ))
            .id();
        copy(&mut world, source).expect("copy");
        let categories = world.resource::<AttributeClipboard>().categories();
        for wanted in [
            Category::Transform,
            Category::Mesh,
            Category::Material,
            Category::Physics,
        ] {
            assert!(categories.contains(&wanted), "{wanted:?} in {categories:?}");
        }
        assert_eq!(open_dialog(&mut world).expect("open"), categories);
        let empty = world.spawn(Name::new("Empty")).id();
        assert_eq!(
            copy(&mut world, empty).expect_err("nothing").code,
            "nothing_to_copy"
        );
        assert!(can_paste(&world));
    }
}
