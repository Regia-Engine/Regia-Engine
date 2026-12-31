// SPDX-License-Identifier: MPL-2.0
//! Entity references as text (ADR-13232): an entity's stable scene guid, or its hierarchy path,
//! copied from the Outliner row menu for scripts and agents and pasted into an entity reference
//! field.
//!
//! Three forms:
//!
//! - **guid**: the entity's `EntityGuid` in its usual text form
//!   (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`). Survives renames and moves.
//! - **path**: `/` then one segment per level from the root down, each the row's display name.
//!   `\`, `/` and `[` in a name are escaped with `\`. When earlier siblings (in Outliner order:
//!   by label, then id) share the name, the segment ends in `[n]`, the zero-based index among the
//!   same-named siblings; `[0]` is never written. Readable, but changes when a level is renamed
//!   or moved.
//! - **link**: [`LINK_PREFIX`] and the guid (`regia://entity/<guid>`): the guid in a form that
//!   stays recognizable inside a chat message or a bug report.
//!
//! [`resolve_reference`] reads every form back (a leading `/` means a path). The last copied
//! reference is kept in [`CopiedReference`], which the Inspector's **Paste reference** button and
//! `editor.entity_reference_paste` read. Building or resolving a path walks the Outliner tree:
//! it runs on a click or an agent call, never per frame.

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::id::Guid;
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_scene::prelude::EntityGuid;
use serde_json::{Value, json};

use crate::data_panels::PanelError;
use crate::hierarchy_ops::EntityKey;
use crate::outliner::{HierarchyNode, display_name, hierarchy_order};
use crate::viewport_agent::Handler;

const HINT: &str = "see book/agents/outliner.md";

/// What an entity link starts with; the entity's scene guid follows.
pub const LINK_PREFIX: &str = "regia://entity/";

/// Which text form a reference takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReferenceForm {
    /// The entity's scene guid.
    Guid,
    /// The entity's hierarchy path.
    Path,
    /// A link holding the entity's scene guid.
    Link,
}

impl ReferenceForm {
    /// The protocol name: `guid`, `path` or `link`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Guid => "guid",
            Self::Path => "path",
            Self::Link => "link",
        }
    }

    /// The form named `name`, if any.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "guid" => Some(Self::Guid),
            "path" => Some(Self::Path),
            "link" => Some(Self::Link),
            _ => None,
        }
    }
}

/// Why a reference could not be made or read. [`code`](Self::code) is the stable protocol code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReferenceError {
    /// The entity does not exist.
    #[error("entity {0:#x} does not exist")]
    EntityMissing(u64),
    /// A guid or a link was asked for an entity without a scene guid.
    #[error("entity {0:#x} has no scene guid; copy its path instead")]
    NoGuid(u64),
    /// A path was asked for an entity the Outliner does not list.
    #[error("entity {0:#x} is not listed in the Outliner, so it has no path")]
    NoPath(u64),
    /// The text is no guid, no link and no well-formed path.
    #[error("not an entity reference: {0}")]
    Malformed(String),
    /// The reference is well formed but names no live entity.
    #[error("no entity matches {0}")]
    NotFound(String),
}

impl ReferenceError {
    /// The lowercase protocol code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::EntityMissing(_) => "reference_entity_missing",
            Self::NoGuid(_) => "reference_no_guid",
            Self::NoPath(_) => "reference_no_path",
            Self::Malformed(_) => "reference_malformed",
            Self::NotFound(_) => "reference_not_found",
        }
    }

    fn rpc(&self) -> RpcError {
        PanelError::new(self.code(), self.to_string()).rpc(HINT)
    }
}

/// The last reference copied from the Outliner row menu or `editor.entity_reference_copy`.
#[derive(Resource, Debug, Clone, PartialEq, Eq)]
pub struct CopiedReference {
    /// The reference text, as placed on the system clipboard.
    pub text: String,
    /// Its form.
    pub form: ReferenceForm,
    /// The entity it named when copied.
    pub key: EntityKey,
}

/// Escapes one path segment: `\`, `/` and `[` gain a leading `\`.
fn escape_segment(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if matches!(c, '\\' | '/' | '[') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The Outliner-order chain of `(siblings, index)` from a root down to `entity`.
fn chain_to<'a>(
    nodes: &'a [HierarchyNode],
    entity: Entity,
    out: &mut Vec<(&'a [HierarchyNode], usize)>,
) -> bool {
    for (index, node) in nodes.iter().enumerate() {
        out.push((nodes, index));
        if node.entity == entity || chain_to(&node.children, entity, out) {
            return true;
        }
        out.pop();
    }
    false
}

/// `entity`'s reference text in `form`.
///
/// # Errors
/// [`ReferenceError::EntityMissing`], [`ReferenceError::NoGuid`] or [`ReferenceError::NoPath`].
pub fn entity_reference(
    world: &World,
    entity: Entity,
    form: ReferenceForm,
) -> Result<String, ReferenceError> {
    if world.get_entity(entity).is_err() {
        return Err(ReferenceError::EntityMissing(entity.to_bits()));
    }
    match form {
        ReferenceForm::Guid => world
            .get::<EntityGuid>(entity)
            .map(|guid| guid.0.to_string())
            .ok_or(ReferenceError::NoGuid(entity.to_bits())),
        ReferenceForm::Link => {
            let guid = entity_reference(world, entity, ReferenceForm::Guid)?;
            Ok(format!("{LINK_PREFIX}{guid}"))
        }
        ReferenceForm::Path => {
            let tree = hierarchy_order(world);
            let mut chain = Vec::new();
            if !chain_to(&tree, entity, &mut chain) {
                return Err(ReferenceError::NoPath(entity.to_bits()));
            }
            let mut path = String::new();
            for (siblings, index) in chain {
                let name = display_name(world, siblings[index].entity);
                let before = siblings[..index]
                    .iter()
                    .filter(|node| display_name(world, node.entity) == name)
                    .count();
                path.push('/');
                path.push_str(&escape_segment(&name));
                if before > 0 {
                    path.push_str(&format!("[{before}]"));
                }
            }
            Ok(path)
        }
    }
}

/// Splits a path (after its leading `/`) into `(name, index)` segments. A segment may be empty
/// (an entity named with an empty string); only an unescaped `/` separates segments.
fn parse_path(text: &str) -> Option<Vec<(String, usize)>> {
    let body = text.strip_prefix('/')?;
    let mut segments = Vec::new();
    let mut chars = body.chars();
    loop {
        let mut name = String::new();
        let mut index = 0usize;
        // The character that ended the segment: `Some('/')` when another segment follows.
        let ended = loop {
            match chars.next() {
                end @ (None | Some('/')) => break end,
                Some('\\') => name.push(chars.next()?),
                Some('[') => {
                    let mut digits = String::new();
                    loop {
                        match chars.next()? {
                            ']' => break,
                            d if d.is_ascii_digit() => digits.push(d),
                            _ => return None,
                        }
                    }
                    index = digits.parse().ok()?;
                    // `[n]` ends the segment.
                    match chars.next() {
                        end @ (None | Some('/')) => break end,
                        Some(_) => return None,
                    }
                }
                Some(c) => name.push(c),
            }
        };
        segments.push((name, index));
        if ended.is_none() {
            break;
        }
    }
    Some(segments)
}

/// The live entity `text` names, and the form it was written in.
///
/// # Errors
/// [`ReferenceError::Malformed`] or [`ReferenceError::NotFound`].
pub fn resolve_reference(world: &World, text: &str) -> Result<(Entity, ReferenceForm), ReferenceError> {
    let text = text.trim();
    if text.starts_with('/') {
        let segments = parse_path(text).ok_or_else(|| ReferenceError::Malformed(text.to_owned()))?;
        let tree = hierarchy_order(world);
        let mut level: &[HierarchyNode] = &tree;
        let mut found = None;
        for (name, index) in &segments {
            let node = level
                .iter()
                .filter(|node| display_name(world, node.entity) == *name)
                .nth(*index)
                .ok_or_else(|| ReferenceError::NotFound(text.to_owned()))?;
            found = Some(node.entity);
            level = &node.children;
        }
        found
            .map(|entity| (entity, ReferenceForm::Path))
            .ok_or_else(|| ReferenceError::Malformed(text.to_owned()))
    } else {
        let (id, form) = match text.strip_prefix(LINK_PREFIX) {
            Some(id) => (id, ReferenceForm::Link),
            None => (text, ReferenceForm::Guid),
        };
        let guid: Guid = id
            .parse()
            .map_err(|_| ReferenceError::Malformed(text.to_owned()))?;
        crate::hierarchy_ops::guid_entity(world, guid)
            .map(|entity| (entity, form))
            .ok_or_else(|| ReferenceError::NotFound(text.to_owned()))
    }
}

/// Whether `entity` can be referenced in `form` (a cheap check for menu enablement: a guid and
/// a link need `EntityGuid`; every listed row has a path).
#[must_use]
pub fn reference_available(world: &World, entity: Entity, form: ReferenceForm) -> bool {
    match form {
        ReferenceForm::Guid | ReferenceForm::Link => world.get::<EntityGuid>(entity).is_some(),
        ReferenceForm::Path => world.get_entity(entity).is_ok(),
    }
}

/// Makes `entity`'s reference in `form` the copied reference and returns its text (the caller
/// places it on the system clipboard).
///
/// # Errors
/// As [`entity_reference`].
pub fn copy_reference(
    world: &mut World,
    entity: Entity,
    form: ReferenceForm,
) -> Result<String, ReferenceError> {
    let text = entity_reference(world, entity, form)?;
    let key = EntityKey::capture(world, entity);
    world.insert_resource(CopiedReference {
        text: text.clone(),
        form,
        key,
    });
    Ok(text)
}

/// The entity the copied reference names, when it still exists under the id it had when copied
/// (a constant-time check the Inspector makes every frame; after a respawn the full lookup in
/// `editor.entity_reference_paste` still finds it by guid).
#[must_use]
pub fn copied_entity(world: &World) -> Option<Entity> {
    let copied = world.get_resource::<CopiedReference>()?;
    let entity = crate::command::entity_from_bits(copied.key.bits)?;
    world.get_entity(entity).ok()?;
    match copied.key.guid {
        Some(guid) => world
            .get::<EntityGuid>(entity)
            .is_some_and(|g| g.0 == guid)
            .then_some(entity),
        None => Some(entity),
    }
}

fn err(code: &str, message: impl Into<String>) -> RpcError {
    PanelError::new(code, message).rpc(HINT)
}

fn text<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::wrong_type(key, "a string"))
}

fn form_param(params: &Value) -> Result<ReferenceForm, RpcError> {
    match params.get("form") {
        None | Some(Value::Null) => Ok(ReferenceForm::Guid),
        Some(Value::String(name)) => ReferenceForm::from_name(name).ok_or_else(|| {
            err(
                "reference_bad_form",
                format!("form must be \"guid\", \"path\" or \"link\", not {name:?}"),
            )
        }),
        Some(_) => Err(RpcError::wrong_type("form", "\"guid\", \"path\" or \"link\"")),
    }
}

/// `editor.entity_reference_copy`.
fn copy_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::undo_agent::live_entity(world, params, "entity")?;
    let form = form_param(params)?;
    let reference = copy_reference(world, entity, form).map_err(|e| e.rpc())?;
    Ok(json!({
        "reference": reference,
        "form": form.name(),
        "entity": entity.to_bits(),
    }))
}

/// `editor.entity_reference_resolve`.
fn resolve_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let reference = text(params, "reference")?;
    let (entity, form) = resolve_reference(world, reference).map_err(|e| e.rpc())?;
    Ok(json!({ "entity": entity.to_bits(), "form": form.name() }))
}

/// `editor.entity_reference_paste`.
fn paste_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::undo_agent::live_entity(world, params, "entity")?;
    let component = text(params, "component")?;
    let field = text(params, "field")?;
    let target = match params.get("reference") {
        None | Some(Value::Null) => {
            let copied = world
                .get_resource::<CopiedReference>()
                .cloned()
                .ok_or_else(|| err("reference_none_copied", "no entity reference has been copied"))?;
            copied
                .key
                .resolve(world)
                .ok_or_else(|| ReferenceError::NotFound(copied.text.clone()).rpc())?
        }
        Some(Value::String(reference)) => resolve_reference(world, reference).map_err(|e| e.rpc())?.0,
        Some(_) => return Err(RpcError::wrong_type("reference", "a string")),
    };
    let before = crate::command::read_property(world, entity, component, field)
        .map_err(|e| err("reference_field_unknown", e.to_string()))?
        .try_downcast_ref::<Entity>()
        .copied()
        .ok_or_else(|| {
            err(
                "reference_field_not_entity",
                format!("{component}.{field} is not an entity reference field"),
            )
        })?;
    let mut undoable = world
        .get_resource_or_insert_with(crate::command::UndoStack::new)
        .undo_depth();
    if before != target {
        let report =
            crate::inspector::multi::edit_value(world, &[entity], component, field, Box::new(target))
                .map_err(|e| err(e.code, e.message))?;
        undoable = report.undo_depth;
    }
    Ok(json!({
        "before": before.to_bits(),
        "after": target.to_bits(),
        "changed": before != target,
        "undoable": undoable,
    }))
}

/// `editor.entity_reference_copy`, `editor.entity_reference_resolve` and
/// `editor.entity_reference_paste`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.entity_reference_copy",
                tool: "entity_reference_copy",
                description: "Copy an entity's reference, as the Outliner row menu's Copy reference (guid), Copy \
                    reference (path) and Copy link do: its stable scene guid, its hierarchy path (`/Parent/Child`, \
                    `[n]` after a name that earlier siblings share), or a link (`regia://entity/<guid>`). It becomes the copied reference that Paste reference and \
                    editor.entity_reference_paste use. Edits nothing in the level.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "integer",
                        required: true,
                        description: "The entity id.",
                    },
                    ParamSchema {
                        name: "form",
                        kind: "string",
                        required: false,
                        description: "\"guid\" (default), \"path\" or \"link\".",
                    },
                ],
                result: "{ reference, form, entity }",
                mutating: false,
                permission: Permission::Read,
            },
            copy_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.entity_reference_resolve",
                tool: "entity_reference_resolve",
                description: "The live entity a reference names: a scene guid, a link (`regia://entity/<guid>`), or a hierarchy path starting with `/`.",
                params: &[ParamSchema {
                    name: "reference",
                    kind: "string",
                    required: true,
                    description: "A guid, a link or a hierarchy path.",
                }],
                result: "{ entity, form }",
                mutating: false,
                permission: Permission::Read,
            },
            resolve_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.entity_reference_paste",
                tool: "entity_reference_paste",
                description: "Set an entity reference field to the entity a reference names, as the Inspector's \
                    Paste reference button does: one undo step (none when the field already holds it).",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "integer",
                        required: true,
                        description: "The entity whose component holds the field.",
                    },
                    ParamSchema {
                        name: "component",
                        kind: "string",
                        required: true,
                        description: "The component type path.",
                    },
                    ParamSchema {
                        name: "field",
                        kind: "string",
                        required: true,
                        description: "The reflect path of an entity reference field.",
                    },
                    ParamSchema {
                        name: "reference",
                        kind: "string",
                        required: false,
                        description: "A guid or a hierarchy path; absent = the copied reference.",
                    },
                ],
                result: "{ before, after, changed, undoable }",
                mutating: true,
                permission: Permission::EditScene,
            },
            paste_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_segments_escape_and_parse_back() {
        assert_eq!(escape_segment(r"a/b[c]\d"), r"a\/b\[c]\\d");
        assert_eq!(
            parse_path(r"/a\/b\[c]\\d/x[2]"),
            Some(vec![(r"a/b[c]\d".to_owned(), 0), ("x".to_owned(), 2)])
        );
        assert_eq!(parse_path("/root"), Some(vec![("root".to_owned(), 0)]));
        assert_eq!(parse_path("/"), Some(vec![(String::new(), 0)]));
        assert_eq!(
            parse_path("/a//b"),
            Some(vec![("a".to_owned(), 0), (String::new(), 0), ("b".to_owned(), 0)])
        );
        assert_eq!(parse_path("/a[x]"), None);
        assert_eq!(parse_path("/a[]"), None);
        assert_eq!(parse_path("/a[1]b"), None);
        assert_eq!(parse_path("/a\\"), None);
        assert_eq!(parse_path("/a\\/"), Some(vec![("a/".to_owned(), 0)]));
        assert_eq!(parse_path("a/b"), None);
    }

    #[test]
    fn forms_round_trip_their_names() {
        for form in [ReferenceForm::Guid, ReferenceForm::Path, ReferenceForm::Link] {
            assert_eq!(ReferenceForm::from_name(form.name()), Some(form));
        }
        assert_eq!(ReferenceForm::from_name("id"), None);
    }
}
