// SPDX-License-Identifier: MPL-2.0
//! Editor commands and the undo stack (`docs/specs/19-editor.md` § 1).
//!
//! Every edit the editor (human or agent) makes goes through here: a command captures enough
//! state to [`apply`](EditorCommand::apply) and [`revert`](EditorCommand::revert) itself against
//! the world, and the [`UndoStack`] keeps the ordered history with coalescing (continuous edits —
//! gizmo drags, slider scrubs — merge into one entry) and a cap of 500 entries.
//!
//! Reflection makes the generic commands possible: [`SetProperty`] clones the old and new field
//! values as reflected data, so no per-type edit code exists.

use std::any::Any;
use std::collections::{BTreeMap, HashMap, HashSet};

use regia_core::id::Guid;
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_ecs::reflect::{AppTypeRegistry, GetPath, PartialReflect, ReflectComponent};
use regia_ecs::serialize::ReflectCodec;
use regia_scene::level::{LevelMember, Persistent};
use regia_scene::prefab::OverrideEntry;
use regia_scene::prelude::{
    EntityGuid, PrefabInstance, SceneEntity, SceneFile, SpawnOptions, Transform, spawn_scene,
};
use regia_scene::spawn::SceneSpawnError;

pub(crate) mod changes;
mod guard;
pub(crate) mod pending_text;
#[cfg(test)]
mod safety_tests;
pub(crate) mod scope;

use guard::Fold;
pub use guard::{
    CommandRefused, guarded, guarded_write, panicked_rpc, revert_read_only_edits, run_command, write_check,
    write_check_with_notice,
};
pub(crate) use guard::{run_group, with_stack};
pub use scope::{FocusedHistory, HistoryScope, ScopeDoc, focused_history};

/// Resolves entity bits to an entity (`None` when the bits are not a valid id in this
/// bevy_ecs version's generation scheme).
pub(crate) fn entity_from_bits(bits: u64) -> Option<Entity> {
    Entity::try_from_bits(bits)
}

/// Where the entities an undo entry recorded live now.
///
/// Undoing a delete (and redoing a create) spawns the entities again from a snapshot: same
/// guids, new entity ids. Every entry recorded before that still holds the old ids, so each
/// command resolves its ids through this map ([`resolve_entity`]) instead of using them raw.
/// The commands that despawn and re-spawn fill it; it also remembers, per despawned guid, the
/// level membership, the `Persistent` marker, its parent and its place among its siblings, so a
/// restored entity is saved with its level and comes back where it was in the outliner.
#[derive(Resource, Default, Debug)]
pub struct EntityRemap {
    /// Old entity bits → current entity bits (path-compressed: never a chain).
    forward: HashMap<u64, u64>,
    /// Current entity bits → the old bits `forward` maps to them: the reverse index that lets
    /// [`Self::record`] move an entity's old ids without scanning every entry.
    backward: HashMap<u64, Vec<u64>>,
    /// What a despawn by an undo entry removed, by guid, until the entity is spawned again.
    buried: HashMap<Guid, Buried>,
}

/// One entity an undo entry despawned.
#[derive(Clone, Copy, Debug)]
struct Buried {
    /// Its entity bits when it was despawned.
    bits: u64,
    /// Its `LevelMember` level, if any.
    level: Option<u128>,
    /// Whether it had `Persistent`.
    persistent: bool,
    /// Its parent's entity bits (`None` for a root). The snapshot of a deleted subtree re-roots
    /// a root whose parent stays alive; this puts it back under that parent.
    parent: Option<u64>,
    /// Its index among its parent's children (`None` for a root).
    sibling: Option<usize>,
}

impl EntityRemap {
    /// The current bits of an entity an entry recorded as `bits`: `bits` itself unless an undo
    /// or redo spawned that entity again, then the bits of the new one.
    #[must_use]
    pub fn resolve(&self, bits: u64) -> u64 {
        self.forward.get(&bits).copied().unwrap_or(bits)
    }

    /// Number of remapped ids (diagnostics, tests).
    #[must_use]
    pub fn len(&self) -> usize {
        self.forward.len()
    }

    /// Whether no id was remapped yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.forward.is_empty()
    }

    /// Records that the entity once `old` is `new` now. Older ids that pointed at `old` move to
    /// `new` as well, so a lookup is always one step. The cost is the number of old ids of that
    /// one entity, not the size of the map (a scan of every entry would make each live reload
    /// slower than the last). A stale mapping from `new` (an id that is live as itself again) is
    /// dropped with its reverse entry.
    fn record(&mut self, old: u64, new: u64) {
        if old == new {
            return;
        }
        if let Some(target) = self.forward.remove(&new) {
            self.unlink(target, new);
        }
        if let Some(target) = self.forward.remove(&old) {
            self.unlink(target, old);
        }
        let mut moved = self.backward.remove(&old).unwrap_or_default();
        moved.retain(|bits| *bits != new);
        for bits in &moved {
            self.forward.insert(*bits, new);
        }
        moved.push(old);
        self.forward.insert(old, new);
        self.backward.entry(new).or_default().extend(moved);
    }

    /// Drops `old` from the reverse entry of `target`.
    fn unlink(&mut self, target: u64, old: u64) {
        if let Some(olds) = self.backward.get_mut(&target) {
            olds.retain(|bits| *bits != old);
            if olds.is_empty() {
                self.backward.remove(&target);
            }
        }
    }
}

/// The live entity an undo entry recorded as `bits`, following [`EntityRemap`]; `None` when it
/// does not exist (any more). Host commands implementing [`EditorCommand`] should resolve their
/// stored ids through this too.
#[must_use]
pub fn resolve_entity(world: &World, bits: u64) -> Option<Entity> {
    let bits = world
        .get_resource::<EntityRemap>()
        .map_or(bits, |remap| remap.resolve(bits));
    entity_from_bits(bits).filter(|entity| world.get_entity(*entity).is_ok())
}

/// Despawns `roots` (with their subtrees) for an undo entry, remembering every despawned guid's
/// id, level membership and sibling place in [`EntityRemap`] so [`exhume`] can restore them.
pub(crate) fn bury_and_despawn(world: &mut World, roots: &[Entity], what: &str) {
    bury_records(world, roots);
    for root in roots {
        // A root may sit inside another root's subtree and be gone already.
        if world.get_entity(*root).is_ok()
            && let Err(err) = world.get_entity_mut(*root).map(|e| e.despawn())
        {
            tracing::warn!(target: "regia_editor", "{what}: {err}");
        }
    }
}

/// The bookkeeping half of [`bury_and_despawn`]: remembers every guid of `roots`' subtrees (id,
/// level membership, `Persistent`, parent and sibling place) in [`EntityRemap`] without despawning
/// anything. For an undo entry whose despawn happens elsewhere (`regia_scene::placed::break_placed`
/// despawns a placed-level instance itself), so [`spawn_and_exhume`] can still put the entities
/// back where they were and map their old ids. Returns the guids it noted.
pub(crate) fn bury_records(world: &mut World, roots: &[Entity]) -> Vec<Guid> {
    let mut found: Vec<(Guid, Buried)> = Vec::new();
    let mut stack: Vec<Entity> = roots.to_vec();
    while let Some(entity) = stack.pop() {
        if world.get_entity(entity).is_err() {
            continue;
        }
        if let Some(guid) = world.get::<EntityGuid>(entity) {
            let parent = world.get::<ChildOf>(entity).map(ChildOf::parent);
            let sibling = parent
                .and_then(|parent| world.get::<Children>(parent))
                .and_then(|children| {
                    let siblings: &[Entity] = children;
                    siblings.iter().position(|c| *c == entity)
                });
            found.push((
                guid.0,
                Buried {
                    bits: entity.to_bits(),
                    level: world.get::<LevelMember>(entity).map(|member| member.0),
                    persistent: world.get::<Persistent>(entity).is_some(),
                    parent: parent.map(Entity::to_bits),
                    sibling,
                },
            ));
        }
        if let Some(children) = world.get::<Children>(entity) {
            let children: &[Entity] = children;
            stack.extend_from_slice(children);
        }
    }
    let guids = found.iter().map(|(guid, _)| *guid).collect();
    let mut remap = world.get_resource_or_insert_with::<EntityRemap>(EntityRemap::default);
    for (guid, buried) in found {
        remap.buried.insert(guid, buried);
    }
    guids
}

/// Forgets the burial records of those `guids` whose entity is still alive: what
/// [`bury_records`] noted that the despawn kept after all (a placed level's former members,
/// and what sits under them, stay when its instance goes).
pub(crate) fn unbury_live(world: &mut World, guids: &[Guid]) {
    let alive: HashSet<Guid> = {
        let mut query = regia_ecs::ecs::query::QueryState::<&EntityGuid>::new(world);
        query.iter(world).map(|guid| guid.0).collect()
    };
    if let Some(mut remap) = world.get_resource_mut::<EntityRemap>() {
        for guid in guids.iter().filter(|guid| alive.contains(guid)) {
            remap.buried.remove(guid);
        }
    }
}

/// Records in [`EntityRemap`] that the entity an undo entry knew as `old` is `new` now.
pub(crate) fn record_respawn(world: &mut World, old: Entity, new: Entity) {
    world
        .get_resource_or_insert_with::<EntityRemap>(EntityRemap::default)
        .record(old.to_bits(), new.to_bits());
}

/// Spawns `file` for an undo entry and maps the entities it brings back to the ids they had
/// when [`bury_and_despawn`] removed them; restores their level membership, `Persistent` marker
/// and sibling order. Returns whether the spawn succeeded.
///
/// Component types the registry does not know are kept as raw RON (the editor's policy, the
/// same as a level open), so a component the snapshot carried that way comes back for the next
/// save instead of being dropped.
pub(crate) fn spawn_and_exhume(
    world: &mut World,
    file: &SceneFile,
    level: Option<regia_scene::prelude::LevelId>,
    what: &str,
) -> bool {
    match try_spawn_and_exhume(world, file, level) {
        Ok(()) => true,
        Err(err) => {
            tracing::error!(target: "regia_editor", "{what}: {err}");
            false
        }
    }
}

/// [`spawn_and_exhume`] that returns the spawn error instead of logging it. A failed spawn
/// leaves nothing behind (`spawn_scene` despawns its rows) and keeps the burial records, so the
/// same snapshot can be spawned again later.
pub(crate) fn try_spawn_and_exhume(
    world: &mut World,
    file: &SceneFile,
    level: Option<regia_scene::prelude::LevelId>,
) -> Result<(), regia_scene::spawn::SceneSpawnError> {
    let opts = SpawnOptions {
        level,
        persistent: false,
        unknown_types: regia_scene::spawn::UnknownTypePolicyOption::Preserve,
    };
    spawn_scene(world, file, &opts)?;
    exhume(world, file);
    Ok(())
}

/// The second half of [`spawn_and_exhume`], after the spawn.
fn exhume(world: &mut World, file: &SceneFile) {
    let roots: HashSet<Guid> = file.entities.iter().map(|record| record.guid).collect();
    exhume_roots(world, &roots);
}

/// [`exhume`] for entities a caller spawned itself with buried guids (a prefab instance
/// spawned with the root guid of the entity it replaces): maps the buried ids to the live
/// entities and restores level membership, `Persistent`, parent and sibling place.
pub(crate) fn exhume_guids(world: &mut World, guids: &[Guid]) {
    let roots: HashSet<Guid> = guids.iter().copied().collect();
    exhume_roots(world, &roots);
}

fn exhume_roots(world: &mut World, roots: &HashSet<Guid>) {
    let Some(mut remap) = world.remove_resource::<EntityRemap>() else {
        return;
    };
    // The roots, and everything the spawn put under them: the entities nested in an
    // instance's `added_children` and the instance's prefab-internal entities are buried too,
    // and need their level membership back (a level save keeps only level members).
    let mut live: Vec<(Entity, Buried)> = Vec::new();
    if !roots.is_empty() && !remap.buried.is_empty() {
        let mut stack: Vec<Entity> = Vec::new();
        let mut query = regia_ecs::ecs::query::QueryState::<(Entity, &EntityGuid)>::new(world);
        for (entity, guid) in query.iter(world) {
            if roots.contains(&guid.0) {
                stack.push(entity);
            }
        }
        let mut seen: HashSet<Entity> = HashSet::new();
        while let Some(entity) = stack.pop() {
            if !seen.insert(entity) {
                continue;
            }
            if let Some(guid) = world.get::<EntityGuid>(entity)
                && let Some(buried) = remap.buried.remove(&guid.0)
            {
                live.push((entity, buried));
            }
            if let Some(children) = world.get::<Children>(entity) {
                let children: &[Entity] = children;
                stack.extend_from_slice(children);
            }
        }
    }
    let mut places: Vec<(usize, Entity, Entity)> = Vec::new();
    for (entity, buried) in live {
        remap.record(buried.bits, entity.to_bits());
        // The parent the spawn gave it (inside the restored subtree), else the live parent it
        // had outside the subtree.
        let parent = world.get::<ChildOf>(entity).map(ChildOf::parent).or_else(|| {
            buried
                .parent
                .and_then(|bits| entity_from_bits(remap.resolve(bits)))
                .filter(|parent| world.get_entity(*parent).is_ok())
        });
        let mut entity_mut = world.entity_mut(entity);
        match buried.level {
            Some(level) => {
                entity_mut.insert(LevelMember(level));
            }
            None => {
                entity_mut.remove::<LevelMember>();
            }
        }
        if buried.persistent {
            entity_mut.insert(Persistent);
        } else {
            entity_mut.remove::<Persistent>();
        }
        // A deferred prefab carries its spawn context separately from the root's components.
        // Restore that context too, so children resolved after this undo keep their document.
        if let Some(mut pending) = entity_mut.get_mut::<regia_scene::prefab::PendingPrefab>() {
            pending.level = buried.level.unwrap_or(0);
            pending.persistent = buried.persistent;
        }
        if let (Some(parent), Some(index)) = (parent, buried.sibling) {
            places.push((index, parent, entity));
        }
    }
    world.insert_resource(remap);
    // Ascending index per parent rebuilds the original order (a restored parent's children
    // are all restored; a live parent's other children are as they were before the despawn).
    places.sort_by_key(|(index, _, _)| *index);
    for (index, parent, child) in places {
        if world.get_entity(parent).is_ok() {
            world.entity_mut(parent).insert_child(index, child);
        }
    }
}

/// Maximum entries kept in the undo history (older entries fall off, `specs/19` § 1).
pub const UNDO_CAP: usize = 500;

/// One reversible edit. Object-safe; stored boxed on the [`UndoStack`].
///
/// A history step runs in two phases when part of it can fail (an edit that also replaces files
/// on disk). [`prepare_apply`](Self::prepare_apply) or [`prepare_revert`](Self::prepare_revert)
/// runs first for every command of the step and may fail; the stack then runs
/// [`apply`](Self::apply) or [`revert`](Self::revert), which must not fail. A command whose step
/// cannot fail keeps the defaults.
pub trait EditorCommand: Any + Send + Sync {
    /// Applies the edit. Implementations may record what they did (spawned entity guids) so
    /// [`revert`](EditorCommand::revert) can undo it.
    ///
    /// Called after a successful [`prepare_apply`](Self::prepare_apply) by the stack. A caller
    /// that applies a command without preparing it (the first application of an edit, a
    /// [`CommandGroup`] abort) gets the command's own best effort.
    fn apply(&mut self, world: &mut World);
    /// Reverts the last [`apply`](EditorCommand::apply).
    ///
    /// Called after a successful [`prepare_revert`](Self::prepare_revert) by the stack. A caller
    /// that reverts a command without preparing it gets the command's own best effort.
    fn revert(&mut self, world: &mut World);
    /// Phase one of a redo: everything that can fail and must happen before any command of the
    /// step changes the world. `Err` refuses the step: nothing changed, the stack does not move
    /// and [`unprepare`](Self::unprepare) runs for the commands of the step already prepared.
    fn prepare_apply(&mut self, _world: &mut World) -> Result<(), StepFailure> {
        Ok(())
    }
    /// Phase one of an undo: see [`prepare_apply`](Self::prepare_apply).
    fn prepare_revert(&mut self, _world: &mut World) -> Result<(), StepFailure> {
        Ok(())
    }
    /// [`apply`](Self::apply), all or nothing: when it panics, what it had already changed is
    /// put back and the panic is returned as the failure (ADR-16776). A command made of other
    /// commands overrides it so that only the parts already applied are put back.
    fn try_apply(&mut self, world: &mut World) -> Result<(), StepFailure> {
        guard::run_step(self, world, HistoryDirection::Redo)
    }
    /// [`revert`](Self::revert), all or nothing: see [`try_apply`](Self::try_apply).
    fn try_revert(&mut self, world: &mut World) -> Result<(), StepFailure> {
        guard::run_step(self, world, HistoryDirection::Undo)
    }
    /// [`apply`](Self::apply) for a command that is not in the history yet: a panic puts back what
    /// the command had already changed and then goes on, so the caller does not push it. The
    /// request that ran it reports the error ([`guarded`]).
    fn apply_or_unwind(&mut self, world: &mut World) {
        raise(self.try_apply(world).err());
    }
    /// The histories this edit belongs to. An edit of one document of a document editor names that
    /// document, so Ctrl+Z in that editor steps it even when a later scene edit is on top
    /// (ADR-16776); every other edit is stepped in chronological order.
    fn scopes(&self) -> Vec<HistoryScope> {
        vec![HistoryScope::Project]
    }
    /// Cancels a preparation whose step does not run (another command of the step failed to
    /// prepare): what [`prepare_apply`](Self::prepare_apply) or
    /// [`prepare_revert`](Self::prepare_revert) changed is put back.
    fn unprepare(&mut self) {}
    /// Coalesces `next` into this entry: returns `true` when `next` was absorbed (continuous
    /// edits like slider scrubs and gizmo drags), `false` when it must become its own entry.
    fn merge(&mut self, next: &dyn EditorCommand) -> bool;
    /// Whether applying or reverting this command changes the level document's state (drives
    /// dirty tracking, close prompts and autosave). File-only commands (for example an
    /// input-map rewrite that is already on disk) return `false`: they stay undoable without
    /// marking a saved level dirty.
    fn changes_level_state(&self) -> bool {
        true
    }
    /// Whether this command leaves everything as it was: its state before and its state after are
    /// equal. [`UndoStack::push`] records no entry for such a command, so a step of the history
    /// always changes something (ADR-16828). A command that cannot tell answers `false`, the
    /// default.
    fn changes_nothing(&self) -> bool {
        false
    }
    /// Optional change details for the history panel and agent. Empty means the command has
    /// not supplied details; it does not mean the command changed nothing.
    fn touched(&self) -> Vec<CommandTouch> {
        Vec::new()
    }
    /// What the entry does, for the UI ("Set Transform.translation").
    fn description(&self) -> String;
    /// Entity ids and asset paths touched by a host-specific command, for the Activity browser.
    /// Standard scene commands are recognized by the editor; custom commands may provide metadata here.
    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        (Vec::new(), Vec::new())
    }
    /// File text or byte lengths this command rewrote, for `editor.activity_diff`.
    /// `None` when the command did not rewrite a file.
    fn asset_rewrite(&self) -> Option<AssetRewrite> {
        None
    }
    /// Optional explicit author for this command (for example a remote co-editing commit).
    /// When `None`, the [`UndoStack`] uses its active request author or defaults to the local user.
    fn history_author(&self) -> Option<crate::history_author::HistoryAuthor> {
        None
    }
    /// Co-editing authorship metadata when this entry came from a live co-editing session; `None`
    /// for ordinary local edits.
    fn collab_origin(&self) -> Option<CollabOrigin> {
        None
    }
    /// Marks a co-editing entry no longer undoable after an intervening commit changed its
    /// entities (spec 127 § 7.5).
    fn mark_non_undoable(&mut self) {}
}

/// A file rewrite captured with an undo command, for the activity diff.
///
/// Text sides are `Some` when the command stored the file text. Both `None` means a binary
/// rewrite: only the byte lengths are reported.
pub struct AssetRewrite {
    /// Project-relative path.
    pub path: String,
    /// Text before the edit, when the command stored it.
    pub before_text: Option<String>,
    /// Text after the edit, when the command stored it.
    pub after_text: Option<String>,
    /// Byte length before the edit.
    pub bytes_before: u64,
    /// Byte length after the edit.
    pub bytes_after: u64,
}

/// Co-editing authorship attached to an undo entry applied during a live session (spec 127 §§ 6.5, 7.5, 10).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct CollabOrigin {
    /// Author participant id.
    pub author: u64,
    /// Display name of the author when the commit applied.
    pub author_name: String,
    /// Participant color slot (`0..8`, matching collaboration presence indicators).
    pub color_slot: u8,
    /// `true` when another participant (not this editor) authored the commit.
    pub remote: bool,
    /// Commit sequence in the session epoch, when committed on the edit channel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// Request id of the commit, used to mark it non-undoable on `collab_undo_conflict`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Entity revisions protected by this entry.
    pub affected: Vec<Guid>,
    /// `false` once an intervening commit made this entry no longer undoable.
    pub undoable: bool,
}

/// Wraps an [`EditorCommand`] with [`CollabOrigin`] metadata so co-editing commits live on the
/// single global [`UndoStack`] (cap [`UNDO_CAP`]) without coalescing across commits or authors.
pub struct CollabCommand {
    inner: Box<dyn EditorCommand>,
    origin: CollabOrigin,
}

impl CollabCommand {
    /// Wraps `inner` with co-editing authorship metadata.
    #[must_use]
    pub fn new(inner: Box<dyn EditorCommand>, origin: CollabOrigin) -> Self {
        Self { inner, origin }
    }
}

impl EditorCommand for CollabCommand {
    fn apply(&mut self, world: &mut World) {
        self.inner.apply(world);
    }

    fn revert(&mut self, world: &mut World) {
        self.inner.revert(world);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn try_apply(&mut self, world: &mut World) -> Result<(), StepFailure> {
        self.inner.try_apply(world)
    }

    fn try_revert(&mut self, world: &mut World) -> Result<(), StepFailure> {
        self.inner.try_revert(world)
    }

    fn scopes(&self) -> Vec<HistoryScope> {
        self.inner.scopes()
    }

    fn changes_level_state(&self) -> bool {
        self.inner.changes_level_state()
    }

    fn touched(&self) -> Vec<CommandTouch> {
        self.inner.touched()
    }

    fn description(&self) -> String {
        self.inner.description()
    }

    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        self.inner.activity_targets()
    }

    fn asset_rewrite(&self) -> Option<AssetRewrite> {
        self.inner.asset_rewrite()
    }

    fn history_author(&self) -> Option<crate::history_author::HistoryAuthor> {
        if self.origin.remote {
            Some(crate::history_author::HistoryAuthor::collaborator(
                self.origin.author_name.clone(),
            ))
        } else {
            self.inner.history_author()
        }
    }

    fn collab_origin(&self) -> Option<CollabOrigin> {
        Some(self.origin.clone())
    }

    fn mark_non_undoable(&mut self) {
        self.origin.undoable = false;
    }
}

/// Status hint recorded when a local undo is refused because the top undo entry belongs to
/// another co-editing participant or can no longer be undone (spec 127 § 7.5).
#[derive(Resource, Default, Debug, Clone, PartialEq, Eq)]
pub struct UndoNotice(pub Option<String>);

/// One document, entity or asset property affected by an undo command.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize)]
pub struct CommandTouch {
    /// Document path, or `level` for the edit world's current level.
    pub document: String,
    /// Entity id at edit time; resolve through [`resolve_entity`] after a respawn.
    pub entity: Option<u64>,
    /// Stable entity guid when the command stores scene records instead of entity ids.
    pub guid: Option<String>,
    /// Asset path, for document edits.
    pub asset: Option<String>,
    /// Component and field path; `None` denotes a structural edit.
    pub property: Option<String>,
}

impl CommandTouch {
    /// Details for an entity edit in the current level.
    #[must_use]
    pub fn entity(entity: u64, property: Option<String>) -> Self {
        Self {
            document: "level".into(),
            entity: Some(entity),
            guid: None,
            asset: None,
            property,
        }
    }

    /// Details for an asset document edit.
    #[must_use]
    pub fn asset(path: impl Into<String>, property: Option<String>) -> Self {
        let path = path.into();
        Self {
            document: path.clone(),
            entity: None,
            guid: None,
            asset: Some(path),
            property,
        }
    }
}

/// One entry in chronological history order. `index` is its after-entry boundary.
#[derive(Clone, Debug, serde::Serialize)]
pub struct HistoryEntry {
    /// Stable session-local undo entry id (survives pruning and undo/redo).
    pub entry: u64,
    /// Boundary after this entry, starting at one; zero means before all retained entries.
    pub index: usize,
    /// Human-readable action label.
    pub description: String,
    /// Whether this entry is currently applied.
    pub applied: bool,
    /// Documents named by the command's details, without duplicates.
    pub documents: Vec<String>,
    /// Optional entity, asset and property details.
    pub touched: Vec<CommandTouch>,
    /// Who created this entry (local user, hosted/external agent, collaborator, or tool).
    pub author: crate::history_author::HistoryAuthor,
    /// When the entry was recorded, UTC Unix milliseconds.
    pub utc_unix_ms: u64,
    /// Co-editing authorship metadata when the entry came from a live session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collab: Option<CollabOrigin>,
}

/// A refused history or transaction operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum HistoryError {
    /// Begin was called while a transaction is open.
    #[error("transaction_nested")]
    Nested,
    /// Commit or abort was called with no open transaction.
    #[error("transaction_missing")]
    Missing,
    /// Navigation cannot run while edits are grouped.
    #[error("transaction_active")]
    Active,
    /// The requested boundary is outside retained history.
    #[error("history_index")]
    Index,
    /// A history jump stopped at an entry whose step could not run; nothing changed at that step
    /// and the history stays on its boundary. The reason is in the log.
    #[error("history_step_failed")]
    StepFailed,
}

/// Why a history step could not run ([`EditorCommand::prepare_apply`],
/// [`EditorCommand::prepare_revert`]): the step changed nothing and its entry stays where it was.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct StepFailure {
    /// What stopped the step, for the log, the notice and the agent result.
    pub reason: String,
}

impl StepFailure {
    /// A failure that reports `reason`.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

struct Transaction {
    id: u64,
    group: CommandGroup,
    state: u64,
    /// An agent's transaction (`editor.transaction_begin`): only pushes made while an agent request
    /// runs ([`UndoStack::set_agent_request`]) join it; any other push (a gizmo drag, a panel
    /// edit) is its own entry.
    agent: bool,
    author: crate::history_author::HistoryAuthor,
    utc_unix_ms: u64,
}

/// Errors from building or applying editor commands.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    /// The entity does not exist.
    #[error("entity {0} does not exist")]
    NoSuchEntity(u64),
    /// The component type is not registered for reflection.
    #[error("no reflected component {0}")]
    NoSuchComponent(String),
    /// The entity lacks the component.
    #[error("entity {0} has no {1}")]
    MissingComponent(u64, String),
    /// The reflected path does not exist.
    #[error("no field {1} in {0}")]
    NoSuchPath(String, String),
    /// A reflected value could not be cloned or applied.
    #[error("reflection error on {0}: {1}")]
    Reflect(String, String),
    /// A scene snapshot/spawn round trip failed.
    #[error("scene: {0}")]
    Scene(#[from] SceneSpawnError),
}

/// The reflected-component data of a type, resolved by short or full type name.
fn component_data(
    registry: &regia_ecs::reflect::TypeRegistry,
    name: &str,
) -> Result<ReflectComponent, CommandError> {
    registry
        .get_with_short_type_path(name)
        .or_else(|| regia_core::brand::lookup_type_path(name, |p| registry.get_with_type_path(p)))
        .and_then(|r| r.data::<ReflectComponent>().cloned())
        .ok_or_else(|| CommandError::NoSuchComponent(name.to_string()))
}

/// Reads a reflected field (or whole component) of one entity as a cloned value.
fn read_field(
    world: &World,
    entity: Entity,
    component: &str,
    path: &str,
) -> Result<Box<dyn PartialReflect>, CommandError> {
    let registry = world.resource::<AppTypeRegistry>().clone();
    let registry = registry.read();
    let data = component_data(&registry, component)?;
    let Ok(entity_ref) = world.get_entity(entity) else {
        return Err(CommandError::NoSuchEntity(entity.to_bits()));
    };
    let Some(value) = data.reflect(entity_ref) else {
        return Err(CommandError::MissingComponent(
            entity.to_bits(),
            component.to_string(),
        ));
    };
    let target: &str = if path.is_empty() { component } else { path };
    let field = value
        .reflect_path(path)
        .map_err(|_| CommandError::NoSuchPath(component.to_string(), path.to_string()))?;
    clone_partial(field).map_err(|e| CommandError::Reflect(target.to_string(), e.to_string()))
}

/// A concrete clone where the type supports it, otherwise a dynamic one: bevy_reflect 0.20 has
/// no `reflect_clone` for fixed-size arrays or dynamic values, so `[f32; 3]`, any struct holding
/// one and the inspector's edited copies come back dynamic. `try_apply` accepts either.
pub(crate) fn clone_partial(
    value: &dyn PartialReflect,
) -> Result<Box<dyn PartialReflect>, regia_ecs::reflect::ReflectCloneError> {
    match value.reflect_clone() {
        Ok(concrete) => Ok(concrete.into_partial_reflect()),
        Err(clone_err) => value.to_dynamic().map_err(|_| clone_err),
    }
}

/// Reads a reflected field (`""` = the whole component) of one entity as a cloned value — the
/// value a [`SetProperty`] on the same path would record as `old`.
///
/// # Errors
/// When the entity, component or path does not resolve.
pub fn read_property(
    world: &World,
    entity: Entity,
    component: &str,
    path: &str,
) -> Result<Box<dyn PartialReflect>, CommandError> {
    read_field(world, entity, component, path)
}

/// Applies a reflected value to a field (or whole component) of one entity.
fn write_field(
    world: &mut World,
    entity: Entity,
    component: &str,
    path: &str,
    value: &dyn PartialReflect,
) -> Result<(), CommandError> {
    let registry = world.resource::<AppTypeRegistry>().clone();
    let registry = registry.read();
    let data = component_data(&registry, component)?;
    let Ok(mut entity_mut) = world.get_entity_mut(entity) else {
        return Err(CommandError::NoSuchEntity(entity.to_bits()));
    };
    let Some(mut target) = data.reflect_mut(&mut entity_mut) else {
        return Err(CommandError::MissingComponent(
            entity.to_bits(),
            component.to_string(),
        ));
    };
    let field: &mut dyn PartialReflect = if path.is_empty() {
        target.as_partial_reflect_mut()
    } else {
        target
            .reflect_path_mut(path)
            .map_err(|_| CommandError::NoSuchPath(component.to_string(), path.to_string()))?
    };
    field
        .try_apply(value)
        .map_err(|e| CommandError::Reflect(format!("{component}.{path}"), e.to_string()))?;
    prune_to(field, value);
    Ok(())
}

/// Makes `target` structurally equal to `value` after a `try_apply`, which only ever grows
/// collections: drops list elements past `value`'s length, map keys and set elements `value`
/// lacks, recursively through structs, tuples, arrays and same-variant enums. Without it, undoing
/// an "add element" (or applying a shorter list) would leave the extra elements in place.
fn prune_to(target: &mut dyn PartialReflect, value: &dyn PartialReflect) {
    use regia_ecs::reflect::{ReflectMut, ReflectRef};
    match (target.reflect_mut(), value.reflect_ref()) {
        (ReflectMut::List(list), ReflectRef::List(other)) => {
            while list.len() > other.len() {
                list.pop();
            }
            for i in 0..list.len() {
                if let (Some(t), Some(v)) = (list.get_mut(i), other.get(i)) {
                    prune_to(t, v);
                }
            }
        }
        (ReflectMut::Array(array), ReflectRef::Array(other)) => {
            for i in 0..array.len() {
                if let (Some(t), Some(v)) = (array.get_mut(i), other.get(i)) {
                    prune_to(t, v);
                }
            }
        }
        (ReflectMut::Map(map), ReflectRef::Map(other)) => {
            map.retain(&mut |key, entry| match other.get(key) {
                Some(v) => {
                    prune_to(entry, v);
                    true
                }
                None => false,
            });
        }
        (ReflectMut::Set(set), ReflectRef::Set(other)) => {
            set.retain(&mut |element| other.contains(element));
        }
        (ReflectMut::Struct(fields), ReflectRef::Struct(other)) => {
            for i in 0..fields.field_len() {
                let name = fields.name_at(i).map(str::to_string);
                if let Some(name) = name
                    && let (Some(t), Some(v)) = (fields.field_at_mut(i), other.field(&name))
                {
                    prune_to(t, v);
                }
            }
        }
        (ReflectMut::TupleStruct(fields), ReflectRef::TupleStruct(other)) => {
            for i in 0..fields.field_len() {
                if let (Some(t), Some(v)) = (fields.field_mut(i), other.field(i)) {
                    prune_to(t, v);
                }
            }
        }
        (ReflectMut::Tuple(fields), ReflectRef::Tuple(other)) => {
            for i in 0..fields.field_len() {
                if let (Some(t), Some(v)) = (fields.field_mut(i), other.field(i)) {
                    prune_to(t, v);
                }
            }
        }
        (ReflectMut::Enum(variant), ReflectRef::Enum(other))
            if variant.variant_name() == other.variant_name() =>
        {
            for i in 0..variant.field_len() {
                if let (Some(t), Some(v)) = (variant.field_at_mut(i), other.field_at(i)) {
                    prune_to(t, v);
                }
            }
        }
        _ => {}
    }
}

/// Applies a validated document command and records it in the editor's global history.
pub(crate) fn apply_and_push(world: &mut World, mut command: impl EditorCommand + 'static) {
    command.apply_or_unwind(world);
    world
        .get_resource_or_insert_with(UndoStack::new)
        .push(Box::new(command));
}

/// Applies `command` as the next part of an edit whose earlier parts are `done`, and adds it to
/// them. When it panics the earlier parts, which no history entry holds yet, are reverted too
/// before the panic goes on (see [`EditorCommand::apply_or_unwind`]).
pub(crate) fn apply_next(
    world: &mut World,
    done: &mut Vec<Box<dyn EditorCommand>>,
    mut command: Box<dyn EditorCommand>,
) {
    if let Err(mut failure) = command.try_apply(world) {
        while let Some(mut earlier) = done.pop() {
            failure = guard::with_rollback(failure, earlier.try_revert(world));
        }
        raise(Some(failure));
    }
    done.push(command);
}

/// Lets a caught panic go on after the caller put its state in order. The payload is the failure's
/// text; the panic itself was logged when it was caught.
fn raise(failure: Option<StepFailure>) {
    if let Some(failure) = failure {
        std::panic::resume_unwind(Box::new(failure.reason));
    }
}

/// The concrete type of `other` when it is `T` (for [`EditorCommand::merge`] downcasts).
pub(crate) fn downcast_to<T: 'static>(other: &dyn EditorCommand) -> Option<&T> {
    (other as &dyn Any).downcast_ref::<T>()
}

/// Sets a reflected field of a component: `SetProperty { entity, component, path, old, new }`
/// (`specs/19` § 1).
pub struct SetProperty {
    /// Target entity (bits; entities are not `Copy` across command storage).
    pub entity: u64,
    /// Component type name.
    pub component: String,
    /// Reflected field path ("" = the whole component).
    pub path: String,
    /// Value before the edit.
    pub old: Box<dyn PartialReflect>,
    /// Value after the edit.
    pub new: Box<dyn PartialReflect>,
    /// Whether a following edit of the same field merges into this entry (slider scrubs, typing).
    /// Structural inspector edits (list add/remove/move, variant switches) set it to `false` so
    /// each is its own undo step.
    pub coalesce: bool,
}

impl SetProperty {
    /// Captures the current value and the new one.
    ///
    /// # Errors
    /// When the entity, component or path does not resolve ([`CommandError`]).
    pub fn capture(
        world: &World,
        entity: Entity,
        component: &str,
        path: &str,
        new: Box<dyn PartialReflect>,
    ) -> Result<Self, CommandError> {
        let old = read_field(world, entity, component, path)?;
        Ok(Self {
            entity: entity.to_bits(),
            component: component.to_string(),
            path: path.to_string(),
            old,
            new,
            coalesce: true,
        })
    }

    fn write(&self, world: &mut World, value: &dyn PartialReflect) {
        let Some(entity) = resolve_entity(world, self.entity) else {
            tracing::warn!(target: "regia_editor", "SetProperty: entity {} is gone", self.entity);
            return;
        };
        if let Err(err) = write_field(world, entity, &self.component, &self.path, value) {
            tracing::warn!(target: "regia_editor", "SetProperty: {err}");
        }
    }
}

impl EditorCommand for SetProperty {
    fn changes_nothing(&self) -> bool {
        self.old.reflect_partial_eq(self.new.as_ref()) == Some(true)
    }

    fn touched(&self) -> Vec<CommandTouch> {
        let property = if self.path.is_empty() {
            self.component.clone()
        } else {
            format!("{}.{}", self.component, self.path)
        };
        vec![CommandTouch::entity(self.entity, Some(property))]
    }

    fn apply(&mut self, world: &mut World) {
        self.write(world, self.new.as_ref());
    }

    fn revert(&mut self, world: &mut World) {
        self.write(world, self.old.as_ref());
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = downcast_to::<SetProperty>(next) else {
            return false;
        };
        if self.coalesce
            && next.coalesce
            && next.entity == self.entity
            && next.component == self.component
            && next.path == self.path
            && let Ok(new) = clone_partial(next.new.as_ref())
        {
            self.new = new;
            true
        } else {
            false
        }
    }

    fn description(&self) -> String {
        let field = if self.path.is_empty() {
            self.component.clone()
        } else {
            format!("{}.{}", self.component, self.path)
        };
        format!("Set {field}")
    }
}

/// Sets a whole `Transform` (gizmo drags): translation, rotation and scale in one undo entry,
/// with drag coalescing.
pub struct SetTransform {
    /// Target entity (bits).
    pub entity: u64,
    /// The transform before the edit.
    pub old: Transform,
    /// The transform after the edit.
    pub new: Transform,
}

impl SetTransform {
    /// Captures the entity's current `Transform` (identity when absent).
    #[must_use]
    pub fn capture(world: &World, entity: Entity, new: Transform) -> Self {
        Self {
            entity: entity.to_bits(),
            old: world
                .get::<Transform>(entity)
                .copied()
                .unwrap_or(Transform::IDENTITY),
            new,
        }
    }

    fn write(&self, world: &mut World, value: &Transform) {
        let Some(entity) = resolve_entity(world, self.entity) else {
            tracing::warn!(target: "regia_editor", "SetTransform: entity {} is gone", self.entity);
            return;
        };
        world.entity_mut(entity).insert(*value);
    }
}

impl EditorCommand for SetTransform {
    fn changes_nothing(&self) -> bool {
        self.old == self.new
    }

    fn touched(&self) -> Vec<CommandTouch> {
        vec![CommandTouch::entity(self.entity, Some("Transform".into()))]
    }

    fn apply(&mut self, world: &mut World) {
        self.write(world, &self.new);
    }

    fn revert(&mut self, world: &mut World) {
        self.write(world, &self.old);
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = downcast_to::<SetTransform>(next) else {
            return false;
        };
        if next.entity == self.entity {
            self.new = next.new;
            true
        } else {
            false
        }
    }

    fn description(&self) -> String {
        "Transform gizmo".to_string()
    }
}

/// One SpaceMouse Object-tool gesture (`docs/specs/29-spacemouse.md` § 2.3b): the transform
/// before and after, already applied live while the gesture ran. Never merges, so every gesture
/// is exactly one undo entry (a [`SetTransform`] would fold two gestures on one entity together).
pub struct TransformGesture(pub SetTransform);

impl EditorCommand for TransformGesture {
    fn changes_nothing(&self) -> bool {
        self.0.changes_nothing()
    }

    fn touched(&self) -> Vec<CommandTouch> {
        self.0.touched()
    }

    fn apply(&mut self, world: &mut World) {
        self.0.apply(world);
    }

    fn revert(&mut self, world: &mut World) {
        self.0.revert(world);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        "SpaceMouse object move".to_string()
    }
}

/// Spawns a serialized entity subtree; reverts by despawning the entities it created (tracked by
/// their stable scene guids).
pub struct SpawnEntities {
    /// The serialized subtree (guids are stable identity).
    pub file: SceneFile,
    /// Guids of every spawned entity (filled by the first `apply`).
    pub spawned_guids: Vec<Guid>,
    /// Entity bits from the latest apply, for Activity metadata. Initialize empty for a new command.
    pub spawned_entities: Vec<u64>,
}

impl SpawnEntities {
    /// Builds the command for one new entity with the given name, guid and transform.
    ///
    /// # Errors
    /// When the transform cannot be serialized through reflection.
    pub fn new_entity(
        world: &World,
        guid: Guid,
        name: &str,
        transform: Transform,
    ) -> Result<Self, CommandError> {
        let registry = world.resource::<AppTypeRegistry>().clone();
        let registry = registry.read();
        let mut codec = ReflectCodec::new(&registry);
        let text = codec
            .to_ron_typed(transform.as_partial_reflect())
            .map_err(|e| CommandError::Reflect("Transform".to_string(), e.to_string()))?;
        let raw = ron::value::RawValue::from_ron(text.trim_end())
            .map_err(|e| CommandError::Reflect("Transform".to_string(), e.to_string()))?;
        let mut file = SceneFile::new();
        file.entities.push(SceneEntity {
            guid,
            name: Some(name.to_string()),
            parent: None,
            components: BTreeMap::from([("regia_scene::transform::Transform".to_string(), raw.to_owned())]),
            prefab_instance: None,
        });
        Ok(Self {
            file,
            spawned_guids: Vec::new(),
            spawned_entities: Vec::new(),
        })
    }

    /// Adds a reflected component to the (first) entity this command spawns, keyed by its type
    /// path like a scene file stores it.
    ///
    /// # Errors
    /// When the component's type is not registered or cannot be serialized through reflection.
    pub fn with_component(mut self, world: &World, value: &dyn PartialReflect) -> Result<Self, CommandError> {
        let type_path = value.reflect_type_path().to_string();
        let registry = world.resource::<AppTypeRegistry>().clone();
        let registry = registry.read();
        let mut codec = ReflectCodec::new(&registry);
        let text = codec
            .to_ron_typed(value)
            .map_err(|e| CommandError::Reflect(type_path.clone(), e.to_string()))?;
        let raw = ron::value::RawValue::from_ron(text.trim_end())
            .map_err(|e| CommandError::Reflect(type_path.clone(), e.to_string()))?;
        if let Some(entity) = self.file.entities.first_mut() {
            entity.components.insert(type_path, raw.to_owned());
        }
        Ok(self)
    }

    pub(crate) fn try_apply_in_level(
        &mut self,
        world: &mut World,
        level: Option<regia_scene::prelude::LevelId>,
    ) -> Result<(), CommandError> {
        if self.spawned_guids.is_empty() {
            self.spawned_guids = self.file.entities.iter().map(|e| e.guid).collect();
            // Keep the placement's layer set in the snapshot for redo.
            crate::layers_panel::stamp_current_set(world, &mut self.file);
        }
        // A redo maps the re-created entities onto the ids later entries recorded.
        try_spawn_and_exhume(world, &self.file, level)?;
        let guids: HashSet<_> = self.spawned_guids.iter().copied().collect();
        self.spawned_entities = world
            .query::<(Entity, &EntityGuid)>()
            .iter(world)
            .filter_map(|(entity, guid)| guids.contains(&guid.0).then_some(entity.to_bits()))
            .collect();
        if let Some(mut table) = world.get_resource_mut::<regia_scene::layers::LayerTable>() {
            table.mark_dirty();
        }
        Ok(())
    }

    fn despawn_guids(world: &mut World, guids: &[Guid]) {
        let mut doomed: Vec<Entity> = Vec::new();
        {
            let mut query = regia_ecs::ecs::query::QueryState::<(Entity, &EntityGuid)>::new(world);
            for (entity, guid) in query.iter(world) {
                if guids.contains(&guid.0) {
                    doomed.push(entity);
                }
            }
        }
        bury_and_despawn(world, &doomed, "revert spawn");
    }
}

impl EditorCommand for SpawnEntities {
    fn touched(&self) -> Vec<CommandTouch> {
        record_guids(&self.file.entities)
            .into_iter()
            .map(|guid| CommandTouch {
                document: "level".into(),
                entity: None,
                guid: Some(guid.to_string()),
                asset: None,
                property: None,
            })
            .collect()
    }

    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        (self.spawned_entities.clone(), Vec::new())
    }

    fn apply(&mut self, world: &mut World) {
        // New entities land in the active level when several are open (ADR-7792).
        let level = crate::level_io::spawn_target_level(world);
        if let Err(err) = self.try_apply_in_level(world, level) {
            tracing::error!(target: "regia_editor", "spawn command failed: {err}");
        }
    }

    fn revert(&mut self, world: &mut World) {
        Self::despawn_guids(world, &self.spawned_guids);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        let name = self
            .file
            .entities
            .first()
            .and_then(|e| e.name.clone())
            .unwrap_or_else(|| "entity".to_string());
        format!("Create {name}")
    }
}

/// Snapshots the subtrees of `entities` (descendants included) before they change, using the
/// scene crate's canonical snapshotter so undo data is format-identical to level saves.
/// Empty when one of them cannot be written; other entities of the world do not matter.
pub(crate) fn subtree_snapshot(world: &mut World, entities: &[u64]) -> SceneFile {
    try_subtree_snapshot(world, entities).unwrap_or_else(|err| {
        tracing::warn!(target: "regia_editor", "subtree snapshot: {err}");
        SceneFile::new()
    })
}

fn try_subtree_snapshot(world: &mut World, entities: &[u64]) -> Result<SceneFile, SceneSpawnError> {
    // Collect the subtree of each target (descendants through `Children`).
    // A set, not a `Vec::contains` scan: a live reload snapshots every prefab instance at once.
    let mut keep: HashSet<Entity> = HashSet::new();
    for bits in entities {
        let Some(root) = resolve_entity(world, *bits) else {
            continue;
        };
        let mut stack = vec![root];
        while let Some(current) = stack.pop() {
            if !keep.insert(current) {
                continue;
            }
            if let Some(children) = world.get::<Children>(current) {
                let children: &[Entity] = children;
                stack.extend_from_slice(children);
            }
        }
    }
    // An entity whose parent is not kept becomes a root, an added child of a prefab instance that
    // stays included: the undo (`exhume`) puts it back under its live parent at its old place.
    regia_scene::spawn::snapshot_selection(world, &keep)
}

/// The records of `records` whose guid is in `kept`, as top-level records. `snapshot_scene`
/// writes an entity added on top of a prefab instance inside the instance record's
/// `added_children`, never at the top level: a kept added child of an instance that is not kept
/// is lifted out of it (with whatever it nests), so deleting or duplicating it alone still has
/// its record (ADR-7412). A kept instance keeps its own added children nested.
pub(crate) fn kept_records(records: Vec<SceneEntity>, kept: &HashSet<Guid>) -> Vec<SceneEntity> {
    let mut out = Vec::new();
    // Depth-first in file order, without recursion (instances nest inside added children).
    let mut stack: Vec<SceneEntity> = records.into_iter().rev().collect();
    while let Some(record) = stack.pop() {
        if kept.contains(&record.guid) {
            out.push(record);
        } else if let Some(instance) = record.prefab_instance {
            stack.extend(instance.added_children.into_iter().rev());
        }
    }
    out
}

/// Every guid in `records`, the records nested in instances' `added_children` included.
pub(crate) fn record_guids(records: &[SceneEntity]) -> Vec<Guid> {
    let mut guids = Vec::new();
    let mut stack: Vec<&SceneEntity> = records.iter().collect();
    while let Some(record) = stack.pop() {
        guids.push(record.guid);
        if let Some(instance) = &record.prefab_instance {
            stack.extend(instance.added_children.iter());
        }
    }
    guids
}

/// Undo entry for entities spawned by a caller that owns the spawn itself (prefab instances):
/// the first [`apply`](EditorCommand::apply) sees them alive and just snapshots them for redo;
/// after a revert (despawn) it re-spawns them from that snapshot.
pub struct SpawnedRoots {
    /// The spawned roots (bits).
    pub entities: Vec<u64>,
    /// Serialized snapshot for redo (captured on the first apply).
    pub snapshot: Option<SceneFile>,
}

impl EditorCommand for SpawnedRoots {
    fn touched(&self) -> Vec<CommandTouch> {
        self.entities
            .iter()
            .map(|id| CommandTouch::entity(*id, None))
            .collect()
    }

    fn apply(&mut self, world: &mut World) {
        let all_alive = self
            .entities
            .iter()
            .all(|bits| resolve_entity(world, *bits).is_some());
        if all_alive {
            if self.snapshot.is_none() {
                self.snapshot = Some(subtree_snapshot(world, &self.entities));
            }
            return;
        }
        // Redo: re-spawn from the snapshot, back into the level and onto the ids the revert
        // recorded (later entries refer to them).
        if let Some(file) = &self.snapshot {
            spawn_and_exhume(world, file, None, "redo spawn");
        }
    }

    fn revert(&mut self, world: &mut World) {
        let roots: Vec<Entity> = self
            .entities
            .iter()
            .filter_map(|bits| resolve_entity(world, *bits))
            .collect();
        bury_and_despawn(world, &roots, "revert spawn");
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        "Spawn entity".to_string()
    }
}

/// Despawns entities (with their subtrees); reverts by re-spawning the serialized snapshot.
pub struct DespawnEntities {
    /// Entities to remove (bits).
    pub entities: Vec<u64>,
    /// Serialized snapshot of the removed subtrees (filled by the first `apply`).
    pub snapshot: Option<SceneFile>,
}

impl DespawnEntities {
    /// The deletion of `entities` with its undo snapshot taken, before the caller changes anything.
    /// `Err` when one of them cannot be written: undo could not bring it back.
    pub(crate) fn prepared(world: &mut World, entities: Vec<u64>) -> Result<Self, StepFailure> {
        let mut command = Self {
            entities,
            snapshot: None,
        };
        command.prepare_apply(world)?;
        Ok(command)
    }
}

impl EditorCommand for DespawnEntities {
    fn changes_nothing(&self) -> bool {
        // An apply that was refused leaves no snapshot.
        !self.entities.is_empty() && self.snapshot.is_none()
    }

    fn prepare_apply(&mut self, world: &mut World) -> Result<(), StepFailure> {
        if self.snapshot.is_none() {
            let file = try_subtree_snapshot(world, &self.entities)
                .map_err(|err| StepFailure::new(format!("the delete could not be undone: {err}")))?;
            self.snapshot = Some(file);
        }
        Ok(())
    }

    fn try_apply(&mut self, world: &mut World) -> Result<(), StepFailure> {
        self.prepare_apply(world)?;
        guard::run_step(self, world, HistoryDirection::Redo)
    }

    fn touched(&self) -> Vec<CommandTouch> {
        self.entities
            .iter()
            .map(|id| CommandTouch::entity(*id, None))
            .collect()
    }

    fn apply(&mut self, world: &mut World) {
        if let Err(err) = self.prepare_apply(world) {
            tracing::warn!(target: "regia_editor", "{}", err.reason);
            return;
        }
        // A redo after an undo finds the restored entities under their new ids.
        let roots: Vec<Entity> = self
            .entities
            .iter()
            .filter_map(|bits| resolve_entity(world, *bits))
            .collect();
        bury_and_despawn(world, &roots, "despawn");
    }

    fn revert(&mut self, world: &mut World) {
        let Some(file) = &self.snapshot else { return };
        // Level membership, `Persistent` and sibling order come back from the burial record:
        // without them a restored entity would be dropped by the next level save.
        spawn_and_exhume(world, file, None, "revert despawn");
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        format!("Delete {} entities", self.entities.len())
    }
}

/// Moves an entity under a new parent (or detaches it). Plain reparent: the local `Transform` is
/// kept, so the world pose moves with the new parent. Callers wanting pose preservation adjust
/// the transform before constructing the command.
pub struct Reparent {
    /// The moved entity (bits).
    pub entity: u64,
    /// Parent before the move (`None` = root).
    pub old_parent: Option<u64>,
    /// Parent after the move (`None` = root).
    pub new_parent: Option<u64>,
    /// The Outliner folder (`EditorFolder`, ADR-7757) the last apply took off the entity: a move
    /// that gives it a parent or takes one away drops it (restored by revert).
    pub cleared_folder: Option<regia_scene::components::EditorFolder>,
}

impl Reparent {
    /// Captures the current parent.
    #[must_use]
    pub fn capture(world: &World, entity: Entity, new_parent: Option<Entity>) -> Self {
        Self {
            entity: entity.to_bits(),
            old_parent: world.get::<ChildOf>(entity).map(|c| c.parent().to_bits()),
            new_parent: new_parent.map(Entity::to_bits),
            cleared_folder: None,
        }
    }

    fn set_parent(&self, world: &mut World, parent: Option<u64>) {
        let Some(entity) = resolve_entity(world, self.entity) else {
            tracing::warn!(target: "regia_editor", "reparent: entity gone");
            return;
        };
        match parent {
            Some(bits) => {
                let Some(parent) = resolve_entity(world, bits) else {
                    tracing::warn!(target: "regia_editor", "reparent: parent gone");
                    return;
                };
                world.entity_mut(entity).insert(ChildOf(parent));
            }
            None => {
                world.entity_mut(entity).remove::<ChildOf>();
            }
        }
    }
}

impl EditorCommand for Reparent {
    fn changes_nothing(&self) -> bool {
        self.old_parent == self.new_parent && self.cleared_folder.is_none()
    }

    fn touched(&self) -> Vec<CommandTouch> {
        vec![CommandTouch::entity(self.entity, Some("ChildOf".into()))]
    }

    fn apply(&mut self, world: &mut World) {
        let had_parent =
            resolve_entity(world, self.entity).is_some_and(|e| world.get::<ChildOf>(e).is_some());
        self.set_parent(world, self.new_parent);
        self.cleared_folder = resolve_entity(world, self.entity).and_then(|entity| {
            crate::hierarchy_ops::take_stale_folder(world, entity, had_parent, self.new_parent.is_some())
        });
    }

    fn revert(&mut self, world: &mut World) {
        self.set_parent(world, self.old_parent);
        if let Some(folder) = self.cleared_folder.take()
            && let Some(entity) = resolve_entity(world, self.entity)
        {
            world.entity_mut(entity).insert(folder);
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        "Reparent".to_string()
    }
}

/// An add can displace opaque values as well as a live component. Keep both in the
/// command's previous value so they survive a despawn and undo of the target entity.
#[derive(Reflect)]
#[reflect(from_reflect = false)]
struct DisplacedComponents {
    #[reflect(ignore)]
    live: Option<Box<dyn PartialReflect>>,
    raw: BTreeMap<String, String>,
}

/// Adds a reflected component to an entity; reverts by removing it (or restoring the previous
/// value when the component already existed).
pub struct AddComponent {
    /// Target entity (bits).
    pub entity: u64,
    /// Component type name.
    pub component: String,
    /// The value to insert.
    pub value: Box<dyn PartialReflect>,
    /// Previous state, including any raw component entries displaced by this add.
    pub previous: Option<Box<dyn PartialReflect>>,
}

impl AddComponent {
    /// Captures the previous value (if the entity already has the component).
    ///
    /// # Errors
    /// When the component type is not registered ([`CommandError`]).
    pub fn capture(
        world: &World,
        entity: Entity,
        component: &str,
        value: Box<dyn PartialReflect>,
    ) -> Result<Self, CommandError> {
        let previous = read_field(world, entity, component, "").ok();
        Ok(Self {
            entity: entity.to_bits(),
            component: component.to_string(),
            value,
            previous,
        })
    }

    fn displaced(&self) -> Option<&DisplacedComponents> {
        self.previous.as_deref()?.try_downcast_ref()
    }

    pub(crate) fn previous_live(&self) -> Option<&dyn PartialReflect> {
        match self.displaced() {
            Some(previous) => previous.live.as_deref(),
            None => self.previous.as_deref(),
        }
    }

    /// Also used after a native add, where the live insertion precedes the undo entry.
    pub(crate) fn take_preserved(&mut self, world: &mut World, entity: Entity) {
        use regia_scene::spawn::UnregisteredComponents;

        let registry = world.resource::<AppTypeRegistry>().clone();
        let Some(mut kept) = world.get_mut::<UnregisteredComponents>(entity) else {
            return;
        };
        let registry = registry.read();
        let lookup =
            |path: &str| regia_core::brand::lookup_type_path(path, |p| registry.get_with_type_path(p));
        let Some(added) = registry
            .get_with_short_type_path(&self.component)
            .or_else(|| lookup(&self.component))
        else {
            return;
        };
        let mut raw = BTreeMap::new();
        kept.0.retain(|key, text| {
            if lookup(key).is_some_and(|ty| ty.type_info().type_path() == added.type_info().type_path()) {
                raw.insert(key.clone(), text.clone());
                false
            } else {
                true
            }
        });
        if !raw.is_empty() && self.displaced().is_none() {
            self.previous = Some(Box::new(DisplacedComponents {
                live: self.previous.take(),
                raw,
            }));
        }
    }
}

impl EditorCommand for AddComponent {
    fn changes_nothing(&self) -> bool {
        self.displaced().is_none()
            && self
                .previous_live()
                .is_some_and(|old| old.reflect_partial_eq(self.value.as_ref()) == Some(true))
    }

    fn touched(&self) -> Vec<CommandTouch> {
        vec![CommandTouch::entity(self.entity, Some(self.component.clone()))]
    }

    fn apply(&mut self, world: &mut World) {
        let Some(entity) = resolve_entity(world, self.entity) else {
            return;
        };
        let registry = world.resource::<AppTypeRegistry>().clone();
        let registry = registry.read();
        let Ok(data) = component_data(&registry, &self.component) else {
            tracing::warn!(target: "regia_editor", "add: no component {}", self.component);
            return;
        };
        {
            let Ok(mut entity_mut) = world.get_entity_mut(entity) else {
                return;
            };
            data.insert(&mut entity_mut, self.value.as_ref(), &registry);
        }
        drop(registry);
        self.take_preserved(world, entity);
    }

    fn revert(&mut self, world: &mut World) {
        let Some(entity) = resolve_entity(world, self.entity) else {
            return;
        };
        let registry = world.resource::<AppTypeRegistry>().clone();
        let registry = registry.read();
        let Ok(data) = component_data(&registry, &self.component) else {
            return;
        };
        let Ok(mut entity_mut) = world.get_entity_mut(entity) else {
            return;
        };
        match self.previous_live() {
            Some(old) => data.insert(&mut entity_mut, old, &registry),
            None => data.remove(&mut entity_mut),
        }
        if let Some(previous) = self.displaced() {
            use regia_scene::spawn::UnregisteredComponents;
            if let Some(mut kept) = entity_mut.get_mut::<UnregisteredComponents>() {
                kept.0.extend(previous.raw.clone());
            } else {
                entity_mut.insert(UnregisteredComponents(previous.raw.clone()));
            }
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        format!("Add {}", self.component)
    }
}

/// Removes a reflected component; reverts by re-inserting the captured value.
pub struct RemoveComponent {
    /// Target entity (bits).
    pub entity: u64,
    /// Component type name.
    pub component: String,
    /// The removed value (captured at construction).
    pub old: Option<Box<dyn PartialReflect>>,
}

impl RemoveComponent {
    /// Captures the component's current value, so the removal can be undone. Unlike a plain
    /// `reflect_clone`, this also captures components holding fixed-size arrays (`[f32; 3]`)
    /// that bevy_reflect can only clone dynamically.
    ///
    /// # Errors
    /// When the entity or component does not resolve, or the entity lacks the component
    /// ([`CommandError`]).
    pub fn capture(world: &World, entity: Entity, component: &str) -> Result<Self, CommandError> {
        let old = read_field(world, entity, component, "")?;
        Ok(Self {
            entity: entity.to_bits(),
            component: component.to_string(),
            old: Some(old),
        })
    }
}

impl EditorCommand for RemoveComponent {
    fn touched(&self) -> Vec<CommandTouch> {
        vec![CommandTouch::entity(self.entity, Some(self.component.clone()))]
    }

    fn apply(&mut self, world: &mut World) {
        let Some(entity) = resolve_entity(world, self.entity) else {
            return;
        };
        let registry = world.resource::<AppTypeRegistry>().clone();
        let registry = registry.read();
        let Ok(data) = component_data(&registry, &self.component) else {
            return;
        };
        if let Ok(mut entity_mut) = world.get_entity_mut(entity) {
            data.remove(&mut entity_mut);
        }
    }

    fn revert(&mut self, world: &mut World) {
        let (Some(entity), Some(old)) = (resolve_entity(world, self.entity), &self.old) else {
            return;
        };
        let registry = world.resource::<AppTypeRegistry>().clone();
        let registry = registry.read();
        let Ok(data) = component_data(&registry, &self.component) else {
            return;
        };
        if let Ok(mut entity_mut) = world.get_entity_mut(entity) {
            data.insert(&mut entity_mut, old.as_ref(), &registry);
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        format!("Remove {}", self.component)
    }
}

/// Several commands as one undo entry (`specs/19` § 1 "transaction groups"): applied in order,
/// reverted in reverse order, never merged. One user action that takes several commands (create
/// a child = spawn + reparent) is one Ctrl+Z.
pub struct CommandGroup {
    /// What the group does, for the UI ("Create child").
    pub label: String,
    /// The commands, in apply order.
    pub commands: Vec<Box<dyn EditorCommand>>,
}

impl CommandGroup {
    /// An empty group with a label.
    #[must_use]
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            commands: Vec::new(),
        }
    }

    /// Appends a command that is already applied (the group's first `apply` on the stack is a
    /// redo).
    pub fn push(&mut self, command: Box<dyn EditorCommand>) {
        self.commands.push(command);
    }
}

impl EditorCommand for CommandGroup {
    fn changes_nothing(&self) -> bool {
        self.commands.iter().all(|command| command.changes_nothing())
    }

    fn changes_level_state(&self) -> bool {
        self.commands.iter().any(|command| command.changes_level_state())
    }

    fn touched(&self) -> Vec<CommandTouch> {
        let mut seen = HashSet::new();
        let mut touched = Vec::new();
        for detail in self.commands.iter().flat_map(|command| command.touched()) {
            if seen.insert(detail.clone()) {
                touched.push(detail);
            }
        }
        touched
    }

    fn try_apply(&mut self, world: &mut World) -> Result<(), StepFailure> {
        guard::run_group(&mut self.commands, world, HistoryDirection::Redo)
    }

    fn try_revert(&mut self, world: &mut World) -> Result<(), StepFailure> {
        guard::run_group(&mut self.commands, world, HistoryDirection::Undo)
    }

    fn scopes(&self) -> Vec<HistoryScope> {
        scope::of_all(&self.commands)
    }

    fn prepare_apply(&mut self, world: &mut World) -> Result<(), StepFailure> {
        for (index, command) in self.commands.iter_mut().enumerate() {
            if let Err(failure) = command.prepare_apply(world) {
                // The commands prepared before this one are put back, newest first, so that the
                // step changes nothing.
                for prepared in self.commands[..index].iter_mut().rev() {
                    prepared.unprepare();
                }
                return Err(failure);
            }
        }
        Ok(())
    }

    fn prepare_revert(&mut self, world: &mut World) -> Result<(), StepFailure> {
        for index in (0..self.commands.len()).rev() {
            if let Err(failure) = self.commands[index].prepare_revert(world) {
                for prepared in self.commands[index + 1..].iter_mut() {
                    prepared.unprepare();
                }
                return Err(failure);
            }
        }
        Ok(())
    }

    fn unprepare(&mut self) {
        for prepared in self.commands.iter_mut().rev() {
            prepared.unprepare();
        }
    }

    fn apply(&mut self, world: &mut World) {
        for command in &mut self.commands {
            command.apply(world);
        }
    }

    fn revert(&mut self, world: &mut World) {
        for command in self.commands.iter_mut().rev() {
            command.revert(world);
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        self.label.clone()
    }
}

/// Replaces the override list of one [`PrefabInstance`].
///
/// A multi-edit appends this after the property writes in a [`CommandGroup`], so one undo restores
/// the markers and the values (revert runs last-to-first). Applying writes `new`; reverting writes
/// `old`. It never merges.
pub struct SetPrefabOverrides {
    /// Instance root (bits).
    pub entity: u64,
    /// Overrides before the edit.
    pub old: Vec<OverrideEntry>,
    /// Overrides after the edit.
    pub new: Vec<OverrideEntry>,
}

impl SetPrefabOverrides {
    fn write(world: &mut World, bits: u64, overrides: &[OverrideEntry]) {
        let Some(entity) = resolve_entity(world, bits) else {
            tracing::warn!(target: "regia_editor", "prefab overrides: entity {bits} is gone");
            return;
        };
        let Some(mut instance) = world.get_mut::<PrefabInstance>(entity) else {
            tracing::warn!(target: "regia_editor", "prefab overrides: entity {bits} has no PrefabInstance");
            return;
        };
        instance.overrides = overrides.to_vec();
    }
}

impl EditorCommand for SetPrefabOverrides {
    fn changes_nothing(&self) -> bool {
        self.old == self.new
    }

    fn touched(&self) -> Vec<CommandTouch> {
        vec![CommandTouch::entity(
            self.entity,
            Some("PrefabInstance.overrides".into()),
        )]
    }

    fn apply(&mut self, world: &mut World) {
        Self::write(world, self.entity, &self.new);
    }

    fn revert(&mut self, world: &mut World) {
        Self::write(world, self.entity, &self.old);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        "Prefab overrides".to_string()
    }
}

// IDs span all histories in this editor process, so replacing a stack cannot make an
// old audit row refer to an unrelated new entry.
static NEXT_UNDO_ENTRY_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// One undo entry and the id of the world state it leads to.
struct Entry {
    id: u64,
    command: Box<dyn EditorCommand>,
    /// The state after this entry (a fresh id whenever the entry changes by merging).
    state: u64,
    /// The open documents (levels and layer files, ADR-7792) this entry changed; empty when no
    /// document feed tagged it ([`UndoStack::tag_top`]).
    documents: Vec<u128>,
    /// Who created this entry.
    author: crate::history_author::HistoryAuthor,
    /// When this entry was recorded, UTC Unix milliseconds.
    utc_unix_ms: u64,
    /// What to do with it when the guarded request that pushed it ends well.
    fold: Fold,
}

/// The editor's undo/redo history (`specs/19` § 1): capped, coalescing, dirty-tracking.
///
/// Dirty tracking compares states, not depths: every entry carries the id of the world state it
/// leads to, a save remembers the current id, and the level is dirty exactly when the current
/// id differs. Undoing back to the saved state makes the level clean again; redoing past it,
/// merging into the saved entry, or editing after undoing below it makes it dirty.
#[derive(Resource)]
pub struct UndoStack {
    audit_entry: Option<u64>,
    pub(crate) activity: crate::activity_panel::CommandActivity,
    undo: Vec<Entry>,
    redo: Vec<Entry>,
    /// The last state id handed out.
    last_state: u64,
    /// The state with no entry left to undo (moves up when the cap drops the oldest entry).
    base_state: u64,
    /// The state at the last save; `None` when no reachable state is saved (restored autosave).
    saved_state: Option<u64>,
    /// The next push must not merge into the top entry (an undo, redo, save or [`seal`]
    /// happened since the top was pushed).
    ///
    /// [`seal`]: Self::seal
    sealed: bool,
    /// Per open document (ADR-7792): the document's state at its last save. A document missing
    /// here was never edited since it opened, and is saved at state 0.
    document_saved: HashMap<u128, u64>,
    /// Per document: its state with none of its entries left to undo (moves up when the cap drops
    /// the oldest entry that changed it).
    document_base: HashMap<u128, u64>,
    /// The newest state id the document feed has seen ([`take_new_entry`](Self::take_new_entry)).
    fed_state: u64,
    transaction: Option<Transaction>,
    /// An agent request is running (set by the editor's request hook, cleared at each dispatcher
    /// drain boundary): its pushes join an agent transaction.
    agent_request: bool,
    /// Author applied to new entries while an agent, tool, or host-driven operation is running.
    /// `None` attributes entries to the local user unless the command overrides `history_author`.
    active_author: Option<crate::history_author::HistoryAuthor>,
    /// Changes whenever the retained history can read differently (ADR-10865): see
    /// [`revision`](Self::revision).
    revision: u64,
    /// The guarded requests running now, outermost first ([`guarded`]).
    guards: Vec<guard::Guard>,
    /// See [`renumbered_state`](Self::renumbered_state).
    renumbered_state: u64,
    /// What the edits touched since the event bus last read it.
    changes: changes::ChangeJournal,
    /// The extension whose code runs now ([`crate::extension::origin::with_extension`]).
    active_extension: Option<std::sync::Arc<str>>,
}

/// Hands out [`UndoStack::revision`] values, unique across every stack in the process, so a new
/// stack never repeats an old stack's revision.
static NEXT_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Audit mark and coalescing seal saved around a preview that opens a transaction and aborts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UndoScratch {
    audit_entry: Option<u64>,
    sealed: bool,
}

impl Default for UndoStack {
    fn default() -> Self {
        Self {
            audit_entry: None,
            activity: Default::default(),
            undo: Vec::new(),
            redo: Vec::new(),
            last_state: 0,
            base_state: 0,
            saved_state: Some(0),
            sealed: false,
            document_saved: HashMap::new(),
            document_base: HashMap::new(),
            fed_state: 0,
            transaction: None,
            agent_request: false,
            active_author: None,
            revision: 0,
            guards: Vec::new(),
            renumbered_state: 0,
            changes: Default::default(),
            active_extension: None,
        }
    }
}

impl UndoStack {
    /// An empty stack.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the retained history changed ([`revision`](Self::revision)).
    fn touch_history(&mut self) {
        self.revision = NEXT_REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// An id of the retained history as [`history`](Self::history) reads it: it changes on every
    /// push, merge, undo, redo, committed transaction, [`take_top`](Self::take_top) and
    /// [`join_top`](Self::join_top), including a file-only merge or a push at [`UNDO_CAP`] that
    /// keep [`state_id`](Self::state_id) and both depths (ADR-10865). Values are unique across
    /// stacks; an untouched stack reads 0. The Undo History panel rebuilds its rows only when it
    /// changes.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Sets the extension whose edits follow (`None`: not an extension's) and returns the one set
    /// before.
    pub(crate) fn swap_active_extension(
        &mut self,
        extension: Option<std::sync::Arc<str>>,
    ) -> Option<std::sync::Arc<str>> {
        std::mem::replace(&mut self.active_extension, extension)
    }

    /// The extension whose code runs now.
    pub(crate) fn active_extension(&self) -> Option<&std::sync::Arc<str>> {
        self.active_extension.as_ref()
    }

    /// Whether edits were made since [`take_changes`](Self::take_changes). An open transaction's
    /// edits count when it commits.
    pub(crate) fn has_changes(&self) -> bool {
        !self.changes.is_empty()
    }

    /// Takes what the edits touched since the last call, one note per origin.
    pub(crate) fn take_changes(&mut self) -> Vec<changes::ChangeNote> {
        self.changes.take()
    }

    fn fresh_state(&mut self) -> u64 {
        self.last_state += 1;
        self.last_state
    }

    /// Clear the per-request audit mark after pending panel edits have been flushed.
    pub(crate) fn clear_audit_entry(&mut self) {
        self.audit_entry = None;
    }

    /// Copies the audit mark and coalescing seal. Aborting a transaction clears the mark
    /// and seals even when the transaction committed nothing.
    pub(crate) fn preview_scratch(&self) -> UndoScratch {
        UndoScratch {
            audit_entry: self.audit_entry,
            sealed: self.sealed,
        }
    }

    /// Puts back a mark and seal saved by `preview_scratch`.
    pub(crate) fn restore_preview_scratch(&mut self, scratch: UndoScratch) {
        self.audit_entry = scratch.audit_entry;
        self.sealed = scratch.sealed;
    }

    /// Entry touched by this request, including a pending transaction's reserved entry.
    pub(crate) fn audit_entry_id(&self) -> Option<u64> {
        self.audit_entry
    }

    /// Id of the most recent applied undo entry, absent with no applied history.
    #[must_use]
    pub fn top_entry_id(&self) -> Option<u64> {
        self.undo.last().map(|entry| entry.id)
    }

    /// The command of undo entry `id`, on the undo side or the redo side.
    pub(crate) fn command(&self, id: u64) -> Option<&dyn EditorCommand> {
        self.undo
            .iter()
            .chain(self.redo.iter())
            .find(|entry| entry.id == id)
            .map(|entry| entry.command.as_ref())
    }

    /// How many applied entries sit after `id`.
    ///
    /// `None` when `id` is not on the undo side (it was undone, or it is unknown).
    /// Zero means `editor.undo_to` of this id undoes this entry only.
    pub(crate) fn later_applied(&self, id: u64) -> Option<u64> {
        let pos = self.undo.iter().position(|entry| entry.id == id)?;
        u64::try_from(self.undo.len() - pos - 1).ok()
    }

    /// The id of the current world state.
    fn current_state(&self) -> u64 {
        self.transaction.as_ref().map_or_else(
            || self.undo.last().map_or(self.base_state, |entry| entry.state),
            |transaction| transaction.state,
        )
    }

    /// Pushes an applied command; coalesces with the top entry when it merges, unless the stack
    /// is sealed. Pushing after an undo drops the redo branch (standard semantics). A command that
    /// [changes nothing](EditorCommand::changes_nothing) and does not merge is not recorded.
    ///
    /// While a transaction is open the command joins it, except in an agent transaction
    /// ([`transaction_begin_agent`](Self::transaction_begin_agent)) when no agent request runs:
    /// then it is its own entry below the transaction (a user's edit during an agent script is not
    /// reverted by its abort nor folded into its commit).
    pub fn push(&mut self, command: Box<dyn EditorCommand>) {
        if let Some(transaction) = &self.transaction {
            if !transaction.agent || self.agent_request {
                // A command that changes nothing joins the group (a caller may take it back with
                // `take_top`) but leaves the state, the notes and the audit mark as they are.
                let read = guard::bookkeeping(|| {
                    let changes = !command.changes_nothing();
                    if changes {
                        self.changes
                            .note(command.as_ref(), self.active_extension.as_ref(), true);
                    }
                    (changes, command.changes_level_state())
                });
                let (changes, level) = *read.as_ref().unwrap_or(&(true, true));
                let state = if changes && level {
                    self.fresh_state()
                } else {
                    self.current_state()
                };
                if let Some(transaction) = &mut self.transaction {
                    transaction.state = state;
                    transaction.group.push(command);
                    if changes {
                        self.audit_entry = Some(transaction.id);
                    }
                }
                raise(read.err());
                return;
            }
            let before = self.undo.last().map_or(self.base_state, |entry| entry.state);
            self.push_entry(command);
            let level = self.undo.last().map_or(self.base_state, |entry| entry.state) != before;
            // The transaction's pending state stays the newest: it holds this edit and the
            // agent's commands.
            if level {
                let state = self.fresh_state();
                if let Some(transaction) = &mut self.transaction {
                    transaction.state = state;
                }
            }
            return;
        }
        self.push_entry(command);
    }

    /// Whether an agent request is running (its pushes join an agent transaction). The editor's
    /// request hook sets it before each agent request and clears it at each drain boundary.
    pub fn set_agent_request(&mut self, running: bool) {
        self.agent_request = running;
    }

    /// Whether [`set_agent_request`](Self::set_agent_request) last said an agent request runs.
    #[must_use]
    pub fn agent_request(&self) -> bool {
        self.agent_request
    }

    /// Sets the author stamped on subsequent entries pushed onto this stack. Pass `None` to
    /// attribute entries to the local editor user.
    pub fn set_active_author(&mut self, author: Option<crate::history_author::HistoryAuthor>) {
        self.active_author = author;
    }

    /// The currently active author override, if any.
    #[must_use]
    pub fn active_author(&self) -> Option<&crate::history_author::HistoryAuthor> {
        self.active_author.as_ref()
    }

    /// Author recorded on a retained undo or redo entry, if still present.
    #[must_use]
    pub fn entry_author(&self, entry_id: u64) -> Option<&crate::history_author::HistoryAuthor> {
        self.undo
            .iter()
            .chain(self.redo.iter())
            .find(|entry| entry.id == entry_id)
            .map(|entry| &entry.author)
    }

    /// Pushes `command` as an entry of the undo list (no transaction involved). A command that
    /// merges with the top entry changes that entry, even back to what it started from; any other
    /// command that changes nothing leaves the stack as it is, its redo branch and seal included.
    ///
    /// The command is already applied, so a panic while the history reads it must not lose it: the
    /// entry is pushed first and the panic goes on after that, for a [`guarded`] request to revert.
    fn push_entry(&mut self, command: Box<dyn EditorCommand>) {
        let mut failure = None;
        let (author, level, nothing) = guard::bookkeeping(|| {
            (
                command.history_author(),
                command.changes_level_state(),
                command.changes_nothing(),
            )
        })
        .unwrap_or_else(|panic| {
            failure.get_or_insert(panic);
            (None, true, false)
        });
        let author = author
            .or_else(|| self.active_author.clone())
            .unwrap_or_else(crate::history_author::HistoryAuthor::user);
        let now = crate::history_author::now_unix_ms();
        let mut fold = Fold::None;
        let mut merged = None;
        if !self.sealed
            && let Some(id) = self.top_entry_id()
        {
            let held = self.before_guard(id);
            if let Some(top) = self.undo.last_mut().filter(|top| top.author == author) {
                if held {
                    // Whether it merges is known when the request ends ([`Self::keep`]).
                    fold = Fold::Merge;
                } else if guard::bookkeeping(|| top.command.merge(command.as_ref())).unwrap_or_else(|panic| {
                    failure.get_or_insert(panic);
                    false
                }) {
                    top.utc_unix_ms = now;
                    merged = Some(id);
                }
            }
        }
        if merged.is_none() && fold == Fold::None && nothing {
            raise(failure);
            return;
        }
        self.sealed = false;
        let noted = guard::bookkeeping(|| {
            self.activity.record(command.as_ref(), "edit");
            self.changes
                .note(command.as_ref(), self.active_extension.as_ref(), false);
        });
        if let Err(panic) = noted {
            failure.get_or_insert(panic);
        }
        self.drop_redo();
        self.touch_history();
        // A command that leaves the level state untouched (a file-only undo entry) reuses the
        // current state id, so pushing, merging, undoing or redoing it never changes `is_dirty`.
        if let Some(id) = merged {
            if level {
                let state = self.fresh_state();
                if let Some(top) = self.undo.last_mut() {
                    top.state = state;
                }
            }
            self.audit_entry = Some(id);
            self.activity.stamp_undo(id);
            raise(failure);
            return;
        }
        let state = if level {
            self.fresh_state()
        } else {
            self.current_state()
        };
        let id = NEXT_UNDO_ENTRY_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.undo.push(Entry {
            id,
            command,
            state,
            documents: Vec::new(),
            author,
            utc_unix_ms: now,
            fold,
        });
        self.audit_entry = Some(id);
        self.activity.stamp_undo(id);
        self.trim();
        raise(failure);
    }

    /// Drops the oldest entries past [`UNDO_CAP`]. A guarded request trims when it ends, so its
    /// rollback never misses an entry it would have pushed out.
    fn trim(&mut self) {
        if !self.guards.is_empty() {
            return;
        }
        let excess = self.undo.len().saturating_sub(UNDO_CAP);
        for dropped in self.undo.drain(..excess) {
            self.base_state = dropped.state;
            for document in dropped.documents {
                self.document_base.insert(document, dropped.state);
            }
        }
    }

    /// Ends coalescing: the next [`push`](Self::push) becomes its own entry even when it would
    /// merge into the top one. Call when a continuous edit ends (pointer released after a gizmo
    /// drag or slider scrub) and after discrete edits that must stay single steps.
    pub fn seal(&mut self) {
        self.sealed = true;
    }

    /// The open transaction's label, if any.
    #[must_use]
    pub fn transaction_label(&self) -> Option<&str> {
        self.transaction.as_ref().map(|t| t.group.label.as_str())
    }

    /// Begins collecting applied commands. An empty commit preserves the redo branch.
    ///
    /// # Errors
    /// [`HistoryError::Nested`] if already collecting commands.
    pub fn transaction_begin(&mut self, label: impl Into<String>) -> Result<(), HistoryError> {
        if self.transaction.is_some() {
            return Err(HistoryError::Nested);
        }
        self.seal();
        let author = self
            .active_author
            .clone()
            .unwrap_or_else(crate::history_author::HistoryAuthor::user);
        self.transaction = Some(Transaction {
            id: NEXT_UNDO_ENTRY_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            group: CommandGroup::new(label),
            state: self.current_state(),
            agent: false,
            author,
            utc_unix_ms: crate::history_author::now_unix_ms(),
        });
        Ok(())
    }

    /// Begins an agent's transaction (`editor.transaction_begin`): like
    /// [`transaction_begin`](Self::transaction_begin), but only commands pushed while an agent
    /// request runs join it; the user's own edits in between stay separate entries.
    ///
    /// # Errors
    /// [`HistoryError::Nested`] if already collecting commands.
    pub fn transaction_begin_agent(&mut self, label: impl Into<String>) -> Result<(), HistoryError> {
        self.transaction_begin(label)?;
        if let Some(transaction) = &mut self.transaction {
            transaction.agent = true;
        }
        Ok(())
    }

    /// Commits the collected commands as one entry; returns whether it contained any edits. A
    /// group of commands that all change nothing is dropped like an empty one.
    ///
    /// # Errors
    /// [`HistoryError::Missing`] without a transaction.
    pub fn transaction_commit(&mut self) -> Result<bool, HistoryError> {
        let transaction = self.transaction.take().ok_or(HistoryError::Missing)?;
        let nothing = guard::bookkeeping(|| transaction.group.changes_nothing()).unwrap_or(false);
        if nothing {
            self.changes.discard_open();
            return Ok(false);
        }
        self.changes.commit_open();
        // Keep the pending state id: a save during the transaction must remain the baseline.
        self.drop_redo();
        self.touch_history();
        let id = transaction.id;
        self.undo.push(Entry {
            id,
            command: Box::new(transaction.group),
            state: transaction.state,
            documents: Vec::new(),
            author: transaction.author,
            utc_unix_ms: transaction.utc_unix_ms,
            fold: Fold::None,
        });
        self.audit_entry = Some(id);
        self.trim();
        self.seal();
        Ok(true)
    }

    /// Reverts collected commands in reverse order and keeps the previous redo branch.
    ///
    /// # Errors
    /// [`HistoryError::Missing`] without a transaction.
    pub fn transaction_abort(&mut self, world: &mut World) -> Result<(), HistoryError> {
        let mut transaction = self.transaction.take().ok_or(HistoryError::Missing)?;
        self.changes.discard_open();
        transaction.group.revert(world);
        self.audit_entry = None;
        self.seal();
        Ok(())
    }

    /// Runs extension edits against the world, grouping commands they push into one entry.
    /// A panic commits the applied commands before resuming unwinding, so they remain undoable.
    /// The closure must use command-based editing APIs; raw world writes cannot be captured.
    ///
    /// # Errors
    /// [`HistoryError::Nested`] if an agent or extension already has a transaction open.
    pub fn transaction<R>(
        world: &mut World,
        label: impl Into<String>,
        edit: impl FnOnce(&mut World) -> R,
    ) -> Result<R, HistoryError> {
        world
            .get_resource_or_insert_with::<Self>(Self::new)
            .transaction_begin(label)?;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| edit(world)));
        let commit = world
            .get_resource_or_insert_with::<Self>(Self::new)
            .transaction_commit();
        match result {
            Ok(value) => {
                commit?;
                Ok(value)
            }
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    /// Chronological entries, including the redo branch. No command is applied by this read.
    #[must_use]
    pub fn history(&self) -> Vec<HistoryEntry> {
        self.undo
            .iter()
            .chain(self.redo.iter().rev())
            .enumerate()
            .map(|(index, entry)| {
                let touched = entry.command.touched();
                let mut documents: Vec<String> = touched.iter().map(|touch| touch.document.clone()).collect();
                if entry.command.changes_level_state() {
                    documents.push("level".into());
                }
                documents.sort();
                documents.dedup();
                HistoryEntry {
                    entry: entry.id,
                    index: index + 1,
                    description: entry.command.description(),
                    applied: index < self.undo.len(),
                    documents,
                    touched,
                    author: entry.author.clone(),
                    utc_unix_ms: entry.utc_unix_ms,
                    collab: entry.command.collab_origin(),
                }
            })
            .collect()
    }

    /// Moves to a retained history boundary, invoking every intervening apply/revert once.
    ///
    /// A step that cannot run stops the jump at the boundary before its entry
    /// ([`HistoryError::StepFailed`]); the steps before it stay done.
    ///
    /// # Errors
    ///
    /// [`HistoryError::Active`] during a transaction; [`HistoryError::Index`] out of range;
    /// [`HistoryError::StepFailed`] when an entry's step could not run.
    pub fn jump(&mut self, world: &mut World, index: usize) -> Result<(), HistoryError> {
        if self.transaction.is_some() {
            return Err(HistoryError::Active);
        }
        if index > self.undo.len() + self.redo.len() {
            return Err(HistoryError::Index);
        }
        while self.undo.len() > index {
            self.try_undo(world).map_err(|_| HistoryError::StepFailed)?;
        }
        while self.undo.len() < index {
            self.try_redo(world).map_err(|_| HistoryError::StepFailed)?;
        }
        Ok(())
    }

    /// Removes the top undo entry and returns its command, still applied, so a caller can fold it
    /// into a larger entry (an Alt+drag duplicate becomes part of the move, ADR-7204). The redo
    /// branch is untouched; the stack is sealed.
    pub fn take_top(&mut self) -> Option<Box<dyn EditorCommand>> {
        self.sealed = true;
        if let Some(transaction) = &mut self.transaction {
            return transaction.group.commands.pop();
        }
        self.touch_history();
        self.undo.pop().map(|entry| entry.command)
    }

    /// The id of the current world state: a fresh, larger id after every new edit or merge, an
    /// older one after an undo (the sequencer's auto key watches it, ADR-9710).
    #[must_use]
    pub fn state_id(&self) -> u64 {
        self.current_state()
    }

    /// `true` when the next [`push`](Self::push) starts a new entry (a continuous edit ended).
    #[must_use]
    pub fn is_sealed(&self) -> bool {
        self.sealed
    }

    /// The command of the top undo entry.
    #[must_use]
    pub fn top(&self) -> Option<&dyn EditorCommand> {
        if let Some(transaction) = &self.transaction {
            return transaction.group.commands.last().map(|command| command.as_ref());
        }
        self.undo.last().map(|entry| entry.command.as_ref())
    }

    /// Joins an already applied `command` into the top entry, so one undo reverts both (a
    /// [`CommandGroup`] named after the top entry; with no top entry it is pushed alone). The
    /// stack stays sealed: the next push is its own entry. Used by the sequencer's auto key to make
    /// a scene edit and its key one step (ADR-9710).
    pub fn join_top(&mut self, command: Box<dyn EditorCommand>) {
        if self.transaction.is_some() {
            self.push(command);
            return;
        }
        if self.top_entry_id().is_some_and(|id| self.before_guard(id)) {
            // The entry below is from before the running request: joined when that ends well.
            self.sealed = true;
            self.push_entry(command);
            if let Some(top) = self.undo.last_mut() {
                top.fold = Fold::Join;
            }
            self.sealed = true;
            return;
        }
        let Some(top) = self.undo.pop() else {
            self.push(command);
            self.sealed = true;
            return;
        };
        self.activity.record(command.as_ref(), "edit");
        self.changes
            .note(command.as_ref(), self.active_extension.as_ref(), false);
        self.drop_redo();
        self.touch_history();
        let changes_level = command.changes_level_state();
        let mut group = CommandGroup::new(top.command.description());
        group.push(top.command);
        group.push(command);
        let state = if changes_level {
            self.fresh_state()
        } else {
            top.state
        };
        let id = top.id;
        self.audit_entry = Some(id);
        self.undo.push(Entry {
            id,
            command: Box::new(group),
            state,
            documents: top.documents,
            author: top.author,
            utc_unix_ms: top.utc_unix_ms,
            fold: top.fold,
        });
        self.activity.stamp_undo(id);
        self.sealed = true;
    }

    /// Undoes the top entry; `false` when there is nothing to undo or the entry's step could not
    /// run (the reason is logged; see [`try_undo`](Self::try_undo)).
    pub fn undo(&mut self, world: &mut World) -> bool {
        self.try_undo(world).unwrap_or(false)
    }

    /// Redoes the last undone entry; `false` when there is nothing to redo or the entry's step
    /// could not run (see [`try_redo`](Self::try_redo)).
    pub fn redo(&mut self, world: &mut World) -> bool {
        self.try_redo(world).unwrap_or(false)
    }

    /// Undoes the top entry in two phases: every command of the entry runs its preparation
    /// ([`EditorCommand::prepare_revert`]) before the first one is reverted. `Ok(false)` when
    /// there is nothing to undo or a transaction is open. `Err` when the step could not run or
    /// panicked: nothing changed and the entry stays on the undo side.
    ///
    /// # Errors
    ///
    /// [`StepFailure`] from the entry's preparation, or its caught panic.
    pub fn try_undo(&mut self, world: &mut World) -> Result<bool, StepFailure> {
        if self.transaction.is_some() {
            return Ok(false);
        }
        let Some(at) = self.undo.len().checked_sub(1) else {
            return Ok(false);
        };
        self.step_entry(world, HistoryDirection::Undo, at)?;
        Ok(true)
    }

    /// Redoes the last undone entry in two phases; see [`try_undo`](Self::try_undo).
    ///
    /// # Errors
    ///
    /// [`StepFailure`] from the entry's preparation, or its caught panic.
    pub fn try_redo(&mut self, world: &mut World) -> Result<bool, StepFailure> {
        if self.transaction.is_some() {
            return Ok(false);
        }
        let Some(at) = self.redo.len().checked_sub(1) else {
            return Ok(false);
        };
        self.step_entry(world, HistoryDirection::Redo, at)?;
        Ok(true)
    }

    /// Number of entries that can be undone.
    #[must_use]
    pub fn undo_depth(&self) -> usize {
        self.undo.len()
    }

    /// Number of entries that can be redone.
    #[must_use]
    pub fn redo_depth(&self) -> usize {
        self.redo.len()
    }

    /// Description of the next undone action (for the Edit menu).
    #[must_use]
    pub fn next_undo(&self) -> Option<String> {
        self.undo.last().map(|entry| entry.command.description())
    }

    /// Description of the next redone action (for the Edit menu).
    #[must_use]
    pub fn next_redo(&self) -> Option<String> {
        self.redo.last().map(|entry| entry.command.description())
    }

    /// Descriptions of every undoable entry, next to undo first.
    #[must_use]
    pub fn undo_descriptions(&self) -> Vec<String> {
        self.undo
            .iter()
            .rev()
            .map(|entry| entry.command.description())
            .collect()
    }

    /// Descriptions of every redoable entry, next to redo first.
    #[must_use]
    pub fn redo_descriptions(&self) -> Vec<String> {
        self.redo
            .iter()
            .rev()
            .map(|entry| entry.command.description())
            .collect()
    }

    /// Whether the world differs from the state at the last [`mark_saved`](Self::mark_saved).
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.saved_state != Some(self.current_state())
    }

    /// Marks the current state as the saved baseline (and seals: an edit after a save is its
    /// own entry, so undo can return exactly to the saved state).
    pub fn mark_saved(&mut self) {
        self.saved_state = Some(self.current_state());
        self.sealed = true;
    }

    /// Tags the top undo entry with the open documents it changed (ADR-7792); the document feed
    /// (`crate::level_dirty::feed_documents`) calls it after a push. Tags accumulate (a merged
    /// gesture that later reaches another document keeps both). `false` without an entry.
    pub fn tag_top(&mut self, documents: &[u128]) -> bool {
        let Some(top) = self.undo.last_mut() else {
            return false;
        };
        for document in documents {
            if !top.documents.contains(document) {
                top.documents.push(*document);
            }
        }
        true
    }

    /// Whether the top undo entry is new since the last call (a push or a merge made it; an undo
    /// or a redo only moves between entries the feed already saw), and marks everything up to now
    /// seen. The document feed asks before it tags ([`tag_top`](Self::tag_top)).
    pub fn take_new_entry(&mut self) -> bool {
        let new = !self.undo.is_empty() && self.current_state() > self.fed_state;
        self.fed_state = self.last_state;
        new
    }

    /// The documents the top undo entry is tagged with.
    #[must_use]
    pub fn top_documents(&self) -> &[u128] {
        self.undo
            .last()
            .map(|entry| entry.documents.as_slice())
            .unwrap_or(&[])
    }

    /// Drops every undo and redo entry whose command `stale` matches and that leaves the level
    /// state untouched (a closed or discarded asset document's edits): undoing one would only
    /// restore a document that is gone, or bring back edits the user chose to drop. Such an entry
    /// carries the state id of the entry before it, so removing it keeps every remaining state id,
    /// the saved state and `is_dirty` as they were. An entry whose state id differs from its
    /// predecessor's stays. Nothing is dropped while a transaction is open. `stale` may be asked
    /// about the same entry more than once, so it must not depend on how often it is called.
    /// Returns how many entries went.
    pub fn prune(&mut self, mut stale: impl FnMut(&dyn EditorCommand) -> bool) -> usize {
        if self.transaction.is_some() {
            return 0;
        }
        // The shared panel history calls this at every request boundary (several times a frame):
        // when no entry can go, leave both lists as they are instead of rebuilding (allocating and
        // moving) them.
        if !self
            .undo
            .iter()
            .chain(&self.redo)
            .any(|entry| !entry.command.changes_level_state() && stale(entry.command.as_ref()))
        {
            return 0;
        }
        let mut removed_ids = Vec::new();
        // The undo list runs oldest first: entry i follows the state of entry i - 1 (the base
        // state for the first).
        let mut kept: Vec<Entry> = Vec::with_capacity(self.undo.len());
        for entry in std::mem::take(&mut self.undo) {
            let before = kept.last().map_or(self.base_state, |e| e.state);
            if entry.state == before && !entry.command.changes_level_state() && stale(entry.command.as_ref())
            {
                removed_ids.push(entry.id);
            } else {
                kept.push(entry);
            }
        }
        self.undo = kept;
        // The redo list runs newest-undone last: its last entry follows the current state, and
        // entry j follows entry j + 1.
        let current = self.current_state();
        let mut kept: Vec<Entry> = Vec::with_capacity(self.redo.len());
        for entry in std::mem::take(&mut self.redo).into_iter().rev() {
            let before = kept.last().map_or(current, |e| e.state);
            if entry.state == before && !entry.command.changes_level_state() && stale(entry.command.as_ref())
            {
                removed_ids.push(entry.id);
            } else {
                kept.push(entry);
            }
        }
        kept.reverse();
        self.redo = kept;
        if !removed_ids.is_empty() {
            if self.audit_entry.is_some_and(|id| removed_ids.contains(&id)) {
                self.audit_entry = None;
            }
            // The entry below a removed top is a different edit: the next push must not merge
            // into it.
            self.sealed = true;
            self.touch_history();
        }
        removed_ids.len()
    }

    /// The state of one open document: the state after the newest undoable entry that changed it.
    #[must_use]
    pub fn document_state(&self, document: u128) -> u64 {
        self.undo
            .iter()
            .rev()
            .find(|entry| entry.documents.contains(&document))
            .map_or_else(
                || self.document_base.get(&document).copied().unwrap_or(0),
                |entry| entry.state,
            )
    }

    /// Whether `document` differs from its last save: an undo back to the save makes it clean
    /// again, exactly like [`is_dirty`](Self::is_dirty) for the whole history.
    #[must_use]
    pub fn is_document_dirty(&self, document: u128) -> bool {
        self.document_saved.get(&document).copied().unwrap_or(0) != self.document_state(document)
    }

    /// Marks `document`'s current state as saved (and seals). The whole history's dirty flag is
    /// left alone: other documents may still have unsaved edits.
    pub fn mark_document_saved(&mut self, document: u128) {
        let state = self.document_state(document);
        self.document_saved.insert(document, state);
        self.sealed = true;
    }

    /// Forgets a closed document's save state (its entries stay; they find nothing to change).
    pub fn forget_document(&mut self, document: u128) {
        self.document_saved.remove(&document);
        self.document_base.remove(&document);
    }

    /// Marks the level unsaved without pushing a command.
    ///
    /// A restored autosave is the work the user had not saved; closing must still ask
    /// (`specs/19` § 7) instead of treating the world as clean and deleting the autosave. No
    /// undo or redo makes it clean again; only a save does.
    pub fn mark_dirty(&mut self) {
        self.saved_state = None;
    }

    /// Co-editing authorship of the top undo entry, if it came from a co-editing session.
    #[must_use]
    pub fn top_collab_origin(&self) -> Option<CollabOrigin> {
        self.undo.last().and_then(|e| e.command.collab_origin())
    }

    /// Co-editing authorship of the top redo entry, if it came from a co-editing session.
    #[must_use]
    pub fn top_redo_collab_origin(&self) -> Option<CollabOrigin> {
        self.redo.last().and_then(|e| e.command.collab_origin())
    }

    pub(crate) fn supersede_collab(&mut self, author: u64, affected: &[Guid]) {
        for entry in self.undo.iter_mut().chain(self.redo.iter_mut()) {
            if entry.command.collab_origin().is_some_and(|origin| {
                origin.author != author
                    && origin.undoable
                    && origin.affected.iter().any(|g| affected.contains(g))
            }) {
                entry.command.mark_non_undoable();
            }
        }
    }

    /// Marks any retained undo or redo entry matching `request_id` as no longer undoable
    /// (spec 127 § 7.5). Returns `true` if an entry was updated.
    pub fn mark_collab_non_undoable(&mut self, request_id: &str) -> bool {
        self.mark_collab_matching(request_id, None)
    }

    /// Marks the retained entry authored by `author` under `request_id`.
    ///
    /// Request ids are unique per author. A later commit that reuses the id does not clear the
    /// other author's entry. Returns `true` if an entry was updated.
    pub fn mark_collab_non_undoable_of(&mut self, author: u64, request_id: &str) -> bool {
        self.mark_collab_matching(request_id, Some(author))
    }

    fn mark_collab_matching(&mut self, request_id: &str, author: Option<u64>) -> bool {
        let mut changed = false;
        for entry in self.undo.iter_mut().chain(self.redo.iter_mut()) {
            let Some(origin) = entry.command.collab_origin() else {
                continue;
            };
            if origin.request_id.as_deref() != Some(request_id) || !origin.undoable {
                continue;
            }
            if author.is_some_and(|author| origin.author != author) {
                continue;
            }
            entry.command.mark_non_undoable();
            changed = true;
        }
        if changed {
            self.touch_history();
        }
        changed
    }

    /// Clears retained undo and redo entries after a co-editing snapshot resync (spec 127 § 6.6).
    pub fn clear_for_resync(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.sealed = true;
        self.touch_history();
    }
}

/// Undoes through the world's [`UndoStack`]. The stack is removed from the world for the call
/// (it edits the world while reverting) and reinserted after; standard Bevy resource dance.
/// Entities the undo removed leave the editor selection. Refused (`false`) while a pointer
/// button is held; see [`step_world`].
pub fn undo_world(world: &mut World) -> bool {
    matches!(
        step_world(world, HistoryDirection::Undo),
        HistoryOutcome::Stepped(_)
    )
}

/// Redoes through the world's [`UndoStack`]; see [`undo_world`].
///
/// A shared edit's redo is a new request (spec 127 § 7.5). While an edit session is open, a
/// co-editing entry on the redo stack is not applied locally: that would diverge from replicas.
/// Undoing the compensating commit publishes that request.
pub fn redo_world(world: &mut World) -> bool {
    matches!(
        step_world(world, HistoryDirection::Redo),
        HistoryOutcome::Stepped(_)
    )
}

/// [`undo_world`] for a panel shortcut: a step that ran also posts the success toast from
/// [`step_world_with_feedback`]. [`undo_world`] stays quiet.
pub fn undo_world_feedback(world: &mut World) -> bool {
    matches!(
        step_world_with_feedback(world, HistoryDirection::Undo),
        HistoryOutcome::Stepped(_)
    )
}

/// [`redo_world`] for a panel shortcut; see [`undo_world_feedback`].
pub fn redo_world_feedback(world: &mut World) -> bool {
    matches!(
        step_world_with_feedback(world, HistoryDirection::Redo),
        HistoryOutcome::Stepped(_)
    )
}

/// Whether a pointer button is held in the editor window this frame: a drag, a scrub or a press
/// is still in progress. The shell writes it at the start of every frame and again before the
/// edit shortcuts. A gesture pushes or merges its undo entry on every frame until the release
/// seals the stack, so a step in between would revert part of the gesture and let the rest
/// become a new entry; [`step_world`] refuses while it is set.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PointerGesture {
    /// A pointer button is down.
    pub held: bool,
}

/// Records whether a pointer button is held ([`PointerGesture`]).
pub fn set_pointer_held(world: &mut World, held: bool) {
    match world.get_resource_mut::<PointerGesture>() {
        Some(mut gesture) => {
            if gesture.held != held {
                gesture.held = held;
            }
        }
        None => world.insert_resource(PointerGesture { held }),
    }
}

/// Whether [`PointerGesture`] says a pointer button is held.
#[must_use]
pub fn pointer_held(world: &World) -> bool {
    world.get_resource::<PointerGesture>().is_some_and(|g| g.held)
}

/// Which way a history step goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryDirection {
    /// Revert the newest entry.
    Undo,
    /// Re-apply the newest undone entry.
    Redo,
}

impl HistoryDirection {
    /// `"undo"` or `"redo"` (log lines and agent results).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Undo => "undo",
            Self::Redo => "redo",
        }
    }

    /// `"Undo"` or `"Redo"`: the step's name at the start of an English status line.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Undo => "Undo",
            Self::Redo => "Redo",
        }
    }

    /// The step that takes this one back.
    #[must_use]
    pub fn opposite(self) -> Self {
        match self {
            Self::Undo => Self::Redo,
            Self::Redo => Self::Undo,
        }
    }

    /// What a command was doing when it failed, for the failure's reason.
    fn doing(self) -> &'static str {
        match self {
            Self::Undo => "undoing the command",
            Self::Redo => "applying the command",
        }
    }
}

/// What one [`step_world`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryOutcome {
    /// The entry with this description (the text the Edit menu shows) was undone or redone.
    Stepped(String),
    /// Nothing changed: that side of the stack is empty or a transaction is open.
    Nothing,
    /// Nothing changed: a pointer button is held ([`PointerGesture`]).
    PointerHeld,
    /// Nothing changed: the entry's step could not run (its command refused it, with this
    /// reason), and the entry stays where it was.
    Failed(String),
}

impl HistoryOutcome {
    /// The agent-protocol reason for a refused step: `"pointer_held"`, `"step_failed"`, else
    /// `None`.
    #[must_use]
    pub fn refusal(&self) -> Option<&'static str> {
        match self {
            Self::PointerHeld => Some("pointer_held"),
            Self::Failed(_) => Some("step_failed"),
            Self::Stepped(_) | Self::Nothing => None,
        }
    }

    /// Why a step was [`Failed`](Self::Failed), else `None`.
    #[must_use]
    pub fn failure(&self) -> Option<&str> {
        match self {
            Self::Failed(reason) => Some(reason),
            Self::Stepped(_) | Self::Nothing | Self::PointerHeld => None,
        }
    }
}

/// The source the history feedback posts to the notification center under.
pub const HISTORY_NOTICE_SOURCE: &str = "history";

/// Steps the world's [`UndoStack`] one entry in `direction`.
///
/// While a pointer button is held the step is refused, the stack is left as it is, and a short
/// notice asks for the release. A step that cannot run ([`HistoryOutcome::Failed`]) changes
/// nothing and leaves the stack as it is. A step that runs is logged with the entry's
/// description; the caller decides whether a person also sees a toast
/// ([`step_world_with_feedback`]).
pub fn step_world(world: &mut World, direction: HistoryDirection) -> HistoryOutcome {
    step_in(world, direction, None)
}

/// [`step_world`] in the history of the focused document editor ([`focused_history`]): what
/// Ctrl+Z, the Edit menu and the `edit.undo` command do. With nothing to step in that document
/// the scene is left alone.
pub fn step_focused(world: &mut World, direction: HistoryDirection) -> HistoryOutcome {
    let focus = focused_history(world);
    step_in(world, direction, focus.as_ref())
}

/// [`step_world`] within the history of one document: its newest entry steps, wherever it is in
/// the shared history.
pub(crate) fn step_in(
    world: &mut World,
    direction: HistoryDirection,
    focus: Option<&FocusedHistory>,
) -> HistoryOutcome {
    if pointer_held(world) {
        tracing::info!(
            target: "regia_editor",
            "{} refused: a pointer button is held",
            direction.name()
        );
        let text = match direction {
            HistoryDirection::Undo => tr!(
                "ed-command-undo-refused-pointer-held",
                "Release the mouse button to undo"
            ),
            HistoryDirection::Redo => tr!(
                "ed-command-redo-refused-pointer-held",
                "Release the mouse button to redo"
            ),
        };
        crate::notifications::post(
            world,
            crate::notifications::NotificationLevel::Info,
            HISTORY_NOTICE_SOURCE,
            &text,
        );
        return HistoryOutcome::PointerHeld;
    }
    if let Err(refused) = write_check(world) {
        tracing::info!(target: "regia_editor", "{} refused: {refused}", direction.name());
        return HistoryOutcome::Failed(refused.to_string());
    }
    crate::procgen::undo::drain(world);
    // A shared edit steps through its co-editing session, not on this replica alone.
    let origin = world.get_resource::<UndoStack>().and_then(|stack| {
        let at = stack.next_step(world, direction, focus).ok().flatten()?;
        let entry = match direction {
            HistoryDirection::Undo => &stack.undo[at],
            HistoryDirection::Redo => &stack.redo[at],
        };
        entry.command.collab_origin()
    });
    let live = world
        .get_resource::<crate::collab::coedit::CoeditSession>()
        .is_some_and(|session| session.live());
    if let Some(origin) = origin {
        let reason = if origin.remote {
            Some(format!(
                "This edit belongs to {} ({}).",
                origin.author_name, origin.author
            ))
        } else if !origin.undoable {
            Some("Another commit changed these entities.".to_owned())
        } else {
            None
        };
        if let Some(reason) = reason {
            world.insert_resource(UndoNotice(Some(reason.clone())));
            return HistoryOutcome::Failed(reason);
        }
        if origin.request_id.is_some() && live {
            return crate::collab::coedit::compensate(world, direction == HistoryDirection::Redo);
        }
    } else if direction == HistoryDirection::Redo
        && focus.is_none()
        && live
        && world
            .get_resource::<UndoStack>()
            .is_some_and(|s| s.redo_depth() == 0 && s.top_collab_origin().is_some())
    {
        return crate::collab::coedit::compensate(world, true);
    }
    let step = guard::with_stack(world, |world, stack| -> Result<Option<String>, StepFailure> {
        if stack.transaction.is_some() {
            return Ok(None);
        }
        let Some(at) = stack.next_step(world, direction, focus)? else {
            return Ok(None);
        };
        let entry = match direction {
            HistoryDirection::Undo => &stack.undo[at],
            HistoryDirection::Redo => &stack.redo[at],
        };
        let description = guard::bookkeeping(|| entry.command.description())?;
        stack.step_entry(world, direction, at)?;
        Ok(Some(description))
    });
    retain_selection(world);
    match step.unwrap_or(Ok(None)) {
        Ok(Some(description)) => {
            tracing::info!(target: "regia_editor", "{}: {description}", direction.name());
            HistoryOutcome::Stepped(description)
        }
        Err(failure) => {
            tracing::warn!(
                target: "regia_editor",
                "{} refused: {}",
                direction.name(),
                failure.reason
            );
            HistoryOutcome::Failed(failure.reason)
        }
        Ok(None) => HistoryOutcome::Nothing,
    }
}

/// The status line for a history step a person asked for: the step and the entry it changed
/// ("Undid Set Transform.translation"), nothing to step, the held-pointer notice, or why the
/// step could not run. `localized` false gives the source-language text agent replies carry; a
/// failed step reads the same in every language, since its reason is an editor error text.
#[must_use]
pub fn history_status(direction: HistoryDirection, outcome: &HistoryOutcome, localized: bool) -> String {
    match (direction, outcome) {
        (HistoryDirection::Undo, HistoryOutcome::Stepped(description)) => history_text(
            ed_str!("ed-command-undid", "Undid { $description }"),
            &[("description", description as &dyn std::fmt::Display)],
            localized,
        ),
        (HistoryDirection::Redo, HistoryOutcome::Stepped(description)) => history_text(
            ed_str!("ed-command-redid", "Redid { $description }"),
            &[("description", description as &dyn std::fmt::Display)],
            localized,
        ),
        (HistoryDirection::Undo, HistoryOutcome::Nothing) => history_text(
            ed_str!("ed-command-nothing-to-undo", "Nothing to undo"),
            &[],
            localized,
        ),
        (HistoryDirection::Redo, HistoryOutcome::Nothing) => history_text(
            ed_str!("ed-command-nothing-to-redo", "Nothing to redo"),
            &[],
            localized,
        ),
        (HistoryDirection::Undo, HistoryOutcome::PointerHeld) => history_text(
            ed_str!(
                "ed-command-undo-refused-pointer-held",
                "Release the mouse button to undo"
            ),
            &[],
            localized,
        ),
        (HistoryDirection::Redo, HistoryOutcome::PointerHeld) => history_text(
            ed_str!(
                "ed-command-redo-refused-pointer-held",
                "Release the mouse button to redo"
            ),
            &[],
            localized,
        ),
        (direction, HistoryOutcome::Failed(reason)) => {
            format!("{} failed: {reason}", direction.label())
        }
    }
}

/// An editor string in the editor's language, or its English source with each `{ $name }`
/// placeable filled in (agent replies are English).
fn history_text(
    text: crate::l10n::EdStr,
    args: &[(&str, &dyn std::fmt::Display)],
    localized: bool,
) -> String {
    if localized {
        return text.text_with(args);
    }
    args.iter().fold(text.en.to_owned(), |line, (name, value)| {
        line.replace(&format!("{{ ${name} }}"), &value.to_string())
    })
}

/// [`step_world`] for a person (the Edit menu, the shortcuts, a panel's undo key): a step that
/// ran also shows a toast naming the entry, from [`history_status`], and a step that could not
/// run shows why. An empty stack stays quiet; a refused step already posted its notice.
pub fn step_world_with_feedback(world: &mut World, direction: HistoryDirection) -> HistoryOutcome {
    let outcome = step_world(world, direction);
    post_outcome(world, direction, &outcome, false);
    outcome
}

/// [`step_focused`] with the feedback of [`step_world_with_feedback`]. A document with nothing to
/// step says so, since the scene may still have edits.
pub fn step_focused_with_feedback(world: &mut World, direction: HistoryDirection) -> HistoryOutcome {
    let focus = focused_history(world);
    step_in_with_feedback(world, direction, focus.as_ref())
}

/// The undo and redo buttons of a document editor's own toolbar: step the document `panel` shows,
/// whether or not the panel has the focus.
pub(crate) fn step_panel(
    world: &mut World,
    panel: crate::shell::Panel,
    direction: HistoryDirection,
) -> HistoryOutcome {
    let focus = scope::panel_history(world, panel);
    step_in_with_feedback(world, direction, focus.as_ref())
}

/// What the undo and the redo button of `panel`'s toolbar would step ([`step_panel`]).
pub(crate) fn next_in_panel(
    world: &mut World,
    panel: crate::shell::Panel,
) -> (Option<String>, Option<String>) {
    let focus = scope::panel_history(world, panel);
    let Some(stack) = world.get_resource::<UndoStack>() else {
        return (None, None);
    };
    let next = |direction| stack.next_in(world, direction, focus.as_ref());
    (next(HistoryDirection::Undo), next(HistoryDirection::Redo))
}

/// A step in `focus` (`None`: the whole history) with its notice.
pub(crate) fn step_in_with_feedback(
    world: &mut World,
    direction: HistoryDirection,
    focus: Option<&FocusedHistory>,
) -> HistoryOutcome {
    let outcome = step_in(world, direction, focus);
    post_outcome(world, direction, &outcome, focus.is_some());
    outcome
}

fn post_outcome(world: &mut World, direction: HistoryDirection, outcome: &HistoryOutcome, in_document: bool) {
    match outcome {
        HistoryOutcome::Stepped(_) => {
            let text = history_status(direction, outcome, true);
            crate::notifications::post(
                world,
                crate::notifications::NotificationLevel::Info,
                HISTORY_NOTICE_SOURCE,
                &text,
            );
        }
        HistoryOutcome::Failed(_) => {
            let text = history_status(direction, outcome, true);
            crate::notifications::post(
                world,
                crate::notifications::NotificationLevel::Error,
                HISTORY_NOTICE_SOURCE,
                &text,
            );
        }
        HistoryOutcome::Nothing if in_document => {
            let text = nothing_in_document(direction, true);
            crate::notifications::post(
                world,
                crate::notifications::NotificationLevel::Info,
                HISTORY_NOTICE_SOURCE,
                &text,
            );
        }
        HistoryOutcome::Nothing | HistoryOutcome::PointerHeld => {}
    }
}

/// The status line when the focused document has nothing to step.
#[must_use]
pub fn nothing_in_document(direction: HistoryDirection, localized: bool) -> String {
    let text = match direction {
        HistoryDirection::Undo => ed_str!(
            "ed-command-nothing-to-undo-here",
            "Nothing to undo in this document"
        ),
        HistoryDirection::Redo => ed_str!(
            "ed-command-nothing-to-redo-here",
            "Nothing to redo in this document"
        ),
    };
    history_text(text, &[], localized)
}

/// Jumps through the world's shared history and drops dead entities from the selection.
///
/// # Errors
/// A transaction is active or `index` is outside the retained history.
pub fn jump_world(world: &mut World, index: usize) -> Result<(), HistoryError> {
    crate::procgen::undo::drain(world);
    world.init_resource::<UndoStack>();
    let result = guard::with_stack(world, |world, stack| stack.jump(world, index));
    retain_selection(world);
    result.unwrap_or(Ok(()))
}

/// Drops despawned entities from the selection (an undone create, a redone delete).
fn retain_selection(world: &mut World) {
    if let Some(mut selection) = world.remove_resource::<crate::selection::Selection>() {
        selection.retain_alive(world);
        world.insert_resource(selection);
    }
}

#[derive(Resource, Default)]
struct HistoryNavigationFrame(Option<u64>);

/// Runs a panel's undo or redo once per egui frame, even across repeated layout passes.
pub(crate) fn navigate_world_once(world: &mut World, frame: u64, redo: bool) -> bool {
    let mut last = world.get_resource_or_insert_with::<HistoryNavigationFrame>(Default::default);
    if last.0 == Some(frame) {
        return false;
    }
    last.0 = Some(frame);
    let direction = if redo {
        HistoryDirection::Redo
    } else {
        HistoryDirection::Undo
    };
    matches!(
        step_focused_with_feedback(world, direction),
        HistoryOutcome::Stepped(_)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_app::App;
    use regia_scene::spawn::{SnapshotFilter, snapshot_scene};

    /// The old `EntityRemap::record`: scan every entry. The reverse-indexed one must give the
    /// same map for any sequence of records.
    fn naive_record(forward: &mut HashMap<u64, u64>, old: u64, new: u64) {
        if old == new {
            return;
        }
        for target in forward.values_mut() {
            if *target == old {
                *target = new;
            }
        }
        forward.remove(&new);
        forward.insert(old, new);
    }

    /// The reverse index keeps `record` equal to the full
    /// scan on a fixed pseudo-random sequence (ids drawn from a small range, so chains, cycles
    /// and ids coming back all occur), and its reverse entries match the forward map.
    #[test]
    fn entity_remap_record_matches_the_full_scan() {
        let mut remap = EntityRemap::default();
        let mut naive: HashMap<u64, u64> = HashMap::new();
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % 24
        };
        for _ in 0..4_000 {
            let (old, new) = (next(), next());
            remap.record(old, new);
            naive_record(&mut naive, old, new);
            assert_eq!(remap.forward, naive, "after record({old}, {new})");
        }
        let mut pairs: Vec<(u64, u64)> = remap
            .backward
            .iter()
            .flat_map(|(target, olds)| olds.iter().map(move |old| (*old, *target)))
            .collect();
        pairs.sort_unstable();
        let mut expected: Vec<(u64, u64)> = remap.forward.iter().map(|(o, t)| (*o, *t)).collect();
        expected.sort_unstable();
        assert_eq!(
            pairs, expected,
            "the reverse index is exactly the forward map inverted"
        );
    }
    use regia_ecs::reflect::Reflect;
    // The scene `Name` is the one a level saves (the editor fills it from the ECS `Name` for user
    // entities, `visibility::sync_names`); an ECS-only name does not survive a delete and undo.
    use regia_scene::prelude::Name;

    /// A reflected component for property edits.
    #[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
    #[reflect(Component, Default)]
    struct Marker {
        value: f32,
    }

    /// A component holding a fixed-size array (bevy_reflect clones it only dynamically).
    #[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
    #[reflect(Component, Default)]
    struct Tint {
        rgb: [f32; 3],
    }

    fn app() -> App {
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        app.register_type::<Marker>();
        app.register_type::<Tint>();
        app
    }

    fn by_guid(world: &mut World, guid: Guid) -> Option<Entity> {
        world
            .query::<(Entity, &EntityGuid)>()
            .iter(world)
            .find(|(_, g)| g.0 == guid)
            .map(|(e, _)| e)
    }

    fn guid_of(world: &World, entity: Entity) -> Guid {
        world.get::<EntityGuid>(entity).expect("guid").0
    }

    fn spawn_named(world: &mut World, name: &str) -> Entity {
        world
            .spawn((
                Name::new(name.to_string()),
                Transform::default(),
                EntityGuid::new_random(),
            ))
            .id()
    }

    #[test]
    fn set_property_undo_redo_round_trip() {
        let mut app = app();
        let entity = spawn_named(app.world_mut(), "Mover");
        app.world_mut().entity_mut(entity).insert(Marker { value: 1.0 });

        let mut undo = UndoStack::new();
        let mut command =
            SetProperty::capture(app.world(), entity, "Marker", "value", Box::new(5.0f32)).expect("capture");
        command.apply(app.world_mut());
        undo.push(Box::new(command));
        assert_eq!(app.world().get::<Marker>(entity).expect("marker").value, 5.0);

        assert!(undo.undo(app.world_mut()));
        assert_eq!(app.world().get::<Marker>(entity).expect("marker").value, 1.0);
        assert!(undo.redo(app.world_mut()));
        assert_eq!(app.world().get::<Marker>(entity).expect("marker").value, 5.0);
    }

    /// Sets `Marker::value` the way an editor control does: capture, apply, push.
    fn set_marker(app: &mut App, undo: &mut UndoStack, entity: Entity, value: f32) {
        let mut command =
            SetProperty::capture(app.world(), entity, "Marker", "value", Box::new(value)).expect("capture");
        command.apply(app.world_mut());
        undo.push(Box::new(command));
    }

    #[test]
    fn a_command_that_changes_nothing_records_no_step() {
        let mut app = app();
        let entity = spawn_named(app.world_mut(), "Still");
        app.world_mut().entity_mut(entity).insert(Marker { value: 1.0 });
        let mut undo = UndoStack::new();

        set_marker(&mut app, &mut undo, entity, 1.0);
        assert_eq!(undo.undo_depth(), 0, "the value was 1.0 already");
        assert!(!undo.is_dirty());

        set_marker(&mut app, &mut undo, entity, 2.0);
        undo.seal();
        set_marker(&mut app, &mut undo, entity, 2.0);
        assert_eq!(undo.undo_depth(), 1);
        assert!(undo.is_sealed(), "the seal stays");

        undo.mark_saved();
        set_marker(&mut app, &mut undo, entity, 2.0);
        assert!(!undo.is_dirty(), "the saved document stays saved");

        assert!(undo.undo(app.world_mut()));
        set_marker(&mut app, &mut undo, entity, 1.0);
        assert_eq!(
            (undo.undo_depth(), undo.redo_depth()),
            (0, 1),
            "the redo branch stays"
        );
        assert!(undo.redo(app.world_mut()));
        assert_eq!(app.world().get::<Marker>(entity).expect("marker").value, 2.0);

        let same = *app.world().get::<Transform>(entity).expect("transform");
        undo.push(Box::new(SetTransform::capture(app.world(), entity, same)));
        undo.push(Box::new(Reparent::capture(app.world(), entity, None)));
        assert_eq!(undo.undo_depth(), 1, "the same transform and parent");
    }

    #[test]
    fn a_drag_back_to_its_start_still_merges_into_its_step() {
        let mut app = app();
        let entity = spawn_named(app.world_mut(), "Dragged");
        app.world_mut().entity_mut(entity).insert(Marker { value: 1.0 });
        let mut undo = UndoStack::new();
        for value in [2.0, 3.0, 3.0, 1.0] {
            set_marker(&mut app, &mut undo, entity, value);
        }
        assert_eq!(undo.undo_depth(), 1);
        assert!(undo.undo(app.world_mut()));
        assert!(undo.redo(app.world_mut()));
        assert_eq!(
            app.world().get::<Marker>(entity).expect("marker").value,
            1.0,
            "the step holds the last value of the drag"
        );
    }

    #[test]
    fn a_transaction_records_a_step_only_when_a_command_changes_something() {
        let mut app = app();
        let entity = spawn_named(app.world_mut(), "Grouped");
        app.world_mut().entity_mut(entity).insert(Marker { value: 1.0 });
        let mut undo = UndoStack::new();

        undo.transaction_begin("Nothing").expect("begin");
        set_marker(&mut app, &mut undo, entity, 1.0);
        assert!(!undo.is_dirty());
        assert_eq!(undo.transaction_commit(), Ok(false));
        assert_eq!(undo.undo_depth(), 0);

        undo.transaction_begin("Something").expect("begin");
        set_marker(&mut app, &mut undo, entity, 1.0);
        set_marker(&mut app, &mut undo, entity, 4.0);
        assert_eq!(undo.transaction_commit(), Ok(true));
        assert_eq!(undo.undo_depth(), 1);
        assert!(undo.undo(app.world_mut()));
        assert_eq!(app.world().get::<Marker>(entity).expect("marker").value, 1.0);
    }

    #[test]
    fn capture_reports_missing_targets() {
        let mut app = app();
        let entity = spawn_named(app.world_mut(), "Plain");
        assert!(
            SetProperty::capture(app.world(), entity, "Marker", "value", Box::new(0.0f32)).is_err(),
            "no Marker on the entity yet"
        );
        assert!(
            SetProperty::capture(app.world(), entity, "Nope", "", Box::new(0.0f32)).is_err(),
            "unregistered component"
        );
    }

    #[test]
    fn delete_history_is_independent_of_another_components_save_conflict() {
        let mut app = app();
        let world = app.world_mut();
        let path = std::any::type_name::<Marker>();
        let guid = Guid::new_random();
        let file = SceneFile::from_ron_str(&format!(
            r#"(format_version: 1, entities: [(guid: "{guid}", components: {{
                "{path}": (value: 3.0, extra: true),
            }})])"#
        ))
        .expect("parse");
        let opts = SpawnOptions {
            unknown_types: regia_scene::spawn::UnknownTypePolicyOption::Preserve,
            ..Default::default()
        };
        let edited = spawn_scene(world, &file, &opts).expect("open").roots[0];
        world.get_mut::<Marker>(edited).expect("marker").value = 4.0;
        let parent = spawn_named(world, "Parent");
        let child = spawn_named(world, "Child");
        world.entity_mut(child).insert(ChildOf(parent));
        let ids = (guid_of(world, parent), guid_of(world, child));
        assert!(snapshot_scene(world, &SnapshotFilter::default()).is_err());
        let mut delete = DespawnEntities {
            entities: vec![parent.to_bits()],
            snapshot: None,
        };
        delete.apply(world);
        assert!(world.get_entity(parent).is_err());
        delete.revert(world);
        let parent = by_guid(world, ids.0).expect("restored parent");
        let child = by_guid(world, ids.1).expect("restored child");
        assert_eq!(world.get::<ChildOf>(child).map(ChildOf::parent), Some(parent));

        let mut unsafe_delete = DespawnEntities {
            entities: vec![edited.to_bits()],
            snapshot: None,
        };
        unsafe_delete.apply(world);
        assert!(world.get::<Marker>(edited).is_some());
        assert!(unsafe_delete.changes_nothing());
    }

    #[test]
    fn spawn_despawn_reparent_undo() {
        let mut app = app();
        let parent = spawn_named(app.world_mut(), "Parent");
        let mut undo = UndoStack::new();

        let guid = Guid::new_random();
        let mut spawn =
            SpawnEntities::new_entity(app.world(), guid, "Child", Transform::default()).expect("build");
        spawn.apply(app.world_mut());
        undo.push(Box::new(spawn));
        let child = app
            .world_mut()
            .query::<(Entity, &EntityGuid)>()
            .iter(app.world())
            .find(|(_, g)| g.0 == guid)
            .map(|(e, _)| e)
            .expect("child spawned");
        assert_eq!(
            app.world().get::<ChildOf>(child).map(|c| c.parent()),
            None,
            "spawned as root (the editor parents after spawn)"
        );

        // Parent it, undo restores root.
        let reparent = Reparent::capture(app.world(), child, Some(parent));
        let mut reparent = reparent;
        reparent.apply(app.world_mut());
        undo.push(Box::new(reparent));
        assert_eq!(
            app.world().get::<ChildOf>(child).map(|c| c.parent()),
            Some(parent)
        );
        assert!(undo.undo(app.world_mut()), "undo reparent");
        assert!(app.world().get::<ChildOf>(child).is_none());
        assert!(undo.redo(app.world_mut()), "redo reparent");
        assert_eq!(
            app.world().get::<ChildOf>(child).map(|c| c.parent()),
            Some(parent)
        );

        // Despawn the child, undo brings it back with the same guid.
        let mut despawn = DespawnEntities {
            entities: vec![child.to_bits()],
            snapshot: None,
        };
        despawn.apply(app.world_mut());
        undo.push(Box::new(despawn));
        assert!(app.world().get_entity(child).is_err());
        assert!(undo.undo(app.world_mut()), "undo despawn");
        let restored = app
            .world_mut()
            .query::<(Entity, &EntityGuid)>()
            .iter(app.world())
            .find(|(_, g)| g.0 == guid)
            .map(|(e, _)| e);
        assert!(restored.is_some(), "undo respawned the entity with its guid");
        let _ = restored;

        // Undo everything: reparent undone, spawn undone.
        assert!(undo.undo(app.world_mut()), "undo reparent");
        assert!(undo.undo(app.world_mut()), "undo spawn");
        assert!(
            app.world_mut()
                .query::<(Entity, &EntityGuid)>()
                .iter(app.world())
                .find(|(_, g)| g.0 == guid)
                .is_none(),
            "created entity is gone after full undo"
        );
        assert!(
            app.world().get_entity(parent).is_ok(),
            "parent predates the stack"
        );
    }

    #[test]
    fn removing_a_late_registered_replacement_does_not_revive_its_raw_aliases() {
        use regia_scene::spawn::UnknownTypePolicyOption;

        let mut app = App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        let path = std::any::type_name::<Marker>();
        let alias = regia_core::brand::fingerprint_type_path(path);
        assert_ne!(alias, path);
        let guid = Guid::new_random();
        let file = SceneFile::from_ron_str(&format!(
            r#"(format_version: 1, entities: [(guid: "{guid}", components: {{
                "{path}": (value: 3.0), "{alias}": (value: 5.0), "custom::Other": (id: 4),
            }})])"#
        ))
        .expect("parse");
        let opts = SpawnOptions {
            unknown_types: UnknownTypePolicyOption::Preserve,
            ..Default::default()
        };
        let entity = spawn_scene(app.world_mut(), &file, &opts).expect("open").roots[0];
        app.register_type::<Marker>();
        let world = app.world_mut();
        let save = |world: &mut World| {
            let file = snapshot_scene(world, &SnapshotFilter::default()).expect("snapshot");
            let mut saved = SceneFile::from_ron_str(&file.to_ron_string().expect("save")).expect("read back");
            let mut components = saved.entities.remove(0).components;
            assert_eq!(
                components.remove("custom::Other").expect("unrelated").get_ron(),
                "(id: 4)"
            );
            components
        };
        let original = save(world);
        assert_eq!(original.len(), 2);
        let mut undo = UndoStack::new();
        let mut add =
            AddComponent::capture(world, entity, "Marker", Box::new(Marker { value: 7.0 })).expect("add");
        add.apply(world);
        undo.push(Box::new(add));
        let edited = save(world);
        assert_eq!(edited.len(), 1);
        assert!(edited[path].get_ron().contains("7.0"));
        let mut remove = RemoveComponent::capture(world, entity, path).expect("remove");
        remove.apply(world);
        undo.push(Box::new(remove));
        assert!(save(world).is_empty());
        assert!(undo.undo(world));
        assert_eq!(save(world), edited);
        assert!(undo.undo(world));
        assert_eq!(save(world), original);
        assert!(undo.redo(world));
        assert_eq!(save(world), edited);
        assert!(undo.redo(world));
        assert!(save(world).is_empty());
    }

    #[test]
    fn add_remove_component_undo() {
        let mut app = app();
        let entity = spawn_named(app.world_mut(), "Blank");
        let mut undo = UndoStack::new();

        let mut add = AddComponent::capture(app.world(), entity, "Marker", Box::new(Marker { value: 2.0 }))
            .expect("capture add");
        add.apply(app.world_mut());
        undo.push(Box::new(add));
        assert_eq!(app.world().get::<Marker>(entity).expect("added").value, 2.0);
        assert!(undo.undo(app.world_mut()));
        assert!(app.world().get::<Marker>(entity).is_none());
        assert!(undo.redo(app.world_mut()));
        assert_eq!(app.world().get::<Marker>(entity).expect("re-added").value, 2.0);

        // Remove with a captured old value, undo restores it.
        let old = app.world().get::<Marker>(entity).cloned();
        let mut remove = RemoveComponent {
            entity: entity.to_bits(),
            component: "Marker".to_string(),
            old: old.map(|m| Box::new(m) as Box<dyn PartialReflect>),
        };
        remove.apply(app.world_mut());
        undo.push(Box::new(remove));
        assert!(app.world().get::<Marker>(entity).is_none());
        assert!(undo.undo(app.world_mut()));
        assert_eq!(app.world().get::<Marker>(entity).expect("restored").value, 2.0);
    }

    #[test]
    fn continuous_edits_coalesce() {
        let mut app = app();
        let entity = spawn_named(app.world_mut(), "Scrub");
        app.world_mut().entity_mut(entity).insert(Marker { value: 0.0 });

        let mut undo = UndoStack::new();
        for value in [0.1f32, 0.2, 0.3, 0.4] {
            let mut command = SetProperty::capture(app.world(), entity, "Marker", "value", Box::new(value))
                .expect("capture");
            command.apply(app.world_mut());
            undo.push(Box::new(command));
        }
        assert_eq!(undo.undo_depth(), 1, "scrubs merged into one entry");
        assert_eq!(app.world().get::<Marker>(entity).expect("m").value, 0.4);
        undo.undo(app.world_mut());
        assert_eq!(
            app.world().get::<Marker>(entity).expect("m").value,
            0.0,
            "back to start"
        );
    }

    /// `specs/19` § 1: the undo stack keeps at most 500 entries.
    #[test]
    fn the_undo_cap_is_the_spec_500_entries() {
        assert_eq!(UNDO_CAP, 500);
    }

    #[test]
    fn stack_is_capped_and_dirty_tracks() {
        let mut app = app();
        let mut undo = UndoStack::new();
        assert!(!undo.is_dirty());
        for _ in 0..UNDO_CAP + 20 {
            undo.push(Box::new(Dummy));
        }
        assert_eq!(undo.undo_depth(), UNDO_CAP);
        assert!(undo.is_dirty());
        undo.mark_saved();
        assert!(!undo.is_dirty());
        // Undoing after mark_saved makes it dirty again.
        assert!(undo.undo(app.world_mut()));
        assert!(undo.is_dirty());
    }

    #[test]
    fn dirty_follows_the_saved_state_not_the_depth() {
        let mut app = app();
        let world = app.world_mut();
        let mut undo = UndoStack::new();
        assert!(!undo.is_dirty(), "a fresh stack is clean");
        undo.push(Box::new(Dummy));
        assert!(undo.is_dirty());
        assert!(undo.undo(world));
        assert!(
            !undo.is_dirty(),
            "undoing the only edit returns to the opened state"
        );
        assert!(undo.redo(world));
        undo.push(Box::new(Dummy));
        undo.mark_saved();
        assert!(!undo.is_dirty());
        assert!(undo.undo(world));
        assert!(undo.is_dirty(), "one step below the save");
        assert!(undo.undo(world));
        assert!(
            undo.is_dirty(),
            "nothing left to undo, but the save was two edits later"
        );
        assert!(undo.redo(world));
        assert!(undo.redo(world));
        assert!(!undo.is_dirty(), "redone back to the saved state");
        assert!(undo.undo(world));
        undo.push(Box::new(Dummy));
        assert!(undo.is_dirty(), "a new branch never reaches the saved state");
        assert!(undo.undo(world));
        assert!(undo.is_dirty(), "the saved state was on the dropped redo branch");
    }

    #[test]
    fn a_save_seals_and_the_cap_moves_the_opened_state() {
        let mut app = app();
        let entity = spawn_named(app.world_mut(), "Scrub");
        app.world_mut().entity_mut(entity).insert(Marker { value: 0.0 });
        fn scrub(world: &mut World, undo: &mut UndoStack, entity: Entity, value: f32) {
            let mut command =
                SetProperty::capture(world, entity, "Marker", "value", Box::new(value)).expect("capture");
            command.apply(world);
            undo.push(Box::new(command));
        }
        let mut undo = UndoStack::new();
        scrub(app.world_mut(), &mut undo, entity, 0.5);
        undo.mark_saved();
        scrub(app.world_mut(), &mut undo, entity, 0.7);
        assert_eq!(undo.undo_depth(), 2, "the scrub after the save is its own entry");
        assert!(undo.is_dirty());
        assert!(undo.undo(app.world_mut()));
        assert!(!undo.is_dirty(), "undo returned exactly to the saved state");
        assert_eq!(app.world().get::<Marker>(entity).expect("m").value, 0.5);

        let mut capped = UndoStack::new();
        for _ in 0..UNDO_CAP + 3 {
            capped.push(Box::new(Dummy));
        }
        while capped.undo(app.world_mut()) {}
        assert!(
            capped.is_dirty(),
            "three edits fell off the bottom: the opened state is out of reach"
        );

        let mut restored = UndoStack::new();
        restored.mark_dirty();
        restored.push(Box::new(Dummy));
        assert!(restored.undo(app.world_mut()));
        assert!(restored.is_dirty(), "a restored autosave stays unsaved");
        restored.mark_saved();
        assert!(!restored.is_dirty());
    }

    #[test]
    fn coalescing_stops_at_seals_undos_and_redos() {
        let mut app = app();
        let a = spawn_named(app.world_mut(), "A");
        let b = spawn_named(app.world_mut(), "B");
        fn x(world: &World, entity: Entity) -> f32 {
            world.get::<Transform>(entity).expect("t").translation.x
        }
        fn drag(world: &mut World, undo: &mut UndoStack, entity: Entity, to: f32) {
            let target = Transform::from_translation(regia_core::math::Vec3::new(to, 0.0, 0.0));
            let mut command = SetTransform::capture(world, entity, target);
            command.apply(world);
            undo.push(Box::new(command));
        }
        let mut undo = UndoStack::new();
        let world = app.world_mut();
        drag(world, &mut undo, a, 1.0);
        drag(world, &mut undo, a, 2.0);
        assert_eq!(undo.undo_depth(), 1, "one drag, one entry");
        undo.seal();
        drag(world, &mut undo, a, 3.0);
        assert_eq!(undo.undo_depth(), 2, "a seal ends the drag");
        drag(world, &mut undo, b, 1.0);
        assert!(undo.undo(world));
        assert_eq!(x(world, b), 0.0);
        drag(world, &mut undo, a, 4.0);
        assert_eq!(
            undo.undo_depth(),
            3,
            "an edit after an undo never merges into the entry below"
        );
        assert!(undo.undo(world));
        assert_eq!(x(world, a), 3.0, "undo stops at the start of the last drag");
        assert!(undo.redo(world));
        drag(world, &mut undo, a, 5.0);
        assert_eq!(undo.undo_depth(), 4, "an edit after a redo is its own entry");
    }

    #[test]
    fn entries_follow_entities_that_undo_spawned_again() {
        let mut app = app();
        let world = app.world_mut();
        let rock = spawn_named(world, "Rock");
        world.entity_mut(rock).insert(Marker { value: 1.0 });
        let guid = guid_of(world, rock);
        let mut undo = UndoStack::new();
        let mut edit =
            SetProperty::capture(world, rock, "Marker", "value", Box::new(2.0f32)).expect("capture");
        edit.apply(world);
        undo.push(Box::new(edit));
        let mut delete = DespawnEntities {
            entities: vec![rock.to_bits()],
            snapshot: None,
        };
        delete.apply(world);
        undo.push(Box::new(delete));
        assert!(by_guid(world, guid).is_none());

        assert!(undo.undo(world), "undo delete");
        let restored = by_guid(world, guid).expect("restored");
        assert_ne!(restored, rock, "a new entity id with the same guid");
        assert_eq!(resolve_entity(world, rock.to_bits()), Some(restored));
        assert!(undo.undo(world), "undo the edit made before the delete");
        assert_eq!(
            world.get::<Marker>(restored).expect("m").value,
            1.0,
            "the older entry reached the restored entity"
        );
        assert!(undo.redo(world));
        assert_eq!(world.get::<Marker>(restored).expect("m").value, 2.0);
        assert!(undo.redo(world), "redo delete");
        assert!(by_guid(world, guid).is_none(), "redo deleted the restored entity");
        assert!(undo.undo(world));
        let again = by_guid(world, guid).expect("restored twice");
        assert_eq!(
            resolve_entity(world, rock.to_bits()),
            Some(again),
            "the first id maps straight to the newest entity"
        );
    }

    #[test]
    fn restored_entities_keep_level_persistence_and_sibling_place() {
        let mut app = app();
        let world = app.world_mut();
        let level = LevelMember::from_level(regia_scene::prelude::LevelId(Guid::new_random()));
        let parent = spawn_named(world, "Parent");
        world.entity_mut(parent).insert(level);
        let kids: Vec<Entity> = ["A", "B", "C"].iter().map(|n| spawn_named(world, n)).collect();
        for kid in &kids {
            world.entity_mut(*kid).insert((ChildOf(parent), level));
        }
        world.entity_mut(kids[1]).insert(Persistent);
        let guid_b = guid_of(world, kids[1]);
        let mut undo = UndoStack::new();

        let mut delete = DespawnEntities {
            entities: vec![kids[1].to_bits()],
            snapshot: None,
        };
        delete.apply(world);
        undo.push(Box::new(delete));
        assert!(undo.undo(world));
        let b = by_guid(world, guid_b).expect("B restored");
        assert_eq!(
            world.get::<LevelMember>(b).copied(),
            Some(level),
            "still in its level, so the next save keeps it"
        );
        assert!(world.get::<Persistent>(b).is_some());
        fn order(world: &World, parent: Entity) -> Vec<String> {
            let Some(children) = world.get::<Children>(parent) else {
                return Vec::new();
            };
            let children: &[Entity] = children;
            children
                .iter()
                .filter_map(|c| world.get::<Name>(*c).map(|n| n.as_str().to_string()))
                .collect()
        }
        assert_eq!(
            order(world, parent),
            ["A", "B", "C"],
            "back in the middle, not appended (B's parent {:?}, name {:?}; the parent's children {:?})",
            world.get::<ChildOf>(b).map(ChildOf::parent),
            world.get::<Name>(b),
            world.get::<Children>(parent).map(|c| c.to_vec())
        );

        // The whole subtree: children come back in their order whatever the snapshot order.
        let mut delete = DespawnEntities {
            entities: vec![parent.to_bits()],
            snapshot: None,
        };
        delete.apply(world);
        undo.push(Box::new(delete));
        assert!(
            by_guid(world, guid_b).is_none(),
            "the subtree went with the parent"
        );
        assert!(undo.undo(world));
        let parent_now = resolve_entity(world, parent.to_bits()).expect("parent restored");
        assert_eq!(order(world, parent_now), ["A", "B", "C"]);
        assert_eq!(world.get::<LevelMember>(parent_now).copied(), Some(level));
        let b = by_guid(world, guid_b).expect("B restored with the parent");
        assert!(world.get::<Persistent>(b).is_some());
    }

    #[test]
    fn spawned_roots_undo_redo_undo_removes_the_instance() {
        let mut app = app();
        let world = app.world_mut();
        let root = spawn_named(world, "Instance");
        let guid = guid_of(world, root);
        let mut undo = UndoStack::new();
        let mut command = SpawnedRoots {
            entities: vec![root.to_bits()],
            snapshot: None,
        };
        command.apply(world);
        undo.push(Box::new(command));
        assert!(undo.undo(world));
        assert!(by_guid(world, guid).is_none());
        assert!(undo.redo(world));
        assert!(by_guid(world, guid).is_some());
        assert!(undo.undo(world));
        assert!(
            by_guid(world, guid).is_none(),
            "the second undo found the re-spawned instance"
        );
    }

    #[test]
    fn a_group_is_one_step_and_its_redo_keeps_the_parent() {
        let mut app = app();
        let world = app.world_mut();
        let parent = spawn_named(world, "Parent");
        let guid = Guid::new_random();
        let mut group = CommandGroup::new("Create child");
        let mut spawn = SpawnEntities::new_entity(world, guid, "Child", Transform::default()).expect("build");
        spawn.apply(world);
        group.push(Box::new(spawn));
        let child = by_guid(world, guid).expect("spawned");
        let mut reparent = Reparent::capture(world, child, Some(parent));
        reparent.apply(world);
        group.push(Box::new(reparent));
        let mut undo = UndoStack::new();
        undo.push(Box::new(group));
        assert_eq!(undo.undo_depth(), 1);
        assert_eq!(undo.next_undo().as_deref(), Some("Create child"));
        assert!(undo.undo(world));
        assert!(by_guid(world, guid).is_none(), "one undo removed the child");
        assert!(undo.redo(world));
        let child = by_guid(world, guid).expect("redone");
        assert_eq!(
            world.get::<ChildOf>(child).map(ChildOf::parent),
            Some(parent),
            "the redone child is parented again"
        );
    }

    #[test]
    fn remove_capture_keeps_array_components_undoable() {
        let mut app = app();
        let world = app.world_mut();
        let lamp = spawn_named(world, "Lamp");
        let tint = Tint { rgb: [0.2, 0.4, 0.6] };
        world.entity_mut(lamp).insert(tint.clone());
        let mut remove = RemoveComponent::capture(world, lamp, "Tint").expect("capture");
        assert!(remove.old.is_some());
        remove.apply(world);
        let mut undo = UndoStack::new();
        undo.push(Box::new(remove));
        assert!(world.get::<Tint>(lamp).is_none());
        assert!(undo.undo(world));
        assert_eq!(world.get::<Tint>(lamp), Some(&tint));
        assert!(
            RemoveComponent::capture(world, lamp, "Marker").is_err(),
            "no Marker to remove"
        );
    }

    /// A command that merges every successor, standing in for a coalescing drag.
    struct Merging;
    impl EditorCommand for Merging {
        fn apply(&mut self, _world: &mut World) {}
        fn revert(&mut self, _world: &mut World) {}
        fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
            true
        }
        fn description(&self) -> String {
            "merging".to_string()
        }
    }

    #[test]
    fn undoing_past_the_saved_state_is_dirty() {
        let mut app = app();
        let mut undo = UndoStack::new();
        undo.push(Box::new(Dummy));
        undo.mark_saved();
        assert!(!undo.is_dirty());
        // The only edit was saved; undoing it leaves the world different from the file.
        assert!(undo.undo(app.world_mut()));
        assert_eq!(undo.undo_depth(), 0);
        assert!(undo.is_dirty(), "the saved edit was undone");
        // Redo returns to the saved state.
        assert!(undo.redo(app.world_mut()));
        assert!(!undo.is_dirty(), "back at the saved state");
    }

    #[test]
    fn undo_back_to_the_saved_state_is_clean() {
        let mut app = app();
        let mut undo = UndoStack::new();
        undo.push(Box::new(Dummy));
        undo.mark_saved();
        undo.push(Box::new(Dummy));
        assert!(undo.is_dirty());
        assert!(undo.undo(app.world_mut()));
        assert!(!undo.is_dirty(), "the world equals the saved file again");
    }

    #[test]
    fn a_fresh_stack_is_clean_after_an_edit_and_its_undo() {
        let mut app = app();
        let mut undo = UndoStack::new();
        assert!(!undo.is_dirty());
        undo.push(Box::new(Dummy));
        assert!(undo.is_dirty());
        assert!(undo.undo(app.world_mut()));
        assert!(!undo.is_dirty());
    }

    #[test]
    fn a_new_edit_after_undo_drops_the_redo_branch_and_the_saved_state_on_it() {
        let mut app = app();
        let mut undo = UndoStack::new();
        undo.push(Box::new(Dummy));
        undo.mark_saved();
        assert!(undo.undo(app.world_mut()));
        assert_eq!(undo.redo_depth(), 1);
        undo.push(Box::new(Dummy));
        assert_eq!(undo.redo_depth(), 0, "a new edit drops the redo branch");
        // The saved state is gone with the branch: undoing to depth 1 must not read clean.
        undo.push(Box::new(Dummy));
        assert!(undo.undo(app.world_mut()));
        assert_eq!(undo.undo_depth(), 1);
        assert!(undo.is_dirty());
    }

    #[test]
    fn an_edit_after_a_save_never_merges_into_the_saved_entry() {
        // ADR-540: a save seals the stack, so a coalescing edit after it is its own entry and
        // undo can return exactly to the saved state (ADR-381's saved-depth fix merged into it).
        let mut app = app();
        let mut undo = UndoStack::new();
        undo.push(Box::new(Merging));
        undo.mark_saved();
        undo.push(Box::new(Merging));
        assert_eq!(undo.undo_depth(), 2, "the edit after the save is its own entry");
        assert!(undo.is_dirty());
        assert!(undo.undo(app.world_mut()));
        assert!(!undo.is_dirty(), "undo is back at the saved state");
        assert!(undo.redo(app.world_mut()));
        assert!(undo.is_dirty());
        // Without a save in between, coalescing edits still merge into one entry.
        undo.push(Box::new(Merging));
        undo.push(Box::new(Merging));
        assert_eq!(undo.undo_depth(), 3);
    }

    #[test]
    fn mark_dirty_survives_undo_and_redo() {
        let mut app = app();
        let mut undo = UndoStack::new();
        undo.push(Box::new(Dummy));
        undo.mark_saved();
        undo.mark_dirty();
        assert!(undo.undo(app.world_mut()));
        assert!(undo.redo(app.world_mut()));
        assert!(
            undo.is_dirty(),
            "a restored autosave never reads clean by undo alone"
        );
    }

    #[test]
    fn undo_and_redo_on_an_empty_stack_do_nothing() {
        let mut app = app();
        let mut undo = UndoStack::new();
        assert!(!undo.undo(app.world_mut()));
        assert!(!undo.redo(app.world_mut()));
        assert_eq!(undo.next_undo(), None);
        assert_eq!(undo.next_redo(), None);
        assert!(!undo.is_dirty());
    }

    /// A no-op command for capacity tests.
    struct Dummy;
    impl EditorCommand for Dummy {
        fn apply(&mut self, _world: &mut World) {}
        fn revert(&mut self, _world: &mut World) {}
        fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
            false
        }
        fn description(&self) -> String {
            "dummy".to_string()
        }
    }

    #[test]
    fn undo_to_empty_after_save_is_dirty() {
        let mut app = app();
        let mut undo = UndoStack::new();
        undo.push(Box::new(Dummy));
        undo.mark_saved();
        assert!(!undo.is_dirty());
        assert!(undo.undo(app.world_mut()));
        assert!(
            undo.is_dirty(),
            "stack is empty but the file still has the command's effect"
        );
        assert!(undo.redo(app.world_mut()));
        assert!(!undo.is_dirty(), "back on the saved depth");
        // A push that drops the saved state's redo branch can never be clean again by undo alone.
        assert!(undo.undo(app.world_mut()));
        undo.push(Box::new(Dummy));
        assert!(undo.undo(app.world_mut()));
        assert!(undo.is_dirty());
        // A never-saved stack is clean again at depth zero.
        let mut fresh = UndoStack::new();
        fresh.push(Box::new(Dummy));
        assert!(fresh.undo(app.world_mut()));
        assert!(!fresh.is_dirty());
    }

    fn test_guid_entity(world: &mut World, guid: Guid) -> Option<Entity> {
        world
            .query::<(Entity, &EntityGuid)>()
            .iter(world)
            .find(|(_, g)| g.0 == guid)
            .map(|(e, _)| e)
    }

    #[test]
    fn despawn_undo_redo_keeps_level_membership_and_tracks_new_ids() {
        use regia_scene::prelude::LevelMember;
        let mut app = app();
        let open = crate::level_io::new_level(app.world_mut());
        let entity = spawn_named(app.world_mut(), "Rock");
        let guid = app.world().get::<EntityGuid>(entity).expect("guid").0;
        app.world_mut()
            .entity_mut(entity)
            .insert(LevelMember::from_level(open.id));

        let mut undo = UndoStack::new();
        let mut despawn = DespawnEntities {
            entities: vec![entity.to_bits()],
            snapshot: None,
        };
        despawn.apply(app.world_mut());
        undo.push(Box::new(despawn));

        assert!(undo.undo(app.world_mut()));
        let restored = test_guid_entity(app.world_mut(), guid).expect("respawned");
        assert_eq!(
            app.world().get::<LevelMember>(restored).map(LevelMember::level),
            Some(open.id),
            "restored entity belongs to the open level, so a save keeps it"
        );
        let saved = regia_scene::level::snapshot_level(app.world_mut(), open.id).expect("snapshot");
        assert!(saved.scene.entities.iter().any(|e| e.guid == guid));

        assert!(undo.redo(app.world_mut()));
        assert!(
            test_guid_entity(app.world_mut(), guid).is_none(),
            "redo removes the respawned copy"
        );
        assert!(undo.undo(app.world_mut()));
        assert!(test_guid_entity(app.world_mut(), guid).is_some());
    }

    #[test]
    fn spawned_roots_redo_undo_removes_the_respawned_copy() {
        let mut app = app();
        let _open = crate::level_io::new_level(app.world_mut());
        let entity = spawn_named(app.world_mut(), "Prefab");
        let guid = app.world().get::<EntityGuid>(entity).expect("guid").0;
        let mut undo = UndoStack::new();
        let mut spawned = SpawnedRoots {
            entities: vec![entity.to_bits()],
            snapshot: None,
        };
        spawned.apply(app.world_mut());
        undo.push(Box::new(spawned));
        assert!(undo.undo(app.world_mut()));
        assert!(test_guid_entity(app.world_mut(), guid).is_none());
        assert!(undo.redo(app.world_mut()));
        assert!(test_guid_entity(app.world_mut(), guid).is_some());
        assert!(undo.undo(app.world_mut()));
        assert!(
            test_guid_entity(app.world_mut(), guid).is_none(),
            "second undo finds the copy"
        );
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    #[derive(Resource, Default)]
    struct Counter {
        value: i32,
        applied: usize,
        reverted: usize,
    }
    struct Step(i32, bool);
    impl EditorCommand for Step {
        fn apply(&mut self, world: &mut World) {
            let mut counter = world.resource_mut::<Counter>();
            counter.value += self.0;
            counter.applied += 1;
        }
        fn revert(&mut self, world: &mut World) {
            let mut counter = world.resource_mut::<Counter>();
            counter.value -= self.0;
            counter.reverted += 1;
        }
        fn merge(&mut self, _: &dyn EditorCommand) -> bool {
            false
        }
        fn changes_level_state(&self) -> bool {
            self.1
        }
        fn description(&self) -> String {
            "Step".into()
        }
    }
    fn step(world: &mut World, value: i32, level: bool) {
        let mut step = Step(value, level);
        step.apply(world);
        world.resource_mut::<UndoStack>().push(Box::new(step));
    }
    fn world() -> World {
        let mut world = World::new();
        world.init_resource::<Counter>();
        world.init_resource::<UndoStack>();
        world
    }

    #[test]
    fn random_commands_full_undo_and_jumps_run_every_revert() {
        let mut world = world();
        let mut rng = regia_core::math::Rng::new(7826);
        let mut expected = 0;
        for _ in 0..400 {
            let value = (rng.next_u32() % 101) as i32 - 50;
            expected += value;
            step(&mut world, value, true);
        }
        assert_eq!(world.resource::<Counter>().value, expected);
        jump_world(&mut world, 0).expect("jump to start");
        assert_eq!(world.resource::<Counter>().value, 0);
        assert_eq!(world.resource::<Counter>().reverted, 400);
        jump_world(&mut world, 400).expect("jump to end");
        assert_eq!(world.resource::<Counter>().value, expected);
        assert_eq!(world.resource::<Counter>().applied, 800);
        assert_eq!(jump_world(&mut world, 401), Err(HistoryError::Index));
        assert_eq!(world.resource::<Counter>().applied, 800);
    }

    #[test]
    fn abort_and_empty_commit_preserve_redo_and_file_groups_stay_clean() {
        let mut world = world();
        step(&mut world, 3, true);
        undo_world(&mut world);
        world
            .resource_mut::<UndoStack>()
            .transaction_begin("Discard")
            .expect("begin");
        step(&mut world, 7, true);
        assert_eq!(jump_world(&mut world, 0), Err(HistoryError::Active));
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        stack.transaction_abort(&mut world).expect("abort");
        assert_eq!(stack.redo_depth(), 1);
        assert!(!stack.is_dirty());
        stack.transaction_begin("Empty").expect("begin");
        assert!(!stack.transaction_commit().expect("empty commit"));
        assert_eq!(stack.redo_depth(), 1);
        world.insert_resource(stack);
        UndoStack::transaction(&mut world, "Asset pair", |world| {
            step(world, 2, false);
            step(world, 5, false);
        })
        .expect("Rust transaction");
        assert!(!world.resource::<UndoStack>().is_dirty());
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
        assert_eq!(world.resource::<UndoStack>().redo_depth(), 0);
        undo_world(&mut world);
        assert_eq!(world.resource::<Counter>().value, 0);
    }
    /// In an agent transaction, a push made outside an agent request
    /// (a gizmo drag between two script calls) is its own entry: the abort leaves it applied and
    /// the commit does not fold it into the agent's group.
    #[test]
    fn a_user_edit_during_an_agent_transaction_stays_out_of_it() {
        let mut world = world();
        let agent = |world: &mut World, value: i32| {
            world.resource_mut::<UndoStack>().set_agent_request(true);
            step(world, value, true);
            world.resource_mut::<UndoStack>().set_agent_request(false);
        };
        world
            .resource_mut::<UndoStack>()
            .transaction_begin_agent("Script")
            .expect("begin");
        agent(&mut world, 3);
        step(&mut world, 10, true);
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        stack.transaction_abort(&mut world).expect("abort");
        world.insert_resource(stack);
        assert_eq!(
            world.resource::<Counter>().value,
            10,
            "the user's edit is not reverted"
        );
        assert_eq!(
            world.resource::<UndoStack>().undo_depth(),
            1,
            "and it is one undo step"
        );
        world
            .resource_mut::<UndoStack>()
            .transaction_begin_agent("Script")
            .expect("begin");
        agent(&mut world, 5);
        step(&mut world, 20, true);
        agent(&mut world, 7);
        assert!(
            world
                .resource_mut::<UndoStack>()
                .transaction_commit()
                .expect("commit")
        );
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 3);
        assert!(world.resource::<UndoStack>().is_dirty());
        undo_world(&mut world);
        assert_eq!(
            world.resource::<Counter>().value,
            30,
            "the agent's group: 5 and 7"
        );
        undo_world(&mut world);
        assert_eq!(world.resource::<Counter>().value, 10, "then the user's own step");
        // A plain (Rust or extension) transaction still takes every push.
        world
            .resource_mut::<UndoStack>()
            .transaction_begin("Plain")
            .expect("begin");
        step(&mut world, 1, true);
        step(&mut world, 1, true);
        assert!(
            world
                .resource_mut::<UndoStack>()
                .transaction_commit()
                .expect("commit")
        );
        undo_world(&mut world);
        assert_eq!(world.resource::<Counter>().value, 10);
    }

    #[test]
    fn transaction_save_baseline_and_panic_keep_applied_commands_recoverable() {
        let mut world = world();
        world
            .resource_mut::<UndoStack>()
            .transaction_begin("Save inside")
            .expect("begin");
        step(&mut world, 4, true);
        world.resource_mut::<UndoStack>().mark_saved();
        assert!(!world.resource::<UndoStack>().is_dirty());
        world
            .resource_mut::<UndoStack>()
            .transaction_commit()
            .expect("commit");
        assert!(!world.resource::<UndoStack>().is_dirty());
        undo_world(&mut world);
        assert!(world.resource::<UndoStack>().is_dirty());
        redo_world(&mut world);
        assert!(!world.resource::<UndoStack>().is_dirty());
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = UndoStack::transaction(&mut world, "Interrupted extension", |world| {
                step(world, 9, true);
                panic!("extension interrupted");
            });
        }));
        assert!(panic.is_err());
        assert!(world.resource::<UndoStack>().transaction_label().is_none());
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 2);
        undo_world(&mut world);
        assert_eq!(world.resource::<Counter>().value, 4);
    }
    #[test]
    fn repeated_panel_passes_do_not_repeat_history_navigation() {
        let mut world = world();
        for _ in 0..3 {
            step(&mut world, 1, true);
        }
        assert!(navigate_world_once(&mut world, 10, false));
        assert!(!navigate_world_once(&mut world, 10, false));
        assert_eq!(world.resource::<Counter>().value, 2);
        assert!(navigate_world_once(&mut world, 11, false));
        assert_eq!(world.resource::<Counter>().value, 1);
    }
    #[test]
    fn attaching_a_file_command_to_a_saved_scene_entry_keeps_the_level_clean() {
        let mut world = world();
        step(&mut world, 2, true);
        world.resource_mut::<UndoStack>().mark_saved();
        let mut file = Step(3, false);
        file.apply(&mut world);
        world.resource_mut::<UndoStack>().join_top(Box::new(file));
        assert!(!world.resource::<UndoStack>().is_dirty());
        undo_world(&mut world);
        assert!(world.resource::<UndoStack>().is_dirty());
        assert_eq!(world.resource::<Counter>().value, 0);
        redo_world(&mut world);
        assert!(!world.resource::<UndoStack>().is_dirty());
    }

    /// Pruning a closed document's file-only entries drops them from both lists and keeps the
    /// level's dirty state and every other entry's undo.
    #[test]
    fn prune_drops_stale_file_entries_and_keeps_dirty_state() {
        let mut world = world();
        step(&mut world, 1, true);
        step(&mut world, 2, false);
        step(&mut world, 4, true);
        world.resource_mut::<UndoStack>().mark_saved();
        step(&mut world, 2, false);
        step(&mut world, 8, false);
        crate::command::undo_world(&mut world);
        let stale = |command: &dyn EditorCommand| {
            (command as &dyn std::any::Any)
                .downcast_ref::<Step>()
                .is_some_and(|step| step.0 == 2)
        };
        {
            let mut stack = world.resource_mut::<UndoStack>();
            let revision = stack.revision();
            assert!(!stack.is_dirty(), "file-only entries never dirty the level");
            assert_eq!((stack.undo_depth(), stack.redo_depth()), (4, 1));
            assert_eq!(stack.prune(stale), 2, "both file entries of the closed document");
            assert_eq!((stack.undo_depth(), stack.redo_depth()), (2, 1));
            assert_ne!(stack.revision(), revision, "the history panel rebuilds");
            assert!(!stack.is_dirty(), "the saved state is still current");
            assert_eq!(stack.prune(stale), 0, "nothing left to drop");
        }
        assert!(crate::command::undo_world(&mut world));
        assert!(
            world.resource::<UndoStack>().is_dirty(),
            "undid a level step below the save"
        );
        assert!(crate::command::undo_world(&mut world));
        assert!(!crate::command::undo_world(&mut world), "the history is empty");
        assert_eq!(
            world.resource::<Counter>().value,
            4,
            "the dropped steps were not reverted"
        );
        assert!(crate::command::redo_world(&mut world));
        assert!(crate::command::redo_world(&mut world));
        assert!(
            !world.resource::<UndoStack>().is_dirty(),
            "back on the saved state"
        );
        assert!(
            crate::command::redo_world(&mut world),
            "the other document's step"
        );
        assert_eq!(world.resource::<Counter>().value, 17);
    }

    /// A level-state entry is never pruned, even when the predicate matches it.
    #[test]
    fn prune_keeps_level_entries() {
        let mut world = world();
        step(&mut world, 2, true);
        let mut stack = world.resource_mut::<UndoStack>();
        assert_eq!(stack.prune(|_| true), 0);
        assert_eq!(stack.undo_depth(), 1);
    }

    /// A prune with nothing to drop (the per-frame case) keeps both lists' buffers: no
    /// allocation, no entry moved.
    #[test]
    fn prune_with_nothing_stale_keeps_the_lists_in_place() {
        let mut world = world();
        for amount in [1, 2, 4, 8, 16] {
            step(&mut world, amount, false);
        }
        crate::command::undo_world(&mut world);
        crate::command::undo_world(&mut world);
        let mut stack = world.resource_mut::<UndoStack>();
        let buffers = (stack.undo.as_ptr(), stack.redo.as_ptr());
        let mut asked = 0;
        assert_eq!(
            stack.prune(|_| {
                asked += 1;
                false
            }),
            0
        );
        assert_eq!(asked, 5, "every file-only entry is asked once");
        assert_eq!((stack.undo_depth(), stack.redo_depth()), (3, 2));
        assert_eq!(
            (stack.undo.as_ptr(), stack.redo.as_ptr()),
            buffers,
            "neither list was rebuilt"
        );
    }
}

#[cfg(test)]
mod step_world_tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use regia_core::math::Vec3;
    use regia_scene::prelude::Transform;

    /// A world with one entity moved to `x` as one sealed entry; returns the entry's description.
    fn moved(x: f32) -> (World, Entity, String) {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        let entity = world.spawn(Transform::IDENTITY).id();
        let mut command = SetTransform::capture(
            &world,
            entity,
            Transform::from_translation(Vec3::new(x, 0.0, 0.0)),
        );
        command.apply(&mut world);
        let mut stack = world.resource_mut::<UndoStack>();
        stack.push(Box::new(command));
        stack.seal();
        let entry = stack.next_undo().unwrap_or_default();
        (world, entity, entry)
    }

    fn x(world: &World, entity: Entity) -> f32 {
        world
            .get::<Transform>(entity)
            .map_or(f32::NAN, |t| t.translation.x)
    }

    /// A held pointer refuses both directions without touching the stack; the release lets the
    /// same step run, and the outcome carries the entry's description.
    #[test]
    fn step_world_refuses_while_held_and_names_the_entry() {
        let (mut world, entity, entry) = moved(4.0);
        assert!(!entry.is_empty());

        set_pointer_held(&mut world, true);
        let refused = step_world(&mut world, HistoryDirection::Undo);
        assert_eq!(refused, HistoryOutcome::PointerHeld);
        assert_eq!(refused.refusal(), Some("pointer_held"));
        assert!(!undo_world(&mut world), "undo_world is refused too");
        assert_eq!(x(&world, entity), 4.0);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
        let notices: Vec<String> = world
            .resource::<crate::notifications::Notifications>()
            .history()
            .map(|n| n.text.clone())
            .collect();
        assert!(
            notices.iter().any(|t| t.contains("Release")),
            "the refusal posts a notice: {notices:?}"
        );

        set_pointer_held(&mut world, false);
        let undone = step_world(&mut world, HistoryDirection::Undo);
        assert_eq!(undone, HistoryOutcome::Stepped(entry.clone()));
        assert_eq!(undone.refusal(), None);
        assert_eq!(x(&world, entity), 0.0);
        assert_eq!(
            history_status(HistoryDirection::Undo, &undone, false),
            format!("Undid {entry}")
        );

        set_pointer_held(&mut world, true);
        assert_eq!(
            step_world(&mut world, HistoryDirection::Redo),
            HistoryOutcome::PointerHeld
        );
        assert_eq!(world.resource::<UndoStack>().redo_depth(), 1);
        set_pointer_held(&mut world, false);
        let redone = step_world(&mut world, HistoryDirection::Redo);
        assert_eq!(
            history_status(HistoryDirection::Redo, &redone, false),
            format!("Redid {entry}")
        );
        assert_eq!(x(&world, entity), 4.0);

        let nothing = step_world(&mut world, HistoryDirection::Redo);
        assert_eq!(nothing, HistoryOutcome::Nothing);
        assert_eq!(
            history_status(HistoryDirection::Redo, &nothing, false),
            "Nothing to redo"
        );
    }

    /// The feedback step posts a toast naming the entry; the plain step (agent calls) posts none.
    #[test]
    fn only_the_feedback_step_posts_a_toast() {
        let (mut world, _, entry) = moved(1.0);
        step_world(&mut world, HistoryDirection::Undo);
        assert!(
            world
                .get_resource::<crate::notifications::Notifications>()
                .is_none_or(|center| center.history().len() == 0),
            "a plain step is quiet"
        );
        let outcome = step_world_with_feedback(&mut world, HistoryDirection::Redo);
        assert_eq!(outcome, HistoryOutcome::Stepped(entry.clone()));
        let toast = world
            .resource::<crate::notifications::Notifications>()
            .latest(HISTORY_NOTICE_SOURCE)
            .map(|n| n.text.clone())
            .unwrap_or_default();
        assert!(
            toast.contains("Redid") && toast.contains(&entry),
            "toast `{toast}` names `{entry}`"
        );
    }

    /// The shared state of a [`FallibleEdit`]: what ran, whether its step is applied, and
    /// whether its preparations fail.
    #[derive(Debug, Default)]
    struct EditState {
        label: String,
        fails_revert: AtomicBool,
        fails_apply: AtomicBool,
        log: Mutex<Vec<&'static str>>,
        applied: AtomicBool,
    }

    impl EditState {
        fn new(label: &str) -> Arc<Self> {
            Arc::new(Self {
                label: label.to_owned(),
                ..Self::default()
            })
        }

        fn record(&self, what: &'static str) {
            self.lines().push(what);
        }

        fn lines(&self) -> std::sync::MutexGuard<'_, Vec<&'static str>> {
            self.log.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        fn ran(&self) -> Vec<&'static str> {
            self.lines().clone()
        }
    }

    /// A command whose step can fail, like an edit that also replaces files: the preparation
    /// fails while the shared state says so, and each phase records that it ran.
    struct FallibleEdit(Arc<EditState>);

    impl EditorCommand for FallibleEdit {
        fn prepare_apply(&mut self, _: &mut World) -> Result<(), StepFailure> {
            self.0.record("prepare_apply");
            if self.0.fails_apply.load(Ordering::SeqCst) {
                return Err(StepFailure::new(format!("{}: files missing", self.0.label)));
            }
            Ok(())
        }

        fn prepare_revert(&mut self, _: &mut World) -> Result<(), StepFailure> {
            self.0.record("prepare_revert");
            if self.0.fails_revert.load(Ordering::SeqCst) {
                return Err(StepFailure::new(format!("{}: files missing", self.0.label)));
            }
            Ok(())
        }

        fn unprepare(&mut self) {
            self.0.record("unprepare");
        }

        fn apply(&mut self, _: &mut World) {
            self.0.record("apply");
            self.0.applied.store(true, Ordering::SeqCst);
        }

        fn revert(&mut self, _: &mut World) {
            self.0.record("revert");
            self.0.applied.store(false, Ordering::SeqCst);
        }

        fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
            false
        }

        fn description(&self) -> String {
            self.0.label.clone()
        }
    }

    fn applied(state: &EditState) -> bool {
        state.applied.load(Ordering::SeqCst)
    }

    /// A world whose stack holds the two commands, applied, as two sealed entries.
    fn two_edits(first_fails_revert: bool) -> (World, Arc<EditState>, Arc<EditState>) {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        let first = EditState::new("first");
        let second = EditState::new("second");
        first.fails_revert.store(first_fails_revert, Ordering::SeqCst);
        for state in [&first, &second] {
            let mut command = FallibleEdit(state.clone());
            command.apply(&mut world);
            let mut stack = world.resource_mut::<UndoStack>();
            stack.push(Box::new(command));
            stack.seal();
        }
        (world, first, second)
    }

    /// A step whose preparation fails changes nothing and keeps its entry; the same step runs
    /// once the preparation can pass.
    #[test]
    fn a_step_whose_preparation_fails_changes_nothing_and_keeps_the_entry() {
        let (mut world, _first, second) = two_edits(false);
        second.fails_revert.store(true, Ordering::SeqCst);

        let failed = step_world(&mut world, HistoryDirection::Undo);
        assert_eq!(failed, HistoryOutcome::Failed("second: files missing".into()));
        assert_eq!(failed.refusal(), Some("step_failed"));
        assert_eq!(failed.failure(), Some("second: files missing"));
        assert_eq!(
            history_status(HistoryDirection::Undo, &failed, true),
            "Undo failed: second: files missing"
        );
        assert_eq!(second.ran(), vec!["apply", "prepare_revert"], "nothing else ran");
        assert!(applied(&second), "the entry stays applied");
        let stack = world.resource::<UndoStack>();
        assert_eq!((stack.undo_depth(), stack.redo_depth()), (2, 0));
        assert_eq!(stack.next_undo().as_deref(), Some("second"));

        second.fails_revert.store(false, Ordering::SeqCst);
        let undone = step_world(&mut world, HistoryDirection::Undo);
        assert_eq!(undone, HistoryOutcome::Stepped("second".into()));
        assert_eq!(
            second.ran(),
            vec!["apply", "prepare_revert", "prepare_revert", "revert"]
        );
        assert!(!applied(&second));

        second.fails_apply.store(true, Ordering::SeqCst);
        let failed = step_world(&mut world, HistoryDirection::Redo);
        assert_eq!(failed, HistoryOutcome::Failed("second: files missing".into()));
        assert_eq!(
            second.ran(),
            vec![
                "apply",
                "prepare_revert",
                "prepare_revert",
                "revert",
                "prepare_apply"
            ]
        );
        let stack = world.resource::<UndoStack>();
        assert_eq!((stack.undo_depth(), stack.redo_depth()), (1, 1));

        second.fails_apply.store(false, Ordering::SeqCst);
        assert_eq!(
            step_world(&mut world, HistoryDirection::Redo),
            HistoryOutcome::Stepped("second".into())
        );
        assert!(applied(&second));
    }

    /// The feedback step posts why a step could not run.
    #[test]
    fn the_feedback_step_posts_why_a_step_failed() {
        let (mut world, _first, second) = two_edits(false);
        second.fails_revert.store(true, Ordering::SeqCst);
        let outcome = step_world_with_feedback(&mut world, HistoryDirection::Undo);
        assert!(matches!(outcome, HistoryOutcome::Failed(_)));
        let toast = world
            .resource::<crate::notifications::Notifications>()
            .latest(HISTORY_NOTICE_SOURCE)
            .map(|n| n.text.clone())
            .unwrap_or_default();
        assert_eq!(toast, "Undo failed: second: files missing");
    }

    /// A group prepares every command before the first revert (or re-apply) and cancels what it
    /// prepared when a later command cannot prepare: nothing is committed and the entry stays.
    #[test]
    fn a_group_prepares_every_command_before_the_first_commit_and_cancels_on_failure() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        let first = EditState::new("first");
        let second = EditState::new("second");
        first.fails_revert.store(true, Ordering::SeqCst);
        world
            .resource_mut::<UndoStack>()
            .transaction_begin("pair")
            .expect("begin");
        for state in [&first, &second] {
            let mut command = FallibleEdit(state.clone());
            command.apply(&mut world);
            world.resource_mut::<UndoStack>().push(Box::new(command));
        }
        let mut stack = world.resource_mut::<UndoStack>();
        assert!(stack.transaction_commit().expect("commit"));
        let stack = world.resource::<UndoStack>();
        assert_eq!(stack.undo_depth(), 1, "one entry");

        // Undo: the second command prepares, the first cannot; the second is cancelled.
        let failed = step_world(&mut world, HistoryDirection::Undo);
        assert_eq!(failed, HistoryOutcome::Failed("first: files missing".into()));
        assert_eq!(second.ran(), vec!["apply", "prepare_revert", "unprepare"]);
        assert_eq!(first.ran(), vec!["apply", "prepare_revert"]);
        assert!(applied(&first) && applied(&second), "nothing was reverted");
        let stack = world.resource::<UndoStack>();
        assert_eq!((stack.undo_depth(), stack.redo_depth()), (1, 0));

        first.fails_revert.store(false, Ordering::SeqCst);
        assert_eq!(
            step_world(&mut world, HistoryDirection::Undo),
            HistoryOutcome::Stepped("pair".into())
        );
        assert_eq!(
            second.ran(),
            vec!["apply", "prepare_revert", "unprepare", "prepare_revert", "revert"]
        );
        assert_eq!(
            first.ran(),
            vec!["apply", "prepare_revert", "prepare_revert", "revert"]
        );
        assert!(!applied(&first) && !applied(&second));

        // Redo prepares in apply order: the first prepares, the second cannot, the first is
        // cancelled.
        second.fails_apply.store(true, Ordering::SeqCst);
        assert_eq!(
            step_world(&mut world, HistoryDirection::Redo),
            HistoryOutcome::Failed("second: files missing".into())
        );
        assert_eq!(
            first.ran(),
            vec![
                "apply",
                "prepare_revert",
                "prepare_revert",
                "revert",
                "prepare_apply",
                "unprepare"
            ]
        );
        assert!(!applied(&first));
    }

    /// A history jump stops at the entry whose step cannot run and stays on that boundary.
    #[test]
    fn a_jump_stops_at_an_entry_whose_step_cannot_run() {
        let (mut world, first, second) = two_edits(true);
        assert_eq!(jump_world(&mut world, 0), Err(HistoryError::StepFailed));
        let stack = world.resource::<UndoStack>();
        assert_eq!(
            (stack.undo_depth(), stack.redo_depth()),
            (1, 1),
            "the step before the failing entry stays done"
        );
        assert_eq!(second.ran(), vec!["apply", "prepare_revert", "revert"]);
        assert_eq!(first.ran(), vec!["apply", "prepare_revert"]);
        assert_eq!(
            crate::undo_agent::history_error(HistoryError::StepFailed)
                .data
                .as_ref()
                .and_then(|data| data["reason"].as_str()),
            Some("history_step_failed")
        );
    }
}
