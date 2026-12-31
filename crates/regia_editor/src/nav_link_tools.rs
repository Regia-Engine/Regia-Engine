// SPDX-License-Identifier: MPL-2.0
//! Navigation placement tools (ADR-11424, `book/agents/navigation-editor-tools.md`).
//!
//! The nav document a level's links live in has two halves, and the tools write both:
//!
//! - **links** go into a `.navlinks.ron` file (`docs/formats/navlinks-ron.md`), which
//!   `NavAuthoredLinksPlugin` loads at run time: [`place_link`] appends one, writing the file
//!   atomically, as one undo step that restores the earlier text;
//! - **anchors** are `NavLinkAnchor` components on level entities (the link follows the entity):
//!   [`place_anchor`] spawns one from a world take-off and landing point, selected, one undo step;
//!   the level save writes it.
//!
//! [`paint_triangle`] adds a row to the `NavTrianglePaint` of a collider entity, the per-triangle
//! area the streaming cook keeps in the cooked tiles. [`read_links`] and [`anchors`] read both
//! halves back. Agent methods: `editor.nav_place_link`, `editor.nav_place_anchor`,
//! `editor.nav_paint_triangle`, `editor.nav_links`.

use std::path::{Path, PathBuf};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::id::Guid;
use regia_core::math::{Affine3A, Vec3};
use regia_ecs::prelude::*;
use regia_ecs::reflect::{AppTypeRegistry, TypePath};
use regia_framework::nav_world::NavTrianglePaint;
use regia_nav::{NavLinkAnchor, NavLinkError, NavLinkKind, NavLinkSet, OffMeshLink};
use regia_scene::prelude::{EntityGuid, Transform};
use serde_json::{Value, json};

use crate::command::{AddComponent, EditorCommand, SpawnEntities, StepFailure};
use crate::file_swap::FileSwap;
use crate::selection::{SelectMode, Selection};
use crate::viewport_agent::Handler;

/// The name a placed anchor entity gets (the Create menu's `nav_link` label).
pub const ANCHOR_NAME: &str = "Nav link";

/// The largest area id a painted triangle may carry (`regia_nav::MAX_NAV_AREAS - 1`).
const MAX_AREA: u8 = (regia_nav::MAX_NAV_AREAS - 1) as u8;

/// Why a navigation tool refused. [`Self::code`] is the agent-protocol `data.code`.
#[derive(Debug, Clone, PartialEq)]
pub enum NavToolError {
    /// The links path is not a `.navlinks.ron` path the editor may write.
    Path(String),
    /// The link is invalid, or the existing file does not read (`nav_invalid_link`,
    /// `nav_link_parse`, `nav_link_version`).
    Link(NavLinkError),
    /// Reading or writing the file failed.
    Io(String),
    /// No edit world (no type registry).
    NoEditWorld,
    /// No entity with these bits.
    Entity(u64),
    /// The entity has no static non-sensor box, mesh or heightfield collider to paint.
    NoCollider,
    /// The triangle number is past the collider's triangles.
    Triangle {
        /// The triangle asked for.
        triangle: u32,
        /// The collider's triangle count.
        count: usize,
    },
    /// The area id is past 63.
    Area(u64),
}

impl NavToolError {
    /// The stable lowercase code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Path(_) => "nav_tool_path",
            Self::Link(e) => e.code(),
            Self::Io(_) => "nav_tool_io",
            Self::NoEditWorld => "nav_tool_no_level",
            Self::Entity(_) => "nav_tool_entity",
            Self::NoCollider => "nav_tool_no_collider",
            Self::Triangle { .. } => "nav_tool_triangle",
            Self::Area(_) => "nav_tool_area",
        }
    }

    fn rpc(&self) -> RpcError {
        let (message, hint) = match self {
            Self::Path(why) => (why.clone(), "give a .navlinks.ron path inside the project"),
            Self::Link(e) => (
                e.to_string(),
                "fix the link values or the file (docs/formats/navlinks-ron.md)",
            ),
            Self::Io(why) => (why.clone(), "check the path and its permissions"),
            Self::NoEditWorld => (
                "no edit world (no type registry)".to_owned(),
                "open a level first",
            ),
            Self::Entity(bits) => (
                format!("no entity {bits}"),
                "pass an entity id from editor.select",
            ),
            Self::NoCollider => (
                "the entity has no static non-sensor box, mesh or heightfield collider (the body must be static)"
                    .to_owned(),
                "paint an entity with a static RigidBody and a non-sensor box, mesh or heightfield Collider",
            ),
            Self::Triangle { triangle, count } => (
                format!("triangle {triangle} is past the collider's {count} triangles"),
                "triangles are numbered 0.. in the collider's own order",
            ),
            Self::Area(area) => (format!("area {area} is past 63"), "area ids are 0..=63"),
        };
        RpcError::new(INVALID_PARAMS, self.code(), message, hint)
    }
}

/// Reads the links of a `.navlinks.ron` file; a missing file is no links.
///
/// # Errors
/// The file does not read or parse ([`NavToolError::Io`], [`NavToolError::Link`]).
pub fn read_links(path: &Path) -> Result<Vec<OffMeshLink>, NavToolError> {
    match regia_agent::confined_fs::read_to_string(path) {
        Ok(text) => NavLinkSet::from_ron_str(&text).map_err(NavToolError::Link),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(NavToolError::Io(format!("cannot read {}: {e}", path.display()))),
    }
}

/// The text a file held before an edit (`None` = there was no file).
fn read_text(path: &Path) -> Result<Option<String>, NavToolError> {
    match regia_agent::confined_fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(NavToolError::Io(format!("cannot read {}: {e}", path.display()))),
    }
}

/// One `.navlinks.ron` rewrite: a redo writes the new text, an undo restores the earlier one (or
/// removes a file the edit created); both refuse a file that changed on disk since.
struct NavLinksFileEdit(FileSwap);

impl NavLinksFileEdit {
    fn step(&mut self, undo: bool) {
        if let Err(e) = self.0.step(undo) {
            tracing::warn!(target: "regia_editor", "nav links file: {e}");
        }
    }
}

impl EditorCommand for NavLinksFileEdit {
    fn prepare_apply(&mut self, _world: &mut World) -> Result<(), StepFailure> {
        self.0.prepare(false)
    }

    fn prepare_revert(&mut self, _world: &mut World) -> Result<(), StepFailure> {
        self.0.prepare(true)
    }

    fn unprepare(&mut self) {
        self.0.cancel();
    }

    fn apply(&mut self, _world: &mut World) {
        self.step(false);
    }

    fn revert(&mut self, _world: &mut World) {
        self.step(true);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        "Place nav link".to_owned()
    }
}

/// Appends `link` to the `.navlinks.ron` at `path` (a missing file starts empty), writes the file
/// atomically and pushes one undo step that restores the earlier text. Returns the link's index.
///
/// # Errors
/// A path that does not end in `.navlinks.ron`, an invalid link, an existing file that does not
/// read, or a failed write.
pub fn place_link(world: &mut World, path: &Path, link: OffMeshLink) -> Result<usize, NavToolError> {
    if !path.to_string_lossy().ends_with(".navlinks.ron") {
        return Err(NavToolError::Path(format!(
            "`{}` is not a .navlinks.ron file",
            path.display()
        )));
    }
    link.validate().map_err(NavToolError::Link)?;
    let before = read_text(path)?;
    let mut links = match &before {
        Some(text) => NavLinkSet::from_ron_str(text).map_err(NavToolError::Link)?,
        None => Vec::new(),
    };
    links.push(link);
    let after = NavLinkSet::to_ron_string(&links).map_err(NavToolError::Link)?;
    crate::atomic_write::write_atomic(path, after.as_bytes()).map_err(NavToolError::Io)?;
    crate::undo_agent::push_discrete(
        world,
        Box::new(NavLinksFileEdit(FileSwap::new(
            path,
            before.map(String::into_bytes),
            Some(after.into_bytes()),
        ))),
    );
    Ok(links.len() - 1)
}

/// Spawns a `NavLinkAnchor` entity taking off at the world point `from` and landing at `to`:
/// the entity stands at `from`, and the anchor's local `to` is the landing relative to it. Every
/// other anchor field comes from `settings` (its `to` is replaced). The entity is selected and is
/// one undo step; the level save writes it.
///
/// # Errors
/// No edit world, an invalid link, or a reflection failure building the spawn.
pub fn place_anchor(
    world: &mut World,
    from: Vec3,
    to: Vec3,
    settings: NavLinkAnchor,
) -> Result<Entity, NavToolError> {
    let Some(registry) = world.get_resource::<AppTypeRegistry>().cloned() else {
        return Err(NavToolError::NoEditWorld);
    };
    registry.write().register::<NavLinkAnchor>();
    let origin = crate::level_io::file_meters_of_viewport_point(world, from);
    let landing = crate::level_io::file_meters_of_viewport_point(world, to);
    let anchor = NavLinkAnchor {
        to: landing - origin,
        ..settings
    };
    anchor
        .link(&Affine3A::from_translation(origin))
        .validate()
        .map_err(NavToolError::Link)?;
    let guid = Guid::new_random();
    let mut command = SpawnEntities::new_entity(
        world,
        guid,
        ANCHOR_NAME,
        Transform {
            translation: origin,
            ..Transform::default()
        },
    )
    .and_then(|command| command.with_component(world, &anchor))
    .map_err(|e| NavToolError::Io(e.to_string()))?;
    command.apply_or_unwind(world);
    crate::undo_agent::push_discrete(world, Box::new(command));
    let entity = world
        .query::<(Entity, &EntityGuid)>()
        .iter(world)
        .find(|(_, g)| g.0 == guid)
        .map(|(e, _)| e)
        .ok_or_else(|| NavToolError::Io("the anchor was not spawned".to_owned()))?;
    world
        .get_resource_or_insert_with::<Selection>(Selection::default)
        .select(entity, SelectMode::Replace);
    Ok(entity)
}

/// Every `NavLinkAnchor` entity of the edit world, by entity order: the entity, its take-off and
/// landing in file metres (the entity's local transform, as saved), and the anchor.
pub fn anchors(world: &mut World) -> Vec<(Entity, Vec3, Vec3, NavLinkAnchor)> {
    let mut out: Vec<(Entity, Vec3, Vec3, NavLinkAnchor)> = world
        .query::<(Entity, &NavLinkAnchor, Option<&Transform>)>()
        .iter(world)
        .map(|(e, anchor, t)| {
            let pose = t.map_or(Affine3A::IDENTITY, Transform::compute_affine);
            let link = anchor.link(&pose);
            (e, link.from, link.to, *anchor)
        })
        .collect();
    out.sort_by_key(|(e, ..)| e.to_bits());
    out
}

/// How many nav triangles `collider` contributes (the cook's and the run time's order).
fn collider_triangle_count(collider: &regia_physics::Collider) -> usize {
    let far = Vec3::splat(f32::MAX);
    let mut triangles = Vec::new();
    regia_framework::nav_world::collider_triangles_at(
        collider,
        Affine3A::IDENTITY,
        -far,
        far,
        &mut triangles,
    );
    triangles.len()
}

/// Paints the collider `triangle` of `entity` with `area` in its `NavTrianglePaint` (added when
/// missing; a row for the same triangle is replaced), as one undo step.
///
/// # Errors
/// No edit world, an unknown entity, an entity without a static `RigidBody` and a non-sensor box,
/// mesh or heightfield `Collider` (matching the streaming cook's filter), a triangle past the
/// collider's, or an area past 63.
pub fn paint_triangle(
    world: &mut World,
    entity: Entity,
    triangle: u32,
    area: u8,
) -> Result<(), NavToolError> {
    if area > MAX_AREA {
        return Err(NavToolError::Area(u64::from(area)));
    }
    let Some(registry) = world.get_resource::<AppTypeRegistry>().cloned() else {
        return Err(NavToolError::NoEditWorld);
    };
    if world.get_entity(entity).is_err() {
        return Err(NavToolError::Entity(entity.to_bits()));
    }
    let is_static = world
        .get::<regia_physics::RigidBody>(entity)
        .is_some_and(|body| body.kind == regia_physics::BodyKind::Static);
    if !is_static {
        return Err(NavToolError::NoCollider);
    }
    let count = world
        .get::<regia_physics::Collider>(entity)
        .filter(|c| !c.sensor)
        .map(collider_triangle_count)
        .filter(|&n| n > 0)
        .ok_or(NavToolError::NoCollider)?;
    if triangle as usize >= count {
        return Err(NavToolError::Triangle { triangle, count });
    }
    {
        let mut registry = registry.write();
        registry.register::<regia_framework::nav_world::NavPaintedTriangle>();
        registry.register::<NavTrianglePaint>();
    }
    let mut paint = world.get::<NavTrianglePaint>(entity).cloned().unwrap_or_default();
    paint.paint(triangle, area);
    let mut command = AddComponent::capture(world, entity, NavTrianglePaint::type_path(), Box::new(paint))
        .map_err(|e| NavToolError::Io(e.to_string()))?;
    command.apply_or_unwind(world);
    crate::undo_agent::push_discrete(world, Box::new(command));
    Ok(())
}

/// Resolves a links path by the rule of every document an editor tool opens or saves
/// ([`crate::agent_ext::document_request_path`]): relative under the open project (no `..`), absolute
/// only under it or the temp directory, never through a symlink that leads out.
fn links_path(world: &World, params: &Value) -> Result<PathBuf, RpcError> {
    let raw = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`path` (a .navlinks.ron path) is required"))?;
    let path = Path::new(raw);
    if path.is_absolute() {
        return crate::agent_ext::document_request_path(world, "path", raw);
    }
    if path
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(
            NavToolError::Path(format!("`{raw}` must be relative to the project without `..`")).rpc(),
        );
    }
    if world
        .get_resource::<crate::agent_ext::EditorProject>()
        .is_none_or(|p| p.root.is_none())
    {
        return Err(NavToolError::Path(format!("`{raw}` is relative and no project is open")).rpc());
    }
    crate::agent_ext::document_request_path(world, "path", raw)
}

fn vec3(params: &Value, key: &str) -> Result<Vec3, RpcError> {
    let arr = params
        .get(key)
        .and_then(Value::as_array)
        .filter(|a| a.len() == 3)
        .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be [x, y, z]")))?;
    let mut v = [0.0f32; 3];
    for (slot, item) in v.iter_mut().zip(arr) {
        *slot = item
            .as_f64()
            .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be [x, y, z] numbers")))?
            as f32;
    }
    Ok(Vec3::from_array(v))
}

fn opt_bool(params: &Value, key: &str, default: bool) -> Result<bool, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be true or false"))),
    }
}

fn opt_uint(params: &Value, key: &str, default: u64, max: u64) -> Result<u64, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .filter(|&n| n <= max)
            .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be an integer in 0..={max}"))),
    }
}

fn opt_f32(params: &Value, key: &str, default: f32) -> Result<f32, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_f64()
            .map(|n| n as f32)
            .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be a number"))),
    }
}

/// The shared link fields of `editor.nav_place_link` and `editor.nav_place_anchor`, over the
/// defaults of a new link.
fn link_fields(params: &Value, from: Vec3, to: Vec3) -> Result<OffMeshLink, RpcError> {
    let mut link = OffMeshLink::new(from, to);
    link.bidirectional = opt_bool(params, "bidirectional", true)?;
    link.enabled = opt_bool(params, "enabled", true)?;
    link.user_id = opt_uint(params, "user_id", 0, u64::MAX)?;
    link.flags = opt_uint(
        params,
        "flags",
        u64::from(regia_nav::NavLinkFlags::WALK),
        u64::from(u16::MAX),
    )? as u16;
    link.area = opt_uint(params, "area", 0, u64::from(u8::MAX))? as u8;
    link.radius = opt_f32(params, "radius", regia_nav::DEFAULT_LINK_RADIUS)?;
    link.cost_scale = opt_f32(params, "cost_scale", 1.0)?;
    link.duration = opt_f32(params, "duration", 0.0)?;
    let custom = opt_uint(params, "custom", 0, u64::from(u16::MAX))? as u16;
    link.kind = match params.get("kind") {
        None | Some(Value::Null) => NavLinkKind::Jump,
        Some(v) => v
            .as_str()
            .and_then(|k| NavLinkKind::from_name(k, custom))
            .ok_or_else(|| {
                RpcError::invalid_params(
                    "`kind` must be \"jump\", \"drop\", \"climb\", \"teleport\" or \"custom\"",
                )
            })?,
    };
    Ok(link)
}

fn link_json(index: usize, link: &OffMeshLink) -> Value {
    json!({
        "index": index,
        "from": link.from.to_array(),
        "to": link.to.to_array(),
        "kind": link.kind.name(),
        "bidirectional": link.bidirectional,
        "user_id": link.user_id,
        "area": link.area,
        "flags": link.flags,
        "radius": link.radius,
        "cost_scale": link.cost_scale,
        "enabled": link.enabled,
        "duration": link.duration,
    })
}

fn undo_depth(world: &World) -> usize {
    world
        .get_resource::<crate::command::UndoStack>()
        .map_or(0, crate::command::UndoStack::undo_depth)
}

/// `editor.nav_place_link { path, from, to, kind?, ... }`.
fn nav_place_link_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = links_path(world, params)?;
    let link = link_fields(params, vec3(params, "from")?, vec3(params, "to")?)?;
    let index = place_link(world, &path, link).map_err(|e| e.rpc())?;
    Ok(json!({
        "path": path.display().to_string(),
        "index": index,
        "count": index + 1,
        "link": link_json(index, &link),
        "undo_depth": undo_depth(world),
    }))
}

/// `editor.nav_place_anchor { from, to, kind?, ... }`.
fn nav_place_anchor_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (from, to) = (vec3(params, "from")?, vec3(params, "to")?);
    let link = link_fields(params, from, to)?;
    let settings = NavLinkAnchor {
        bidirectional: link.bidirectional,
        area: link.area,
        user_id: link.user_id,
        kind: link.kind,
        radius: link.radius,
        cost_scale: link.cost_scale,
        flags: link.flags,
        enabled: link.enabled,
        duration: link.duration,
        ..NavLinkAnchor::default()
    };
    let entity = place_anchor(world, from, to, settings).map_err(|e| e.rpc())?;
    let guid = world.get::<EntityGuid>(entity).map(|g| g.0.to_string());
    let local_to = world.get::<NavLinkAnchor>(entity).map(|a| a.to.to_array());
    Ok(json!({
        "entity": entity.to_bits(),
        "guid": guid,
        "name": ANCHOR_NAME,
        "to_local": local_to,
        "undo_depth": undo_depth(world),
    }))
}

/// `editor.nav_paint_triangle { entity, triangle, area }`.
fn nav_paint_triangle_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let bits = params
        .get("entity")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::invalid_params("`entity` (an entity id) is required"))?;
    let entity = Entity::try_from_bits(bits).ok_or_else(|| NavToolError::Entity(bits).rpc())?;
    let triangle = params
        .get("triangle")
        .and_then(Value::as_u64)
        .and_then(|t| u32::try_from(t).ok())
        .ok_or_else(|| RpcError::invalid_params("`triangle` (an integer, 0-based) is required"))?;
    let area = params
        .get("area")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::invalid_params("`area` (an integer 0..=63) is required"))?;
    let area = u8::try_from(area)
        .ok()
        .filter(|&a| a <= MAX_AREA)
        .ok_or_else(|| NavToolError::Area(area).rpc())?;
    paint_triangle(world, entity, triangle, area).map_err(|e| e.rpc())?;
    let painted = world
        .get::<NavTrianglePaint>(entity)
        .map_or(0, |p| p.triangles.len());
    Ok(json!({
        "entity": bits,
        "triangle": triangle,
        "area": area,
        "painted": painted,
        "undo_depth": undo_depth(world),
    }))
}

/// `editor.nav_links { path? }`.
fn nav_links_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let links = if params.get("path").is_some() {
        let path = links_path(world, params)?;
        let links = read_links(&path).map_err(|e| e.rpc())?;
        Some((path, links))
    } else {
        None
    };
    let anchors: Vec<Value> = anchors(world)
        .into_iter()
        .map(|(entity, from, to, a)| {
            json!({
                "entity": entity.to_bits(),
                "from": from.to_array(),
                "to": to.to_array(),
                "kind": a.kind.name(),
                "bidirectional": a.bidirectional,
                "user_id": a.user_id,
                "area": a.area,
                "flags": a.flags,
                "radius": a.radius,
                "cost_scale": a.cost_scale,
                "enabled": a.enabled,
                "duration": a.duration,
            })
        })
        .collect();
    Ok(json!({
        "path": links.as_ref().map(|(p, _)| p.display().to_string()),
        "links": links.as_ref().map_or_else(Vec::new, |(_, l)| l.iter().enumerate().map(|(i, l)| link_json(i, l)).collect()),
        "anchors": anchors,
    }))
}

/// The parameter schema of a placement method: `$extra` rows, then the link fields both methods
/// take.
macro_rules! link_params {
    ($($extra:expr),*) => {
        &[
            $($extra,)*
            ParamSchema {
                name: "from",
                kind: "array",
                required: true,
                description: "Take-off point [x, y, z], world metres.",
            },
            ParamSchema {
                name: "to",
                kind: "array",
                required: true,
                description: "Landing point [x, y, z], world metres.",
            },
            ParamSchema {
                name: "kind",
                kind: "string",
                required: false,
                description: "jump (default), drop, climb, teleport or custom (with `custom`).",
            },
            ParamSchema {
                name: "custom",
                kind: "integer",
                required: false,
                description: "The custom kind's number, 0..=65535, with kind custom.",
            },
            ParamSchema {
                name: "bidirectional",
                kind: "boolean",
                required: false,
                description: "Usable both ways (default true).",
            },
            ParamSchema {
                name: "user_id",
                kind: "integer",
                required: false,
                description: "The game's id (default 0 = unnamed).",
            },
            ParamSchema {
                name: "area",
                kind: "integer",
                required: false,
                description: "Area / cost category, 0..=255 (default 0).",
            },
            ParamSchema {
                name: "flags",
                kind: "integer",
                required: false,
                description: "Filter bits, 0..=65535 (default 1).",
            },
            ParamSchema {
                name: "radius",
                kind: "number",
                required: false,
                description: "Endpoint snap radius, metres (> 0; default 2).",
            },
            ParamSchema {
                name: "cost_scale",
                kind: "number",
                required: false,
                description: "Cost multiplier (> 0; default 1).",
            },
            ParamSchema {
                name: "enabled",
                kind: "boolean",
                required: false,
                description: "The runtime switch (default true).",
            },
            ParamSchema {
                name: "duration",
                kind: "number",
                required: false,
                description: "Traversal seconds (>= 0; default 0 = automatic).",
            },
        ]
    };
}

/// The navigation placement methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.nav_place_link",
                tool: "nav_place_link",
                description: "Append one off-mesh link to a .navlinks.ron file (the nav document's link half, loaded at run time by NavAuthoredLinksPlugin): the file is read (a missing file starts empty), the link is checked, and the file is rewritten atomically at format_version 1. One undo step restores the earlier text. Refusals: nav_tool_path (not a .navlinks.ron path, or a relative path with no project), nav_invalid_link, nav_link_parse and nav_link_version (the existing file), nav_tool_io.",
                params: link_params!(ParamSchema {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "The .navlinks.ron file: absolute, or relative to the project. A missing file starts empty.",
                }),
                result: "{ path, index, count, link: { index, from, to, kind, bidirectional, user_id, area, flags, radius, cost_scale, enabled, duration }, undo_depth }",
                mutating: true,
                permission: Permission::EditScene,
            },
            nav_place_link_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.nav_place_anchor",
                tool: "nav_place_anchor",
                description: "Place a NavLinkAnchor entity (the nav document's anchor half, saved with the level): an entity named \"Nav link\" stands at the take-off point `from`, and its anchor lands at `to` (stored relative to the entity, so the link moves with it). The other link fields are the anchor's. Selected, one undo step. Refusals: nav_invalid_link, nav_tool_no_level.",
                params: link_params!(),
                result: "{ entity, guid, name, to_local, undo_depth }",
                mutating: true,
                permission: Permission::EditScene,
            },
            nav_place_anchor_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.nav_paint_triangle",
                tool: "nav_paint_triangle",
                description: "Paint one triangle of a static collider entity with a nav area: a row in the entity's NavTrianglePaint (added when missing; a row for the same triangle is replaced). The entity must carry a static RigidBody and a non-sensor box, mesh or heightfield Collider, matching the streaming cook's filter. The streaming cook applies it over the collider's NavSurface area and keeps it in the cooked nav tiles. Triangles are numbered from 0 in the collider's own order (a box has 12). One undo step. Refusals: nav_tool_entity, nav_tool_no_collider, nav_tool_triangle, nav_tool_area, nav_tool_no_level.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "integer",
                        required: true,
                        description: "The collider entity.",
                    },
                    ParamSchema {
                        name: "triangle",
                        kind: "integer",
                        required: true,
                        description: "The triangle number in the collider's own order, 0-based.",
                    },
                    ParamSchema {
                        name: "area",
                        kind: "integer",
                        required: true,
                        description: "The area id, 0..=63.",
                    },
                ],
                result: "{ entity, triangle, area, painted, undo_depth }",
                mutating: true,
                permission: Permission::EditScene,
            },
            nav_paint_triangle_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.nav_links",
                tool: "nav_links",
                description: "Read the nav document back: the links of a .navlinks.ron file (with `path`; a missing file has none) and every NavLinkAnchor entity of the edit world with its take-off and landing in file metres. Refusals: nav_tool_path, nav_link_parse, nav_link_version, nav_invalid_link, nav_tool_io.",
                params: &[ParamSchema {
                    name: "path",
                    kind: "string",
                    required: false,
                    description: "The .navlinks.ron file: absolute, or relative to the project.",
                }],
                result: "{ path, links: [{ index, from, to, kind, bidirectional, user_id, area, flags, radius, cost_scale, enabled, duration }], anchors: [{ entity, from, to, kind, bidirectional, user_id, area, flags, radius, cost_scale, enabled, duration }] }",
                mutating: false,
                permission: Permission::Read,
            },
            nav_links_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{redo_world, undo_world};

    fn project(label: &str) -> (PathBuf, World) {
        let root = regia_test_utils::unique_temp_dir(label);
        let mut world = World::new();
        world.insert_resource(crate::command::UndoStack::new());
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        (root, world)
    }

    fn place(world: &mut World, path: &str) -> Result<Value, RpcError> {
        nav_place_link_method(
            world,
            &json!({ "path": path, "from": [0.0, 0.0, 0.0], "to": [1.0, 0.0, 0.0] }),
        )
    }

    /// A links path outside the project (and the temp directory) is neither read nor written:
    /// absolute, through `..` or through a symlink.
    #[test]
    fn a_links_path_outside_the_project_is_refused() {
        let (root, mut world) = project("nav-links-outside");
        let outside = std::env::current_exe()
            .expect("test binary")
            .with_file_name(format!("nav-links-outside-{}", std::process::id()));
        std::fs::create_dir_all(&outside).expect("dir");
        let file = outside.join("level.navlinks.ron");
        let absolute = file.display().to_string();
        let mut paths = vec![absolute, "../level.navlinks.ron".to_owned()];
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("out")).expect("link");
            paths.push("out/level.navlinks.ron".to_owned());
        }
        for path in &paths {
            let written = place(&mut world, path);
            let made = file.exists();
            let _ = std::fs::remove_file(&file);
            assert!(written.is_err() && !made, "{path} was written");
            nav_links_method(&mut world, &json!({ "path": path })).expect_err("nor read");
        }
        let _ = std::fs::remove_dir_all(&outside);

        for path in [
            "level.navlinks.ron".to_owned(),
            root.join("level.navlinks.ron").display().to_string(),
        ] {
            place(&mut world, &path).expect("a path in the project");
        }
        assert_eq!(
            read_links(&root.join("level.navlinks.ron")).expect("reads").len(),
            2
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Undo and redo of a placed link refuse when the links file changed on disk since the step.
    #[test]
    fn undo_and_redo_never_overwrite_links_changed_on_disk() {
        let (root, mut world) = project("nav-links-undo-changed");
        let file = root.join("level.navlinks.ron");
        let read = || std::fs::read(&file).expect("file");
        place(&mut world, "level.navlinks.ron").expect("first");
        let one = read();
        place(&mut world, "level.navlinks.ron").expect("second");
        let two = read();

        std::fs::write(&file, "// from elsewhere").expect("outside change");
        assert!(!undo_world(&mut world), "the file changed on disk");
        assert_eq!(read(), b"// from elsewhere");
        std::fs::write(&file, &two).expect("back as it was");
        assert!(undo_world(&mut world));
        assert_eq!(read(), one);
        std::fs::write(&file, "// from elsewhere").expect("outside change");
        assert!(!redo_world(&mut world), "the file changed on disk");
        assert!(!undo_world(&mut world), "its undo would delete the file");
        assert_eq!(read(), b"// from elsewhere");
        std::fs::write(&file, &one).expect("back as it was");
        assert!(redo_world(&mut world));
        assert_eq!(read(), two);
        assert!(undo_world(&mut world) && undo_world(&mut world));
        assert!(!file.exists(), "the first link created the file");
        let _ = std::fs::remove_dir_all(&root);
    }
}
