// SPDX-License-Identifier: MPL-2.0
//! Jump to an object from the command palette (ADR-16754): paste an object's id or link, press
//! Enter, and the object is selected and framed.
//!
//! [`find_object`] reads what people paste: a guid, an Outliner path (`/Parent/Child`), a link
//! (`regia://entity/<guid>`, also inside a sentence) or an entity id, with quotes, backticks, angle
//! brackets and spaces around it. The palette puts the object in one row above the commands and
//! looks it up only when the query changes: a path walks the Outliner tree. Reference text is made
//! by [`crate::entity_reference`].
//!
//! Agent surface: `editor.goto_object` and the `object` field of `editor.command`
//! (`book/agents/keyboard-and-palette.md`).

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::data_panels::PanelError;
use crate::entity_reference::{LINK_PREFIX, ReferenceError, resolve_reference};
use crate::selection::{SelectMode, Selection};
use crate::viewport_agent::Handler;

const HINT: &str = "see book/agents/keyboard-and-palette.md";

/// The reference in pasted `text`: the link when it holds one, else the text without the quotes,
/// backticks, angle brackets and spaces around it.
fn reference_in(text: &str) -> &str {
    if let Some(start) = text.find(LINK_PREFIX) {
        let link = &text[start..];
        let id_end = link[LINK_PREFIX.len()..]
            .find(|c: char| !c.is_ascii_hexdigit() && c != '-')
            .map_or(link.len(), |end| LINK_PREFIX.len() + end);
        return &link[..id_end];
    }
    text.trim_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>'))
}

/// The entity id `text` spells, in decimal or as `0x…`.
fn entity_id(text: &str) -> Option<u64> {
    match text.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// Whether the palette may jump to `entity`: a scene object, not one of the editor's own.
fn is_object(world: &World, entity: Entity) -> bool {
    !crate::visibility::is_hidden(world, entity) && crate::visibility::is_user_entity(world, entity)
}

/// The object pasted `text` refers to. `None` when the text is not an object reference, so the
/// palette treats it as a command query; a number is a reference only when that entity exists and
/// is a scene object.
///
/// # Errors
/// [`ReferenceError::NotFound`] when the text is a reference and no object has it.
pub fn find_object(world: &World, text: &str) -> Option<Result<Entity, ReferenceError>> {
    let reference = reference_in(text);
    if let Some(id) = entity_id(reference) {
        return crate::command::resolve_entity(world, id)
            .filter(|entity| is_object(world, *entity))
            .map(Ok);
    }
    match resolve_reference(world, reference) {
        Ok((entity, _)) if is_object(world, entity) => Some(Ok(entity)),
        Ok(_) => Some(Err(ReferenceError::NotFound(reference.to_owned()))),
        Err(ReferenceError::Malformed(_)) => None,
        Err(error) => Some(Err(error)),
    }
}

/// Selects `entity` alone and, with `frame`, moves the main viewport's camera to it.
pub fn go_to(world: &mut World, entity: Entity, frame: bool) {
    let mut selection = world
        .get_resource_or_insert_with::<Selection>(Selection::default)
        .clone();
    selection.select(entity, SelectMode::Replace);
    world.insert_resource(selection);
    if frame {
        crate::command_palette::frame_selection(world);
    }
}

// ---------------------------------------------------------------------------------------------
// The palette's row

/// What the palette's query refers to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ObjectRow {
    /// An object, with its Outliner name.
    Found {
        /// The object.
        entity: Entity,
        /// Its name in the Outliner.
        name: String,
    },
    /// A reference no object has.
    Missing,
}

/// The row of the last query, kept while the query stays the same.
#[derive(Resource, Debug, Clone, Default)]
struct ObjectRowCache {
    query: String,
    row: Option<ObjectRow>,
}

/// The object row for `query`, looked up when the query changed or the object is gone.
pub(crate) fn row_for(world: &mut World, query: &str) -> Option<ObjectRow> {
    if let Some(cache) = world.get_resource::<ObjectRowCache>()
        && cache.query == query
        && !matches!(&cache.row, Some(ObjectRow::Found { entity, .. }) if world.get_entity(*entity).is_err())
    {
        return cache.row.clone();
    }
    let _span = tracing::debug_span!("editor.object_row").entered();
    let row = find_object(world, query).map(|found| match found {
        Ok(entity) => ObjectRow::Found {
            entity,
            name: crate::outliner::display_name(world, entity),
        },
        Err(_) => ObjectRow::Missing,
    });
    world.insert_resource(ObjectRowCache {
        query: query.to_owned(),
        row: row.clone(),
    });
    row
}

/// Forgets the looked-up row, so the next opened palette looks its query up again.
pub(crate) fn forget_row(world: &mut World) {
    world.remove_resource::<ObjectRowCache>();
}

/// Goes to a found row's object and returns the status line.
pub(crate) fn run_row(world: &mut World, row: &ObjectRow) -> Option<String> {
    let ObjectRow::Found { entity, name } = row else {
        return None;
    };
    if world.get_entity(*entity).is_err() {
        return None;
    }
    go_to(world, *entity, true);
    Some(tr!(
        "ed-object-jump-selected",
        "Selected { $name }",
        name = name.as_str()
    ))
}

// ---------------------------------------------------------------------------------------------
// Agent surface

/// The `object` field of `editor.command`: what `query` refers to, or null.
pub(crate) fn object_json(world: &World, query: &str) -> Value {
    match find_object(world, query) {
        Some(Ok(entity)) => json!({
            "entity": entity.to_bits(),
            "name": crate::outliner::display_name(world, entity),
        }),
        _ => Value::Null,
    }
}

/// `editor.goto_object { reference, frame? }`.
fn goto_object(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let text = params
        .get("reference")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::wrong_type("reference", "a string"))?;
    let frame = match params.get("frame") {
        None | Some(Value::Null) => true,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| RpcError::wrong_type("frame", "a boolean"))?,
    };
    let entity = match find_object(world, text) {
        Some(Ok(entity)) => entity,
        Some(Err(error)) => return Err(PanelError::new(error.code(), error.to_string()).rpc(HINT)),
        None if entity_id(reference_in(text)).is_some() => {
            let error = ReferenceError::NotFound(reference_in(text).to_owned());
            return Err(PanelError::new(error.code(), error.to_string()).rpc(HINT));
        }
        None => {
            let error = ReferenceError::Malformed(text.to_owned());
            return Err(PanelError::new(error.code(), error.to_string()).rpc(HINT));
        }
    };
    go_to(world, entity, frame);
    Ok(json!({
        "entity": entity.to_bits(),
        "name": crate::outliner::display_name(world, entity),
        "framed": frame,
    }))
}

/// The module's agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.goto_object",
            tool: "goto_object",
            description: "Select one object by a reference and frame it in the main viewport, as pasting the reference into the command palette and pressing Enter does. The reference is a scene guid, a link (regia://entity/<guid>, also inside other text), an Outliner path (/Parent/Child) or an entity id in decimal or 0x hex; quotes, backticks and angle brackets around it are ignored. reference_malformed when the text is none of these, reference_not_found when no scene object has it.",
            params: &[
                ParamSchema {
                    name: "reference",
                    kind: "string",
                    required: true,
                    description: "The object's guid, link, Outliner path or entity id.",
                },
                ParamSchema {
                    name: "frame",
                    kind: "boolean",
                    required: false,
                    description: "Move the main viewport's camera to the object. Default true.",
                },
            ],
            result: "{ entity, name, framed }",
            mutating: true,
            permission: Permission::EditScene,
        },
        goto_object as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::math::Vec3;
    use regia_scene::prelude::{EntityGuid, GlobalTransform, Name, Transform};

    const GUID: &str = "0f9b8c1e-52a4-4a59-9d0c-6f2f6d1f3a77";

    fn world_with_lamp() -> (World, Entity) {
        let mut world = World::new();
        let guid = GUID.parse().map(EntityGuid).unwrap_or_else(|_| unreachable!());
        let transform = Transform::from_translation(Vec3::new(40.0, 2.0, -7.0));
        // This world runs no propagation, so the lamp starts with the world transform framing reads.
        let lamp = world
            .spawn((
                Name::new("Lamp"),
                guid,
                transform,
                GlobalTransform(transform.compute_affine()),
            ))
            .id();
        (world, lamp)
    }

    #[test]
    fn pasted_text_is_cleaned_before_it_is_read() {
        let link = format!("{LINK_PREFIX}{GUID}");
        for (text, reference) in [
            (format!("  {GUID}\n"), GUID),
            (format!("`{GUID}`"), GUID),
            (format!("\"{GUID}\""), GUID),
            (format!("<{link}>"), link.as_str()),
            (format!("[Lamp]({link}) is too bright"), link.as_str()),
            ("/Lamp".to_owned(), "/Lamp"),
            (String::new(), ""),
        ] {
            assert_eq!(reference_in(&text), reference, "{text}");
        }
    }

    #[test]
    fn every_reference_form_finds_the_object() {
        let (world, lamp) = world_with_lamp();
        for text in [
            GUID.to_owned(),
            format!("{LINK_PREFIX}{GUID}"),
            "/Lamp".to_owned(),
            lamp.to_bits().to_string(),
            format!("{:#x}", lamp.to_bits()),
        ] {
            assert_eq!(find_object(&world, &text), Some(Ok(lamp)), "{text}");
        }
        // Commands and numbers that are no object stay command queries.
        for text in ["", "grid", "save level", "987654321987", "0xzz"] {
            assert_eq!(find_object(&world, text), None, "{text}");
        }
        for text in ["/Nobody", "0f9b8c1e-52a4-4a59-9d0c-000000000000"] {
            assert!(
                matches!(find_object(&world, text), Some(Err(ReferenceError::NotFound(_)))),
                "{text}"
            );
        }
    }

    #[test]
    fn editor_entities_are_no_objects() {
        let mut world = World::new();
        let marker = world.spawn_empty().id();
        let hidden = world
            .spawn((Name::new("Grid"), crate::visibility::EditorHidden))
            .id();
        for entity in [marker, hidden] {
            assert_eq!(find_object(&world, &entity.to_bits().to_string()), None);
        }
    }

    #[test]
    fn the_agent_method_selects_and_frames() {
        let (mut world, lamp) = world_with_lamp();
        let before = crate::viewport::EditorCamera::default().target;
        let reply = goto_object(&mut world, &json!({ "reference": GUID, "frame": false }));
        assert_eq!(
            reply.unwrap_or_default(),
            json!({ "entity": lamp.to_bits(), "name": "Lamp", "framed": false })
        );
        assert_eq!(world.resource::<Selection>().entities(), [lamp]);
        let target = |world: &World| {
            world
                .get_resource::<crate::viewport::EditorCamera>()
                .map_or(before, |camera| camera.target)
        };
        assert_eq!(target(&world), before);
        assert!(goto_object(&mut world, &json!({ "reference": GUID })).is_ok());
        assert_eq!(target(&world), Vec3::new(40.0, 2.0, -7.0));
        for (reference, code) in [
            ("not a reference", "reference_malformed"),
            ("/Nobody", "reference_not_found"),
            ("987654321987", "reference_not_found"),
        ] {
            let error = goto_object(&mut world, &json!({ "reference": reference }));
            assert_eq!(
                error
                    .err()
                    .and_then(|e| e.data)
                    .and_then(|data| data["reason"].as_str().map(str::to_owned)),
                Some(code.to_owned()),
                "{reference}"
            );
        }
        assert_eq!(world.resource::<Selection>().entities(), [lamp]);
    }

    #[test]
    fn the_row_is_looked_up_once_per_query() {
        let (mut world, lamp) = world_with_lamp();
        let found = ObjectRow::Found {
            entity: lamp,
            name: "Lamp".to_owned(),
        };
        assert_eq!(row_for(&mut world, GUID), Some(found));
        assert_eq!(row_for(&mut world, "/Nobody"), Some(ObjectRow::Missing));
        assert_eq!(row_for(&mut world, "grid"), None);
        assert!(row_for(&mut world, GUID).is_some());
        world.despawn(lamp);
        assert_eq!(row_for(&mut world, GUID), Some(ObjectRow::Missing));
    }
}
