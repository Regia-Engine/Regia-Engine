// SPDX-License-Identifier: MPL-2.0
//! Outliner sibling order and hover-open during drags (ADR-13586, `docs/specs/19-editor.md` § 2).
//!
//! A parent's `Children` list is its children's order. The Outliner's hierarchy sort lists
//! children in that order, the level saves it (`regia_scene::hierarchy::ChildOrder`), and 2D
//! draws siblings at equal depth in it. This module edits it:
//!
//! - [`plan_insert`] / [`insert_entities`]: a drop between two rows puts the dragged entities at
//!   that place among the target parent's children, reparenting them first when they come from
//!   elsewhere. One undo entry ([`ReorderSiblings`]).
//! - [`plan_move`] / [`move_siblings`]: Alt+Up / Alt+Down (and the row menu's Move up / Move
//!   down) shift the selection one place among its siblings. Selected siblings move as a block.
//! - [`HoverOpen`]: while an entity or asset drag rests on a closed row or folder, the row opens
//!   after [`HOVER_OPEN_SECONDS`]; rows opened that way close again when the drag leaves them, or
//!   ends without a drop inside them. Open state is view state: never on the undo stack.
//!
//! Roots have no saved order (a level lists its top-level entities in creation order), so a
//! reorder needs a parent.

use std::collections::{HashMap, HashSet};

use regia_agent::protocol::RpcError;
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::command::{EditorCommand, UndoStack};
use crate::hierarchy_ops::{self, EntityKey, HierarchyError, ReparentEntities};

/// How long (seconds) a drag rests on a closed row before the row opens.
pub const HOVER_OPEN_SECONDS: f64 = 0.6;

/// Why a sibling reorder was refused. [`code`](Self::code) is the stable protocol error code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReorderError {
    /// The entities or the parent were refused (missing, internal, a cycle).
    #[error(transparent)]
    Hierarchy(#[from] HierarchyError),
    /// The target is the root: top-level entities have no saved order.
    #[error("top-level entities have no saved order: give a parent")]
    NoParent,
}

impl ReorderError {
    /// The lowercase protocol error code (documented in `book/agents/outliner.md`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Hierarchy(err) => err.code(),
            Self::NoParent => "reorder_needs_parent",
        }
    }
}

/// A parent's child list as an undo entry stores it.
#[derive(Debug, Clone)]
pub struct ChildList {
    /// The parent.
    pub parent: EntityKey,
    /// Its children, in order.
    pub children: Vec<EntityKey>,
}

impl ChildList {
    fn capture(world: &World, parent: Entity, children: &[Entity]) -> Self {
        Self {
            parent: EntityKey::capture(world, parent),
            children: children.iter().map(|e| EntityKey::capture(world, *e)).collect(),
        }
    }

    /// Puts the parent's children back in this order (children that left it keep their place
    /// elsewhere; children not listed follow the listed ones).
    fn restore(&self, world: &mut World) {
        let Some(parent) = self.parent.resolve(world) else {
            tracing::warn!(target: "regia_editor", "reorder: parent gone");
            return;
        };
        let order: Vec<Entity> = self
            .children
            .iter()
            .filter_map(|key| key.resolve(world))
            .collect();
        regia_scene::hierarchy::set_child_order(world, parent, &order);
    }
}

/// One sibling reorder as one undo entry: an optional reparent of the moved entities, then the
/// affected parents' child lists set to their new order. Revert undoes the reparent and puts
/// every affected list back (a reparent's revert appends the entity to its old parent, so the
/// old parents' lists are restored too).
#[derive(Debug, Clone)]
pub struct ReorderSiblings {
    /// Moves to the new parent (empty when every entity is already its child).
    pub reparent: ReparentEntities,
    /// The affected parents' child lists before the edit.
    pub before: Vec<ChildList>,
    /// The child lists the edit sets.
    pub after: Vec<ChildList>,
    /// What the entry does, for the Edit menu.
    pub label: String,
}

impl EditorCommand for ReorderSiblings {
    fn apply(&mut self, world: &mut World) {
        if !self.reparent.moves.is_empty() {
            self.reparent.apply(world);
        }
        for list in &self.after {
            list.restore(world);
        }
    }

    fn revert(&mut self, world: &mut World) {
        if !self.reparent.moves.is_empty() {
            self.reparent.revert(world);
        }
        for list in &self.before {
            list.restore(world);
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        self.label.clone()
    }

    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        let mut ids: Vec<u64> = self.after.iter().map(|list| list.parent.bits).collect();
        ids.extend(self.reparent.moves.iter().map(|step| step.entity.bits));
        (ids, Vec::new())
    }
}

/// `parent`'s children in order (empty without any).
#[must_use]
pub fn children_of(world: &World, parent: Entity) -> Vec<Entity> {
    world
        .get::<Children>(parent)
        .map(|children| {
            let list: &[Entity] = children;
            list.to_vec()
        })
        .unwrap_or_default()
}

/// What [`plan_insert`] decided.
#[derive(Debug, Clone)]
pub struct InsertPlan {
    /// The command (not yet applied). `None` when nothing changes.
    pub command: Option<ReorderSiblings>,
    /// The entities placed (top-level of the input, in their new order).
    pub moved: Vec<Entity>,
    /// The parent's children after the edit.
    pub order: Vec<Entity>,
}

/// Plans putting `entities` at `index` among `parent`'s current children (`index` counts the
/// children as listed now, before anything moves; past the end = last). Entities already under
/// `parent` keep their order relative to each other and come first; the others follow in input
/// order. With `keep_world` entities coming from another parent keep their world pose.
///
/// # Errors
/// [`ReorderError::Hierarchy`] when an entity or the parent is refused (see
/// [`hierarchy_ops::plan_reparent`]).
pub fn plan_insert(
    world: &World,
    entities: &[Entity],
    parent: Entity,
    index: usize,
    keep_world: bool,
) -> Result<InsertPlan, ReorderError> {
    let reparent = hierarchy_ops::plan_reparent(world, entities, Some(parent), keep_world)?;
    let top = hierarchy_ops::top_level(world, entities);
    let current = children_of(world, parent);
    let moving: HashSet<Entity> = top.iter().copied().collect();
    let insert_at = current
        .iter()
        .take(index.min(current.len()))
        .filter(|e| !moving.contains(e))
        .count();
    let mut block: Vec<Entity> = current.iter().copied().filter(|e| moving.contains(e)).collect();
    block.extend(top.iter().copied().filter(|e| !current.contains(e)));
    let mut order: Vec<Entity> = current.iter().copied().filter(|e| !moving.contains(e)).collect();
    let tail = order.split_off(insert_at);
    order.extend(block.iter().copied());
    order.extend(tail);
    if reparent.command.moves.is_empty() && order == current {
        return Ok(InsertPlan {
            command: None,
            moved: Vec::new(),
            order,
        });
    }
    let mut before = vec![ChildList::capture(world, parent, &current)];
    let mut seen: Vec<Entity> = vec![parent];
    for entity in &top {
        if let Some(old) = world.get::<ChildOf>(*entity).map(ChildOf::parent)
            && !seen.contains(&old)
        {
            seen.push(old);
            before.push(ChildList::capture(world, old, &children_of(world, old)));
        }
    }
    let label = match block.len() {
        1 => "Reorder".to_string(),
        n => format!("Reorder {n} entities"),
    };
    Ok(InsertPlan {
        command: Some(ReorderSiblings {
            reparent: reparent.command,
            before,
            after: vec![ChildList::capture(world, parent, &order)],
            label,
        }),
        moved: block,
        order,
    })
}

/// Pushes an already-applied command on the world's undo stack.
fn push_undo(world: &mut World, command: ReorderSiblings) {
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(command));
}

/// Plans, applies and pushes a drop between rows (one undo entry; nothing is pushed when
/// nothing changes).
///
/// # Errors
/// See [`plan_insert`].
pub fn insert_entities(
    world: &mut World,
    entities: &[Entity],
    parent: Entity,
    index: usize,
    keep_world: bool,
) -> Result<InsertPlan, ReorderError> {
    let mut plan = plan_insert(world, entities, parent, index, keep_world)?;
    if let Some(mut command) = plan.command.take() {
        command.apply_or_unwind(world);
        push_undo(world, command);
    }
    Ok(plan)
}

/// `order` with every moving item shifted one place up (or down) past a non-moving neighbor. A
/// run of moving items moves as a block; an item already at the edge, or behind another moving
/// item at the edge, stays.
#[must_use]
pub fn shift_siblings<T: Copy>(order: &[T], is_moving: impl Fn(&T) -> bool, up: bool) -> Vec<T> {
    let mut out = order.to_vec();
    let len = out.len();
    if up {
        for at in 1..len {
            if is_moving(&out[at]) && !is_moving(&out[at - 1]) {
                out.swap(at, at - 1);
            }
        }
    } else {
        for at in (0..len.saturating_sub(1)).rev() {
            if is_moving(&out[at]) && !is_moving(&out[at + 1]) {
                out.swap(at, at + 1);
            }
        }
    }
    out
}

/// What [`plan_move`] decided.
#[derive(Debug, Clone)]
pub struct MovePlan {
    /// The command (not yet applied). `None` when nothing moves.
    pub command: Option<ReorderSiblings>,
    /// The entities whose place changed.
    pub moved: Vec<Entity>,
    /// Top-level entities, which have no saved order (left in place).
    pub skipped: Vec<Entity>,
}

/// Plans shifting `entities` one place up or down among their siblings: each parent's selected
/// children move as a block, children of different parents independently.
///
/// # Errors
/// [`ReorderError::Hierarchy`] when an entity is missing, internal or feed-owned, or none is
/// given.
pub fn plan_move(world: &World, entities: &[Entity], up: bool) -> Result<MovePlan, ReorderError> {
    hierarchy_ops::validate_entities(world, entities)?;
    // Every selected entity moves among its own siblings: a selected ancestor does not change a
    // child's index under its parent, so no ancestor filtering applies here.
    let mut groups: Vec<(Entity, Vec<Entity>)> = Vec::new();
    let mut skipped = Vec::new();
    for &entity in entities {
        match world.get::<ChildOf>(entity).map(ChildOf::parent) {
            Some(parent) => match groups.iter_mut().find(|(p, _)| *p == parent) {
                Some((_, members)) => {
                    if !members.contains(&entity) {
                        members.push(entity);
                    }
                }
                None => groups.push((parent, vec![entity])),
            },
            None => {
                if !skipped.contains(&entity) {
                    skipped.push(entity);
                }
            }
        }
    }
    let mut before = Vec::new();
    let mut after = Vec::new();
    let mut moved = Vec::new();
    for (parent, members) in groups {
        let current = children_of(world, parent);
        let next = shift_siblings(&current, |e| members.contains(e), up);
        if next == current {
            continue;
        }
        moved.extend(
            members
                .iter()
                .copied()
                .filter(|e| current.iter().position(|c| c == e) != next.iter().position(|c| c == e)),
        );
        before.push(ChildList::capture(world, parent, &current));
        after.push(ChildList::capture(world, parent, &next));
    }
    let command = (!after.is_empty()).then(|| ReorderSiblings {
        reparent: ReparentEntities::default(),
        before,
        after,
        label: if up { "Move up" } else { "Move down" }.to_string(),
    });
    Ok(MovePlan {
        command,
        moved,
        skipped,
    })
}

/// Plans, applies and pushes a move (one undo entry; nothing is pushed when nothing moves).
///
/// # Errors
/// See [`plan_move`].
pub fn move_siblings(world: &mut World, entities: &[Entity], up: bool) -> Result<MovePlan, ReorderError> {
    let mut plan = plan_move(world, entities, up)?;
    if let Some(mut command) = plan.command.take() {
        command.apply_or_unwind(world);
        push_undo(world, command);
    }
    Ok(plan)
}

/// Where on a row a drop lands: in the top quarter it goes before the row, in the bottom quarter
/// after it, in between onto (into) it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropSlot {
    /// Above the row: insert before it among its siblings.
    Before,
    /// On the row: reparent under it.
    Into,
    /// Below the row: insert after it (first child when the row is open with children).
    After,
}

/// The slot for a pointer at height `y` over a row spanning `top..bottom`.
#[must_use]
pub fn drop_slot(top: f32, bottom: f32, y: f32) -> DropSlot {
    let band = (bottom - top) * 0.25;
    if y < top + band {
        DropSlot::Before
    } else if y > bottom - band {
        DropSlot::After
    } else {
        DropSlot::Into
    }
}

/// The (parent, index) a drop in `slot` of `row` inserts at, `None` for [`DropSlot::Into`] and
/// for a top-level row (roots have no saved order: such drops reparent onto the row). Below an
/// open row that has children the drop becomes its first child, the row drawn right under the
/// line.
#[must_use]
pub fn insertion_point(
    world: &World,
    row: Entity,
    slot: DropSlot,
    open_with_children: bool,
) -> Option<(Entity, usize)> {
    match slot {
        DropSlot::Into => None,
        DropSlot::After if open_with_children => Some((row, 0)),
        DropSlot::Before | DropSlot::After => {
            let parent = world.get::<ChildOf>(row)?.parent();
            let index = regia_scene::hierarchy::sibling_index(world, row)?;
            Some((parent, if slot == DropSlot::After { index + 1 } else { index }))
        }
    }
}

/// A row a drag can rest on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HoverRow {
    /// An entity row.
    Entity(Entity),
    /// A folder row (its path).
    Folder(String),
}

/// Where the drag pointer is this frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Over {
    /// On a row; `closed` when the row is closed and has something to show.
    Row {
        /// The row.
        row: HoverRow,
        /// Closed with content.
        closed: bool,
    },
    /// Inside the tree but between or beside rows.
    Gap,
    /// Outside the tree.
    Outside,
}

/// One open-state change [`HoverOpen`] asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverChange {
    /// The row.
    pub row: HoverRow,
    /// Open (true) or close.
    pub open: bool,
}

/// Hover-open during a drag: which closed row the drag rests on since when, and which rows it
/// opened (only those are closed again). Fed once per frame while a drag is live.
#[derive(Debug, Clone, Default)]
pub struct HoverOpen {
    resting: Option<(HoverRow, f64)>,
    opened: Vec<HoverRow>,
    dragging: bool,
}

impl HoverOpen {
    /// A drag is being followed.
    #[must_use]
    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    /// When the drag started resting on a closed row (seconds, the frame clock), if it is.
    #[must_use]
    pub fn resting_since(&self) -> Option<f64> {
        self.resting.as_ref().map(|(_, since)| *since)
    }

    /// The rows this drag opened, in opening order.
    #[must_use]
    pub fn opened(&self) -> &[HoverRow] {
        &self.opened
    }

    /// One frame of a live drag at time `now` (seconds). `within(row, outer)` is true when `row`
    /// is `outer` or is drawn inside it. Rows this drag opened that the pointer is no longer
    /// within close; outside the tree all of them close; a closed row the pointer has rested on
    /// for [`HOVER_OPEN_SECONDS`] opens.
    pub fn drag_frame(
        &mut self,
        now: f64,
        over: Over,
        within: impl Fn(&HoverRow, &HoverRow) -> bool,
    ) -> Vec<HoverChange> {
        self.dragging = true;
        let mut changes = Vec::new();
        match over {
            Over::Outside => {
                self.resting = None;
                changes.extend(
                    self.opened
                        .drain(..)
                        .rev()
                        .map(|row| HoverChange { row, open: false }),
                );
            }
            Over::Gap => self.resting = None,
            Over::Row { row, closed } => {
                let mut kept = Vec::with_capacity(self.opened.len());
                for opened in self.opened.drain(..) {
                    if within(&row, &opened) {
                        kept.push(opened);
                    } else {
                        changes.push(HoverChange {
                            row: opened,
                            open: false,
                        });
                    }
                }
                self.opened = kept;
                if !closed {
                    self.resting = None;
                } else {
                    match &self.resting {
                        Some((resting, since)) if *resting == row => {
                            if now - since >= HOVER_OPEN_SECONDS {
                                self.resting = None;
                                self.opened.push(row.clone());
                                changes.push(HoverChange { row, open: true });
                            }
                        }
                        _ => self.resting = Some((row, now)),
                    }
                }
            }
        }
        changes
    }

    /// The drag ended: dropped on `dropped_on` (`None` = cancelled, or released outside the
    /// rows). Opened rows the drop landed within stay open (the dropped entities show there); the
    /// rest close.
    pub fn drag_end(
        &mut self,
        dropped_on: Option<&HoverRow>,
        within: impl Fn(&HoverRow, &HoverRow) -> bool,
    ) -> Vec<HoverChange> {
        self.resting = None;
        self.dragging = false;
        self.opened
            .drain(..)
            .rev()
            .filter(|opened| !dropped_on.is_some_and(|row| within(row, opened)))
            .map(|row| HoverChange { row, open: false })
            .collect()
    }
}

/// Whether `row` is `outer` or drawn inside it: an entity inside its ancestors' rows and its
/// root's folder; a folder inside its parent folders.
#[must_use]
pub fn row_within(world: &World, row: &HoverRow, outer: &HoverRow) -> bool {
    if row == outer {
        return true;
    }
    match (row, outer) {
        (HoverRow::Entity(entity), HoverRow::Entity(ancestor)) => {
            hierarchy_ops::ancestors(world, *entity).contains(ancestor)
        }
        (HoverRow::Entity(entity), HoverRow::Folder(folder)) => {
            let root = hierarchy_ops::ancestors(world, *entity)
                .last()
                .copied()
                .unwrap_or(*entity);
            crate::outliner_folders::folder_of(world, root)
                .is_some_and(|path| crate::outliner_folders::is_within(&path, folder))
        }
        (HoverRow::Folder(path), HoverRow::Folder(folder)) => {
            crate::outliner_folders::is_within(path, folder)
        }
        (HoverRow::Folder(_), HoverRow::Entity(_)) => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Agent methods.

/// The error for a refused reorder.
fn reorder_rpc_error(err: &ReorderError) -> RpcError {
    match err {
        ReorderError::Hierarchy(err) => crate::hierarchy_agent::hierarchy_rpc_error(err),
        ReorderError::NoParent => crate::outliner::outliner_error(true, err.code(), err.to_string()),
    }
}

fn ids(entities: &[Entity]) -> Vec<u64> {
    entities.iter().map(|e| e.to_bits()).collect()
}

fn undo_depth(world: &World) -> usize {
    world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth)
}

/// `editor.outliner_reorder`: a drop between rows.
fn outliner_reorder_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entities = crate::hierarchy_agent::entities_param(world, params)?;
    let parent = match params.get("parent") {
        None | Some(Value::Null) => return Err(reorder_rpc_error(&ReorderError::NoParent)),
        Some(_) => crate::outliner::entity_param(params, "parent")?,
    };
    let parent = crate::command::resolve_entity(world, parent.to_bits()).unwrap_or(parent);
    let index = match params.get("index") {
        None | Some(Value::Null) => usize::MAX,
        Some(value) => value
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .ok_or_else(|| RpcError::wrong_type("index", "a nonnegative integer"))?,
    };
    let keep_world = crate::outliner::bool_param(params, "keep_world", true)?;
    let plan =
        insert_entities(world, &entities, parent, index, keep_world).map_err(|e| reorder_rpc_error(&e))?;
    Ok(json!({
        "moved": ids(&plan.moved),
        "order": ids(&children_of(world, parent)),
        "undoable": undo_depth(world),
    }))
}

/// `editor.outliner_move_siblings`: Alt+Up / Alt+Down.
fn outliner_move_siblings_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let up = match params.get("direction").and_then(Value::as_str) {
        Some("up") => true,
        Some("down") => false,
        _ => {
            return Err(crate::outliner::outliner_error(
                true,
                "reorder_bad_direction",
                "`direction` must be \"up\" or \"down\"".to_string(),
            ));
        }
    };
    let entities = crate::hierarchy_agent::entities_param(world, params)?;
    let plan = move_siblings(world, &entities, up).map_err(|e| reorder_rpc_error(&e))?;
    Ok(json!({
        "moved": ids(&plan.moved),
        "skipped": ids(&plan.skipped),
        "undoable": undo_depth(world),
    }))
}

/// One step of an `editor.outliner_drag_hover` path.
fn hover_step(
    world: &World,
    view: &crate::outliner::OutlinerView,
    pending: &HashMap<HoverRow, bool>,
    step: &Value,
) -> Result<Over, RpcError> {
    if let Some(bits) = step.get("entity").filter(|v| !v.is_null()) {
        let raw = bits
            .as_u64()
            .ok_or_else(|| RpcError::wrong_type("entity", "an entity id"))?;
        let parsed = crate::command::entity_from_bits(raw)
            .ok_or_else(|| RpcError::wrong_type("entity", "an entity id"))?;
        let entity = crate::command::resolve_entity(world, raw).unwrap_or(parsed);
        if world.get_entity(entity).is_err() || crate::visibility::is_hidden(world, entity) {
            return Err(crate::outliner::outliner_error(
                false,
                "hover_row_missing",
                format!("entity {bits} is not an Outliner row"),
            ));
        }
        let has_children = world.get::<Children>(entity).is_some_and(|c| !c.is_empty());
        let row = HoverRow::Entity(entity);
        let open = pending.get(&row).copied().unwrap_or_else(|| view.is_open(entity));
        return Ok(Over::Row {
            row,
            closed: has_children && !open,
        });
    }
    if let Some(path) = step.get("folder").filter(|v| !v.is_null()) {
        let path = path
            .as_str()
            .ok_or_else(|| RpcError::wrong_type("folder", "a folder path"))?;
        if !crate::outliner_folders::all_folders(world).contains(path) {
            return Err(crate::outliner::outliner_error(
                false,
                "hover_row_missing",
                format!("folder {path:?} does not exist"),
            ));
        }
        let row = HoverRow::Folder(path.to_string());
        let open = pending
            .get(&row)
            .copied()
            .unwrap_or_else(|| view.is_folder_open(path));
        return Ok(Over::Row { row, closed: !open });
    }
    if step.get("outside").and_then(Value::as_bool) == Some(true) {
        return Ok(Over::Outside);
    }
    Err(crate::outliner::outliner_error(
        true,
        "hover_bad_step",
        "each path step needs `entity`, `folder` or `outside: true`".to_string(),
    ))
}

fn row_json(row: &HoverRow) -> Value {
    match row {
        HoverRow::Entity(entity) => json!({ "entity": entity.to_bits() }),
        HoverRow::Folder(path) => json!({ "folder": path }),
    }
}

/// Applies hover changes to the view, collecting them for the result.
fn apply_changes(
    view: &mut crate::outliner::OutlinerView,
    changes: Vec<HoverChange>,
    opened: &mut Vec<Value>,
    closed: &mut Vec<Value>,
) {
    for change in changes {
        match &change.row {
            HoverRow::Entity(entity) => view.set_open(*entity, change.open),
            HoverRow::Folder(path) => view.set_folder_open(path, change.open),
        }
        if change.open {
            opened.push(row_json(&change.row));
        } else {
            closed.push(row_json(&change.row));
        }
    }
}

/// `editor.outliner_drag_hover`: replays a drag's path over the Outliner's rows through the
/// panel's hover-open rules (view state only).
fn outliner_drag_hover_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let steps = params
        .get("path")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::wrong_type("path", "an array of steps"))?;
    let drop = crate::outliner::bool_param(params, "drop", false)?;
    let mut view = world
        .remove_resource::<crate::outliner::OutlinerView>()
        .unwrap_or_default();
    let result = (|| {
        let world: &World = world;
        let within = |row: &HoverRow, outer: &HoverRow| row_within(world, row, outer);
        let mut hover = HoverOpen::default();
        let mut pending: HashMap<HoverRow, bool> = HashMap::new();
        let mut all_changes: Vec<HoverChange> = Vec::new();
        let mut clock = 0.0_f64;
        let mut last: Option<HoverRow> = None;
        for step in steps {
            let over = hover_step(world, &view, &pending, step)?;
            let seconds = match step.get("seconds") {
                None | Some(Value::Null) => 0.0,
                Some(value) => value
                    .as_f64()
                    .filter(|s| s.is_finite() && *s >= 0.0)
                    .ok_or_else(|| RpcError::wrong_type("seconds", "a nonnegative number"))?,
            };
            last = match &over {
                Over::Row { row, .. } => Some(row.clone()),
                _ => None,
            };
            // Arriving on the step, then still on it `seconds` later.
            for change in hover.drag_frame(clock, over.clone(), within) {
                pending.insert(change.row.clone(), change.open);
                all_changes.push(change);
            }
            clock += seconds;
            let over = match over {
                Over::Row { row, .. } => hover_step(world, &view, &pending, &row_json(&row))?,
                other => other,
            };
            for change in hover.drag_frame(clock, over, within) {
                pending.insert(change.row.clone(), change.open);
                all_changes.push(change);
            }
        }
        let dropped_on = if drop { last.as_ref() } else { None };
        all_changes.extend(hover.drag_end(dropped_on, within));
        Ok::<_, RpcError>(all_changes)
    })();
    match result {
        Ok(changes) => {
            let (mut opened, mut closed) = (Vec::new(), Vec::new());
            apply_changes(&mut view, changes, &mut opened, &mut closed);
            world.insert_resource(view);
            Ok(json!({ "opened": opened, "closed": closed }))
        }
        Err(err) => {
            world.insert_resource(view);
            Err(err)
        }
    }
}

/// The sibling-order and hover-open methods (ADR-13586), registered with the Outliner's.
#[must_use]
pub fn methods() -> Vec<(regia_agent::schema::MethodSchema, crate::viewport_agent::Handler)> {
    use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
    vec![
        (
            MethodSchema {
                name: "editor.outliner_reorder",
                tool: "outliner_reorder",
                description: "Put entities at a place among a parent's children, as a drop between two \
                    Outliner rows does: entities from elsewhere are reparented first. One undo step. The \
                    order is saved in the level and used by 2D draw order and UI layout.",
                params: &[
                    ParamSchema {
                        name: "entities",
                        kind: "array",
                        required: false,
                        description: "Entity ids (default: the selection).",
                    },
                    ParamSchema {
                        name: "parent",
                        kind: "integer",
                        required: true,
                        description: "The parent whose children are reordered (top-level entities have no \
                            saved order: null is refused with reorder_needs_parent).",
                    },
                    ParamSchema {
                        name: "index",
                        kind: "integer",
                        required: false,
                        description: "The place among the parent's current children (0 = first; default \
                            and past the end = last).",
                    },
                    ParamSchema {
                        name: "keep_world",
                        kind: "boolean",
                        required: false,
                        description: "Entities from another parent keep their world pose (default true).",
                    },
                ],
                result: "{ moved, order, undoable }",
                mutating: true,
                permission: Permission::EditScene,
            },
            outliner_reorder_method as crate::viewport_agent::Handler,
        ),
        (
            MethodSchema {
                name: "editor.outliner_move_siblings",
                tool: "outliner_move_siblings",
                description: "Move entities one place up or down among their siblings (Alt+Up / Alt+Down in \
                    the Outliner): selected siblings move as a block. One undo step; top-level entities \
                    are skipped.",
                params: &[
                    ParamSchema {
                        name: "entities",
                        kind: "array",
                        required: false,
                        description: "Entity ids (default: the selection).",
                    },
                    ParamSchema {
                        name: "direction",
                        kind: "string",
                        required: true,
                        description: "\"up\" or \"down\".",
                    },
                ],
                result: "{ moved, skipped, undoable }",
                mutating: true,
                permission: Permission::EditScene,
            },
            outliner_move_siblings_method as crate::viewport_agent::Handler,
        ),
        (
            MethodSchema {
                name: "editor.outliner_drag_hover",
                tool: "outliner_drag_hover",
                description: "Replay a drag's path over Outliner rows: a closed row or folder the drag rests on \
                    opens after the hover delay, and rows opened that way close when the drag leaves them \
                    or ends without a drop inside them. View state only.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "array",
                        required: true,
                        description: "Steps: { entity } or { folder } (a row) or { outside: true }, each with \
                            seconds (how long the drag rests there, default 0).",
                    },
                    ParamSchema {
                        name: "drop",
                        kind: "boolean",
                        required: false,
                        description: "The drag ends with a drop on the last step's row (default false: \
                            cancelled).",
                    },
                ],
                result: "{ opened, closed }",
                mutating: false,
                permission: Permission::Read,
            },
            outliner_drag_hover_method as crate::viewport_agent::Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> World {
        let mut world = World::new();
        world.init_resource::<crate::selection::Selection>();
        world
    }

    fn named(world: &mut World, parent: Option<Entity>) -> Entity {
        let entity = world.spawn_empty().id();
        if let Some(parent) = parent {
            world.entity_mut(entity).insert(ChildOf(parent));
        }
        entity
    }

    /// OUT-02: a drop between rows inserts at that place, reparenting entities from another
    /// parent; undo puts both parents' lists back and redo replays it.
    #[test]
    fn reorder_siblings_inserts_and_undo_restores_both_parents() {
        let mut world = world();
        let left = named(&mut world, None);
        let right = named(&mut world, None);
        let a = named(&mut world, Some(left));
        let b = named(&mut world, Some(left));
        let c = named(&mut world, Some(left));
        let x = named(&mut world, Some(right));
        let y = named(&mut world, Some(right));
        // c to the front of its own parent.
        let plan = insert_entities(&mut world, &[c], left, 0, true).expect("reorder");
        assert_eq!(plan.order, vec![c, a, b]);
        assert_eq!(children_of(&world, left), vec![c, a, b]);
        // x from the other parent between a and b (index 2 of the current c, a, b).
        insert_entities(&mut world, &[x], left, 2, true).expect("insert");
        assert_eq!(children_of(&world, left), vec![c, a, x, b]);
        assert_eq!(children_of(&world, right), vec![y]);
        let depth = world.resource::<UndoStack>().undo_depth();
        assert_eq!(depth, 2, "one undo entry per edit");
        crate::command::undo_world(&mut world);
        assert_eq!(children_of(&world, left), vec![c, a, b]);
        assert_eq!(children_of(&world, right), vec![x, y], "x back in its old place");
        crate::command::undo_world(&mut world);
        assert_eq!(children_of(&world, left), vec![a, b, c]);
        crate::command::redo_world(&mut world);
        crate::command::redo_world(&mut world);
        assert_eq!(children_of(&world, left), vec![c, a, x, b]);
        // A drop that changes nothing pushes nothing.
        let plan = insert_entities(&mut world, &[a], left, 1, true).expect("no-op");
        assert!(plan.moved.is_empty());
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 2);
        // A parent inside the moved subtree is refused.
        let err = insert_entities(&mut world, &[left], a, 0, true).expect_err("cycle");
        assert_eq!(err.code(), "hierarchy_cycle");
    }

    /// OUT-02: the move keys shift the selection one place among its siblings, as a block, and
    /// skip top-level entities.
    #[test]
    fn move_keys_shift_selection_among_siblings() {
        assert_eq!(
            shift_siblings(&[1, 2, 3, 4], |v| *v == 3 || *v == 4, true),
            vec![1, 3, 4, 2]
        );
        assert_eq!(shift_siblings(&[1, 2, 3, 4], |v| *v == 1, true), vec![1, 2, 3, 4]);
        assert_eq!(
            shift_siblings(&[1, 2, 3, 4], |v| *v == 1 || *v == 3, false),
            vec![2, 1, 4, 3]
        );
        assert_eq!(
            shift_siblings(&[1, 2, 3, 4], |v| *v == 4, false),
            vec![1, 2, 3, 4]
        );

        let mut world = world();
        let parent = named(&mut world, None);
        let a = named(&mut world, Some(parent));
        let b = named(&mut world, Some(parent));
        let c = named(&mut world, Some(parent));
        let plan = move_siblings(&mut world, &[c, parent], true).expect("move up");
        assert_eq!(plan.moved, vec![c]);
        assert_eq!(plan.skipped, vec![parent]);
        assert_eq!(children_of(&world, parent), vec![a, c, b]);
        move_siblings(&mut world, &[a], false).expect("move down");
        assert_eq!(children_of(&world, parent), vec![c, a, b]);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 2);
        // At the edge nothing moves and nothing is pushed.
        let plan = move_siblings(&mut world, &[c], true).expect("edge");
        assert!(plan.moved.is_empty());
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 2);
        crate::command::undo_world(&mut world);
        assert_eq!(children_of(&world, parent), vec![a, c, b]);
    }

    /// OUT-02: the drop bands of a row and the (parent, index) they insert at.
    #[test]
    fn insertion_point_from_row_bands() {
        assert_eq!(drop_slot(0.0, 20.0, 2.0), DropSlot::Before);
        assert_eq!(drop_slot(0.0, 20.0, 10.0), DropSlot::Into);
        assert_eq!(drop_slot(0.0, 20.0, 18.0), DropSlot::After);
        let mut world = world();
        let parent = named(&mut world, None);
        let a = named(&mut world, Some(parent));
        let b = named(&mut world, Some(parent));
        let child = named(&mut world, Some(b));
        let _ = child;
        assert_eq!(
            insertion_point(&world, b, DropSlot::Before, false),
            Some((parent, 1))
        );
        assert_eq!(
            insertion_point(&world, a, DropSlot::After, false),
            Some((parent, 1))
        );
        assert_eq!(insertion_point(&world, b, DropSlot::After, true), Some((b, 0)));
        assert_eq!(
            insertion_point(&world, b, DropSlot::After, false),
            Some((parent, 2))
        );
        assert_eq!(insertion_point(&world, a, DropSlot::Into, false), None);
        assert_eq!(
            insertion_point(&world, parent, DropSlot::Before, false),
            None,
            "roots"
        );
    }

    /// OUT-08: a closed row opens after the drag rests on it; it closes again when the drag
    /// leaves it, or ends without a drop inside it; a drop inside keeps it open.
    #[test]
    fn hover_open_opens_after_rest_and_closes_when_drag_leaves() {
        let p = HoverRow::Folder("Props".into());
        let inner = HoverRow::Folder("Props/Rocks".into());
        let other = HoverRow::Folder("Lights".into());
        let within = |row: &HoverRow, outer: &HoverRow| match (row, outer) {
            (HoverRow::Folder(a), HoverRow::Folder(b)) => crate::outliner_folders::is_within(a, b),
            _ => row == outer,
        };
        let over = |row: &HoverRow, closed: bool| Over::Row {
            row: row.clone(),
            closed,
        };
        let mut hover = HoverOpen::default();
        assert!(hover.drag_frame(0.0, over(&p, true), within).is_empty());
        assert_eq!(hover.resting_since(), Some(0.0));
        assert!(
            hover.drag_frame(0.3, over(&p, true), within).is_empty(),
            "not yet"
        );
        let opened = hover.drag_frame(0.7, over(&p, true), within);
        assert_eq!(
            opened,
            vec![HoverChange {
                row: p.clone(),
                open: true
            }]
        );
        // Into the opened folder's content: stays open.
        assert!(hover.drag_frame(0.8, over(&inner, false), within).is_empty());
        // A gap keeps it; leaving to another row closes it.
        assert!(hover.drag_frame(0.9, Over::Gap, within).is_empty());
        let closed = hover.drag_frame(1.0, over(&other, false), within);
        assert_eq!(
            closed,
            vec![HoverChange {
                row: p.clone(),
                open: false
            }]
        );
        // Resting on a row then moving away before the delay opens nothing.
        hover.drag_frame(2.0, over(&p, true), within);
        assert!(hover.drag_frame(2.5, over(&other, false), within).is_empty());
        assert!(
            hover.drag_frame(3.5, over(&p, true), within).is_empty(),
            "rest restarts"
        );
        // Opened, then the drag is cancelled: it closes.
        assert_eq!(hover.drag_frame(4.2, over(&p, true), within).len(), 1);
        assert_eq!(hover.drag_end(None, within).len(), 1);
        assert!(!hover.is_dragging());
        // Opened, then dropped inside it: it stays open.
        hover.drag_frame(5.0, over(&p, true), within);
        hover.drag_frame(5.7, over(&p, true), within);
        assert_eq!(hover.opened(), std::slice::from_ref(&p));
        assert!(hover.drag_end(Some(&inner), within).is_empty());
        // Opened, then the drag leaves the tree: it closes.
        hover.drag_frame(6.0, over(&p, true), within);
        hover.drag_frame(6.7, over(&p, true), within);
        assert_eq!(hover.drag_frame(6.8, Over::Outside, within).len(), 1);
    }
}
