// SPDX-License-Identifier: MPL-2.0
//! Revealing one field in the Inspector (ADR-12781): select the entity, clear the search, open the
//! component and the field's categories, scroll the row into view once and highlight it for
//! [`HIGHLIGHT_FRAMES`] drawn frames.
//!
//! The agent method `editor.inspector_reveal`, the Problems panel's **Show field** on a
//! configuration warning, and any other caller go through [`request_reveal`]. It is view state:
//! nothing goes on the undo stack.

use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_ecs::reflect::{AppTypeRegistry, ReflectComponent, ReflectPath};

use super::reflect_ui::RevealRow;

/// Frames the revealed row stays highlighted (counted on drawn frames, so a test or a slow machine
/// sees the same highlight).
pub const HIGHLIGHT_FRAMES: u32 = 90;

/// The field being revealed.
#[derive(Resource, Debug, Clone, PartialEq, Eq)]
pub struct InspectorReveal {
    /// The entity.
    pub entity: Entity,
    /// The component's type path.
    pub type_path: String,
    /// Reflect path of the field.
    pub path: String,
    /// Whether the row was scrolled into view.
    pub scrolled: bool,
    /// Frames the row was drawn highlighted.
    pub frames: u32,
    /// The last frame counted in `frames`.
    pub last_frame: Option<u64>,
}

/// Where a reveal landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revealed {
    /// The entity.
    pub entity: Entity,
    /// The component's type path.
    pub type_path: String,
    /// Reflect path of the field.
    pub path: String,
    /// The field's innermost `@Category`, if any.
    pub category: Option<String>,
}

/// Starts revealing field `path` of component `component` (a type path or short name) on `entity`
/// (default: the entity the Inspector shows).
///
/// # Errors
/// `(reason, message)`: `nothing_selected`, `entity_gone`, `type_unknown`, `component_missing`,
/// `path_required`, `path_unknown`, `inspector_locked` (the Inspector is locked to another entity).
pub fn request_reveal(
    world: &mut World,
    entity: Option<Entity>,
    component: &str,
    path: &str,
) -> Result<Revealed, (&'static str, String)> {
    let entity = match entity {
        Some(entity) => entity,
        None => super::sections::inspected_entity(world).ok_or((
            "nothing_selected",
            "nothing is selected; pass `entity`".to_owned(),
        ))?,
    };
    if world.get_entity(entity).is_err() {
        return Err((
            "entity_gone",
            format!("entity {} does not exist", entity.to_bits()),
        ));
    }
    let type_path = super::pinned::full_type_path(world, component)
        .ok_or(("type_unknown", format!("no component type {component}")))?;
    let path = path.trim().trim_start_matches('.');
    if path.is_empty() {
        return Err(("path_required", "`path` must name a field".to_owned()));
    }
    let categories = {
        let registry = world.resource::<AppTypeRegistry>().clone();
        let registry = registry.read();
        let reflect = registry
            .get_with_type_path(&type_path)
            .and_then(|registration| registration.data::<ReflectComponent>())
            .cloned();
        drop(registry);
        let entity_ref = world.get_entity(entity).map_err(|_| {
            (
                "entity_gone",
                format!("entity {} does not exist", entity.to_bits()),
            )
        })?;
        let value = reflect
            .as_ref()
            .and_then(|reflect| reflect.reflect(entity_ref))
            .ok_or((
                "component_missing",
                format!("entity {} has no {type_path}", entity.to_bits()),
            ))?;
        let value = value.as_partial_reflect();
        if path.reflect_element(value).is_err() {
            return Err(("path_unknown", format!("{type_path} has no field {path}")));
        }
        super::sections::categories_to(value, path)
    };
    if let Some(locked) = super::pinned::locked_entity(world)
        && locked != entity
    {
        return Err((
            "inspector_locked",
            format!(
                "the Inspector is locked to entity {}; unlock it with editor.inspector_lock",
                locked.to_bits()
            ),
        ));
    }
    let mut selection = world
        .get_resource::<crate::selection::Selection>()
        .cloned()
        .unwrap_or_default();
    if selection.primary() != Some(entity) || selection.len() != 1 {
        selection.select(entity, crate::selection::SelectMode::Replace);
        world.insert_resource(selection);
    }
    // A search, Modified only or component filter could hide the row.
    if world
        .get_resource::<super::search::InspectorSearch>()
        .is_some_and(|search| *search != super::search::InspectorSearch::default())
    {
        world.insert_resource(super::search::InspectorSearch::default());
    }
    super::sections::open_to_field(world, &type_path, &categories);
    crate::editor_layout::LayoutRequests::push(
        world,
        crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::Inspector),
    );
    world.insert_resource(InspectorReveal {
        entity,
        type_path: type_path.clone(),
        path: path.to_owned(),
        scrolled: false,
        frames: 0,
        last_frame: None,
    });
    Ok(Revealed {
        entity,
        type_path,
        path: path.to_owned(),
        category: categories.last().cloned(),
    })
}

/// The row to reveal in component `type_path` of `entity`, if a reveal is on there.
#[must_use]
pub fn row_for(world: &World, entity: Entity, type_path: &str) -> Option<RevealRow> {
    let reveal = world.get_resource::<InspectorReveal>()?;
    (reveal.entity == entity && reveal.type_path == type_path).then(|| RevealRow {
        path: reveal.path.clone(),
        scroll: !reveal.scrolled,
        highlight: reveal.frames < HIGHLIGHT_FRAMES,
    })
}

/// Notes that the revealed row was drawn in frame `frame` (counted once per frame); the reveal
/// ends after [`HIGHLIGHT_FRAMES`] frames.
pub fn drawn(world: &mut World, frame: u64) {
    let Some(mut reveal) = world.get_resource_mut::<InspectorReveal>() else {
        return;
    };
    reveal.scrolled = true;
    if reveal.last_frame == Some(frame) {
        return;
    }
    reveal.last_frame = Some(frame);
    reveal.frames += 1;
    if reveal.frames > HIGHLIGHT_FRAMES {
        world.remove_resource::<InspectorReveal>();
    }
}

/// Whether a reveal is still highlighting (the Inspector keeps repainting while it is).
#[must_use]
pub fn active(world: &World) -> bool {
    world
        .get_resource::<InspectorReveal>()
        .is_some_and(|reveal| reveal.frames <= HIGHLIGHT_FRAMES)
}

/// Drops a reveal whose entity is gone.
pub fn retain(world: &mut World) {
    if world
        .get_resource::<InspectorReveal>()
        .is_some_and(|reveal| world.get_entity(reveal.entity).is_err())
    {
        world.remove_resource::<InspectorReveal>();
    }
}
