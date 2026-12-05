// SPDX-License-Identifier: MPL-2.0
//! A lockstep simulation in the ECS: deterministic entity ids, world snapshots and the schedule
//! check (audit gap DC-3.2e, ADR-8527).
//!
//! [`desync_hash`](crate::desync_hash) names the system that split; this module gives an ECS game the
//! rest of what a lockstep match needs:
//!
//! - **Ids.** [`DetEntityId`] is a lockstep entity's id, issued by the [`DetIds`] resource (a
//!   [`DetIdAllocator<u32>`]: FIFO reuse, per-id generations). [`DetCommandsExt::spawn_det`] issues it
//!   when the command applies, so ids follow command order, never the ECS allocator, archetypes or
//!   presentation spawns. Removing the component (despawning the entity) frees the id.
//!   [`DesyncHashPlugin::lockstep`] orders the desync hash by it: entities without an id (cameras, UI,
//!   effects) are left out, so peers may spawn them in any order.
//! - **Snapshots.** [`save_lockstep_world`] writes the state the plugin's registration list names
//!   (components and resources registered with [`DesyncHashPlugin::lockstep_component`] and
//!   [`DesyncHashPlugin::lockstep_resource`]) in the `regia_detsim::state` codec: the [`DetIds`]
//!   allocator, then every lockstep entity's id in id order, then each component's rows in id order and
//!   each resource. [`load_lockstep_world`] decodes all of it first (a damaged or foreign snapshot
//!   leaves the world untouched), then despawns every lockstep entity, respawns them in id order with
//!   the same ids and generations, and inserts the components and resources. A resync, a rollback and
//!   a late join use the same pair. A snapshot of another component set is refused
//!   (`snapshot_component_mismatch`).
//! - **Schedule.** [`lockstep_schedule_ambiguities`] lists every pair of systems in the lockstep
//!   schedule that touch a registered component or resource (or the ids) with no order between them:
//!   their relative order, and so the sim's bits, could differ between runs. A
//!   [`DesyncHashPlugin::lockstep`] plugin refuses such a schedule in debug builds when the app
//!   finishes its plugins; tests call [`assert_lockstep_schedule_unambiguous`].
//!
//! ```
//! use regia_app::prelude::*;
//! use regia_detsim::hash::Systems;
//! use regia_framework::desync_hash::DesyncHashPlugin;
//! use regia_framework::lockstep_ecs::{self, DetCommandsExt};
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Component, Serialize, Deserialize)]
//! struct Cell(i32);
//!
//! const SYSTEMS: Systems<1> = Systems::new(["cells"]);
//!
//! fn grow(mut cells: Query<&mut Cell>) {
//!     for mut cell in &mut cells {
//!         cell.0 += 1;
//!     }
//! }
//!
//! let mut app = App::new();
//! app.add_plugins(MinimalPlugins)
//!     .add_systems(Update, grow)
//!     .add_plugins(
//!         DesyncHashPlugin::lockstep(SYSTEMS)
//!             .lockstep_component::<Cell>("cells")
//!             .in_schedule(Update)
//!             .after(grow),
//!     );
//! app.world_mut().commands().spawn_det(Cell(0));
//! app.update();
//! let bytes = lockstep_ecs::save_lockstep_world(app.world()).expect("saved");
//! app.update();
//! lockstep_ecs::load_lockstep_world(app.world_mut(), &bytes).expect("restored");
//! let mut cells = app.world_mut().query::<&Cell>();
//! assert_eq!(cells.single(app.world()).ok().map(|c| c.0), Some(1));
//! ```

use std::fmt;
use std::marker::PhantomData;

use regia_app::prelude::*;
use regia_detsim::ids::{DetHandle, DetIdAllocator};
use regia_detsim::state::{
    DetReadLimits, DetReader, DetStateError, DetWriter, HEADER_LEN, SnapshotKind, frame_bytes, read_header,
};
use regia_ecs::ecs::component::ComponentId;
use regia_ecs::ecs::lifecycle::HookContext;
use regia_ecs::ecs::schedule::{InternedScheduleLabel, SystemKey};
use regia_ecs::ecs::world::DeferredWorld;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::desync_hash::{
    Column, ComponentColumn, DesyncHashPlugin, DesyncKey, EcsDesyncHash, Order, Registered, ResourceColumn,
    SystemHashes, TraceRow,
};
use regia_detsim::hash::Mix;

/// The tag of a lockstep-world snapshot's frame (`regia_detsim::state` header).
pub const LOCKSTEP_TAG: [u8; 8] = *b"regiaecs";

/// The layout version of a lockstep-world snapshot body. A snapshot lives as long as a match, a
/// desync bundle or a replay of the same build; another version is refused (`bad_version`).
pub const LOCKSTEP_VERSION: u32 = 1;

/// A lockstep entity's deterministic id: the handle [`DetIds`] issued for it.
///
/// Immutable: it changes only by despawning (or removing it), which frees the id. Spawn lockstep
/// entities with [`DetCommandsExt::spawn_det`] (or [`spawn_det_in`]); inserting a handle by hand
/// bypasses the allocator and a snapshot of such a world is refused.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[component(immutable, on_remove = det_entity_removed)]
pub struct DetEntityId(pub DetHandle<u32>);

impl DetEntityId {
    /// The id (`1..=cap`).
    #[must_use]
    pub fn id(self) -> u32 {
        self.0.id
    }
}

/// Orders by id, then generation (live ids are unique, so the id alone decides).
impl DesyncKey for DetEntityId {
    fn desync_key(&self) -> u64 {
        (u64::from(self.0.id) << 32) | u64::from(self.0.generation)
    }
}

fn det_entity_removed(mut world: DeferredWorld<'_>, context: HookContext) {
    let Some(&DetEntityId(handle)) = world.get::<DetEntityId>(context.entity) else {
        return;
    };
    if let Some(mut ids) = world.get_resource_mut::<DetIds>() {
        ids.0.free_handle(handle);
    }
}

/// The lockstep id allocator. [`spawn_det`](DetCommandsExt::spawn_det) inserts one with
/// [`DetIds::DEFAULT_CAP`] the first time it needs it; insert your own for another cap (a lobby's
/// entity budget) before the first spawn.
#[derive(Resource, Clone, Debug, PartialEq, Eq)]
pub struct DetIds(pub DetIdAllocator<u32>);

impl DetIds {
    /// The cap of [`DetIds::default`]: about a million live lockstep entities.
    pub const DEFAULT_CAP: u32 = 1 << 20;

    /// An allocator for ids `1..=cap`.
    #[must_use]
    pub fn new(cap: u32) -> Self {
        Self(DetIdAllocator::new(cap))
    }
}

impl Default for DetIds {
    fn default() -> Self {
        Self::new(Self::DEFAULT_CAP)
    }
}

/// Every id in `1..=cap` is live: the spawn was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetIdsFull {
    /// The allocator's cap.
    pub cap: u32,
}

impl fmt::Display for DetIdsFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "all {} lockstep ids are live", self.cap)
    }
}

impl std::error::Error for DetIdsFull {}

/// Issue an id and insert it on `entity` (the entity command behind `spawn_det`).
fn assign_det_id(mut entity: EntityWorldMut<'_>) {
    let issued = entity.world_scope(|world| {
        let mut ids = world.get_resource_or_init::<DetIds>();
        ids.0.alloc_handle().ok_or(DetIdsFull { cap: ids.0.cap() })
    });
    match issued {
        Ok(handle) => {
            entity.insert(DetEntityId(handle));
        }
        Err(full) => {
            // The same on every peer: they issue the same ids in the same command order.
            tracing::warn!(target: "regia_framework::lockstep_ecs", "spawn_det: {full}; the entity is despawned");
            entity.despawn();
        }
    }
}

/// Spawn `bundle` with a fresh [`DetEntityId`] now (exclusive systems, hosts, tests). The id is the
/// allocator's next one: the same on every peer that makes the same calls.
pub fn spawn_det_in<B: Bundle>(world: &mut World, bundle: B) -> Result<(Entity, DetEntityId), DetIdsFull> {
    let handle = {
        let mut ids = world.get_resource_or_init::<DetIds>();
        ids.0.alloc_handle().ok_or(DetIdsFull { cap: ids.0.cap() })?
    };
    let id = DetEntityId(handle);
    Ok((world.spawn((bundle, id)).id(), id))
}

/// Despawn a lockstep entity now; its id goes to the back of the free list. `false` when the
/// entity does not exist.
pub fn despawn_det_in(world: &mut World, entity: Entity) -> bool {
    world.despawn(entity)
}

/// Lockstep spawns and despawns through [`Commands`]: ids are issued and freed when the commands
/// apply, in command order.
pub trait DetCommandsExt {
    /// Spawn `bundle` and give it the next [`DetEntityId`] when the command applies. If every id is
    /// live, the entity is despawned instead (and a warning logged).
    fn spawn_det<B: Bundle>(&mut self, bundle: B) -> EntityCommands<'_>;
    /// Despawn `entity` when the command applies (nothing if it is gone); its id is freed then.
    fn despawn_det(&mut self, entity: Entity);
}

impl DetCommandsExt for Commands<'_, '_> {
    fn spawn_det<B: Bundle>(&mut self, bundle: B) -> EntityCommands<'_> {
        let mut entity = self.spawn(bundle);
        entity.queue(assign_det_id);
        entity
    }

    fn despawn_det(&mut self, entity: Entity) {
        self.queue(move |world: &mut World| {
            despawn_det_in(world, entity);
        });
    }
}

/// The snapshot half of a registered column.
pub(crate) trait StateColumn {
    /// `0`: a component, `1`: a resource (the snapshot's column list).
    fn kind(&self) -> u8;
    /// Write the column: component rows in id order (`ids` is sorted), or the resource.
    fn save(&self, world: &World, ids: &[(u32, Entity)], w: &mut DetWriter);
    /// Read the column written by `save` (ids checked against the snapshot's sorted `ids`), without
    /// touching the world; the returned closure inserts it.
    fn decode(&self, ids: &[u32], r: &mut DetReader<'_>) -> Result<Apply, DetStateError>;
}

/// Inserts one decoded column: `entities` maps the snapshot's ids (sorted) to the respawned entities.
pub(crate) type Apply = Box<dyn FnOnce(&mut World, &[(u32, Entity)])>;

fn entity_of(entities: &[(u32, Entity)], id: u32) -> Option<Entity> {
    entities
        .binary_search_by_key(&id, |(i, _)| *i)
        .ok()
        .map(|at| entities[at].1)
}

struct StateComponentColumn<C: Component + Serialize> {
    inner: ComponentColumn<C>,
}

impl<C: Component + Serialize + DeserializeOwned> Column for StateComponentColumn<C> {
    fn fold(&mut self, world: &World, order: Order, mix: &mut Mix, scratch: &mut Vec<(u64, Entity)>) {
        self.inner.fold(world, order, mix, scratch);
    }

    fn fresh(&self) -> Box<dyn Column> {
        Box::new(Self {
            inner: ComponentColumn::new(),
        })
    }

    fn type_name(&self) -> &'static str {
        std::any::type_name::<C>()
    }

    fn component_id(&self, world: &World) -> Option<ComponentId> {
        world.component_id::<C>()
    }

    fn state(&self) -> Option<&dyn StateColumn> {
        Some(self)
    }
}

impl<C: Component + Serialize + DeserializeOwned> StateColumn for StateComponentColumn<C> {
    fn kind(&self) -> u8 {
        0
    }

    fn save(&self, world: &World, ids: &[(u32, Entity)], w: &mut DetWriter) {
        let rows: Vec<(u32, &C)> = ids
            .iter()
            .filter_map(|&(id, entity)| world.get::<C>(entity).map(|value| (id, value)))
            .collect();
        w.length(rows.len());
        for (id, value) in rows {
            w.u32(id);
            w.put(value);
        }
    }

    fn decode(&self, ids: &[u32], r: &mut DetReader<'_>) -> Result<Apply, DetStateError> {
        let rows = r.length()?;
        let mut values: Vec<(u32, C)> = Vec::new();
        let mut previous = 0u32;
        for _ in 0..rows {
            let id = r.u32()?;
            if id <= previous || ids.binary_search(&id).is_err() {
                return Err(DetStateError::bad_value(format_args!(
                    "{} row for id {id}: not a snapshot entity, or out of order",
                    std::any::type_name::<C>()
                )));
            }
            previous = id;
            values.push((id, r.take::<C>()?));
        }
        Ok(Box::new(move |world: &mut World, entities: &[(u32, Entity)]| {
            for (id, value) in values {
                if let Some(entity) = entity_of(entities, id) {
                    world.entity_mut(entity).insert(value);
                }
            }
        }))
    }
}

struct StateResourceColumn<R> {
    inner: ResourceColumn<R>,
}

impl<R: Resource + Serialize + DeserializeOwned> Column for StateResourceColumn<R> {
    fn fold(&mut self, world: &World, order: Order, mix: &mut Mix, scratch: &mut Vec<(u64, Entity)>) {
        self.inner.fold(world, order, mix, scratch);
    }

    fn fresh(&self) -> Box<dyn Column> {
        Box::new(Self {
            inner: ResourceColumn(PhantomData),
        })
    }

    fn type_name(&self) -> &'static str {
        std::any::type_name::<R>()
    }

    fn component_id(&self, world: &World) -> Option<ComponentId> {
        world.component_id::<R>()
    }

    fn state(&self) -> Option<&dyn StateColumn> {
        Some(self)
    }
}

impl<R: Resource + Serialize + DeserializeOwned> StateColumn for StateResourceColumn<R> {
    fn kind(&self) -> u8 {
        1
    }

    fn save(&self, world: &World, _ids: &[(u32, Entity)], w: &mut DetWriter) {
        match world.get_resource::<R>() {
            Some(value) => {
                w.u8(1);
                w.put(value);
            }
            None => w.u8(0),
        }
    }

    fn decode(&self, _ids: &[u32], r: &mut DetReader<'_>) -> Result<Apply, DetStateError> {
        let value = match r.u8()? {
            0 => None,
            1 => Some(r.take::<R>()?),
            other => {
                return Err(DetStateError::bad_value(format_args!(
                    "{} presence byte {other}",
                    std::any::type_name::<R>()
                )));
            }
        };
        Ok(Box::new(
            move |world: &mut World, _entities: &[(u32, Entity)]| match value {
                Some(value) => world.insert_resource(value),
                None => {
                    world.remove_resource::<R>();
                }
            },
        ))
    }
}

impl<const N: usize> EcsDesyncHash<N> {
    /// Like [`EcsDesyncHash::component`], and the column is part of the lockstep snapshot
    /// ([`save_lockstep_world`]): `C` must also deserialize.
    #[must_use]
    pub fn lockstep_component<C: Component + Serialize + DeserializeOwned>(mut self, system: &str) -> Self {
        let system = self.index(system);
        self.columns.push(Registered {
            system,
            column: Box::new(StateComponentColumn::<C> {
                inner: ComponentColumn::new(),
            }),
        });
        self
    }

    /// Like [`EcsDesyncHash::resource`], and the resource is part of the lockstep snapshot.
    #[must_use]
    pub fn lockstep_resource<R: Resource + Serialize + DeserializeOwned>(mut self, system: &str) -> Self {
        let system = self.index(system);
        self.columns.push(Registered {
            system,
            column: Box::new(StateResourceColumn::<R> {
                inner: ResourceColumn(PhantomData),
            }),
        });
        self
    }
}

impl<const N: usize> DesyncHashPlugin<N> {
    /// The plugin for a lockstep game: entities are ordered by [`DetEntityId`]
    /// (`order_by::<DetEntityId>()`, the default for lockstep games), and in debug builds the app's
    /// [`App::finish_plugins`] refuses a lockstep schedule with an unordered pair of systems on a registered
    /// column ([`assert_lockstep_schedule_unambiguous`]).
    #[must_use]
    pub fn lockstep(systems: regia_detsim::hash::Systems<N>) -> Self {
        let mut plugin = Self::new(systems).order_by::<DetEntityId>();
        plugin.hash.lockstep = true;
        plugin
    }

    /// See [`EcsDesyncHash::lockstep_component`].
    #[must_use]
    pub fn lockstep_component<C: Component + Serialize + DeserializeOwned>(mut self, system: &str) -> Self {
        self.hash = self.hash.lockstep_component::<C>(system);
        self
    }

    /// See [`EcsDesyncHash::lockstep_resource`].
    #[must_use]
    pub fn lockstep_resource<R: Resource + Serialize + DeserializeOwned>(mut self, system: &str) -> Self {
        self.hash = self.hash.lockstep_resource::<R>(system);
        self
    }
}

/// Why a lockstep snapshot could not be saved or restored. Each variant has a stable lowercase code
/// ([`LockstepSnapshotError::code`]); a codec error keeps its `regia_detsim::state` code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockstepSnapshotError {
    /// The world has no desync hash registration ([`DesyncHashPlugin`]). Code `no_lockstep_world`.
    NoLockstepWorld,
    /// A registered column is hash-only ([`EcsDesyncHash::component`] instead of
    /// [`EcsDesyncHash::lockstep_component`]): it could not be restored. Code
    /// `snapshot_column_not_restorable`.
    NotRestorable {
        /// The column's type.
        type_name: &'static str,
    },
    /// The snapshot was taken with another set of components and resources than this world
    /// registers. Code `snapshot_component_mismatch`.
    ComponentMismatch {
        /// What differs (the first difference).
        detail: String,
    },
    /// Two entities carry the same id, or an entity's handle is not the allocator's current one
    /// (inserted by hand, or a stale copy). Code `snapshot_bad_ids`.
    BadIds {
        /// Which id.
        detail: String,
    },
    /// The bytes: framing, hash, version, a value out of range. The code is the codec's
    /// (`truncated`, `length_limit`, `bad_version`, `bad_tag`, `trailing_bytes`, `bad_value`,
    /// `bad_hash`).
    Codec(DetStateError),
}

impl LockstepSnapshotError {
    /// Stable lowercase ASCII code for agent reports.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoLockstepWorld => "no_lockstep_world",
            Self::NotRestorable { .. } => "snapshot_column_not_restorable",
            Self::ComponentMismatch { .. } => "snapshot_component_mismatch",
            Self::BadIds { .. } => "snapshot_bad_ids",
            Self::Codec(error) => error.code(),
        }
    }
}

impl fmt::Display for LockstepSnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoLockstepWorld => write!(
                f,
                "this world registers no lockstep columns (no DesyncHashPlugin)"
            ),
            Self::NotRestorable { type_name } => write!(
                f,
                "`{type_name}` is hash-only: register it with lockstep_component / lockstep_resource"
            ),
            Self::ComponentMismatch { detail } => write!(f, "the snapshot's component set differs: {detail}"),
            Self::BadIds { detail } => write!(f, "lockstep ids: {detail}"),
            Self::Codec(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for LockstepSnapshotError {}

impl From<DetStateError> for LockstepSnapshotError {
    fn from(error: DetStateError) -> Self {
        Self::Codec(error)
    }
}

/// What [`load_lockstep_world`] restored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockstepRestore {
    /// The snapshot's tick (the step label of the last recorded desync row when it was taken).
    pub tick: u64,
    /// Lockstep entities respawned.
    pub entities: usize,
    /// The desync hash's recorded-step count, restored.
    pub recorded: u64,
}

/// One column of the snapshot's column list.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ColumnSig {
    system: String,
    type_name: String,
    kind: u8,
}

/// Monomorphized access to the world's [`EcsDesyncHash<N>`], for callers that do not know `N`.
#[derive(Resource, Clone, Copy)]
pub(crate) struct LockstepAccess {
    save: fn(&World) -> Result<Vec<u8>, LockstepSnapshotError>,
    load: fn(&mut World, &[u8], DetReadLimits) -> Result<LockstepRestore, LockstepSnapshotError>,
    ids: fn(&World) -> Vec<ComponentId>,
}

impl LockstepAccess {
    pub(crate) fn of<const N: usize>() -> Self {
        Self {
            save: save_of::<N>,
            load: load_of::<N>,
            ids: ids_of::<N>,
        }
    }
}

/// The schedule the plugin records in (the lockstep schedule the check builds).
#[derive(Resource, Clone, Copy)]
pub(crate) struct LockstepSchedule(pub(crate) InternedScheduleLabel);

fn signature<const N: usize>(hash: &EcsDesyncHash<N>) -> Result<Vec<ColumnSig>, LockstepSnapshotError> {
    hash.columns
        .iter()
        .map(|c| match c.column.state() {
            Some(state) => Ok(ColumnSig {
                system: hash.systems.names()[c.system].to_string(),
                type_name: c.column.type_name().to_string(),
                kind: state.kind(),
            }),
            None => Err(LockstepSnapshotError::NotRestorable {
                type_name: c.column.type_name(),
            }),
        })
        .collect()
}

/// Every lockstep entity, sorted by id; refuses duplicate ids and handles the allocator did not issue.
fn lockstep_entities(
    world: &World,
    ids: &DetIdAllocator<u32>,
) -> Result<Vec<(u32, Entity)>, LockstepSnapshotError> {
    let mut out = Vec::new();
    if let Some(mut query) = world.try_query::<(Entity, &DetEntityId)>() {
        for (entity, id) in query.iter(world) {
            if !ids.is_current(id.0) {
                return Err(LockstepSnapshotError::BadIds {
                    detail: format!("{:?} was not issued by DetIds (or is stale)", id.0),
                });
            }
            out.push((id.id(), entity));
        }
    }
    out.sort_unstable_by_key(|(id, _)| *id);
    if let Some(pair) = out.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        return Err(LockstepSnapshotError::BadIds {
            detail: format!("id {} is on two entities", pair[0].0),
        });
    }
    Ok(out)
}

fn save_of<const N: usize>(world: &World) -> Result<Vec<u8>, LockstepSnapshotError> {
    let _span = tracing::trace_span!("lockstep_ecs_save").entered();
    let hash = world
        .get_resource::<EcsDesyncHash<N>>()
        .ok_or(LockstepSnapshotError::NoLockstepWorld)?;
    let sig = signature(hash)?;
    let fallback;
    let ids = match world.get_resource::<DetIds>() {
        Some(ids) => &ids.0,
        None => {
            fallback = DetIds::default();
            &fallback.0
        }
    };
    let entities = lockstep_entities(world, ids)?;

    let mut w = DetWriter::new();
    w.u64(hash.recorded);
    // The newest desync row: the snapshot's tick, and what a later save of the restored world names.
    match hash.last() {
        Some(row) => {
            w.u8(1);
            w.u64(row.tick);
            for word in row.hashes.words {
                w.u64(word);
            }
        }
        None => w.u8(0),
    }
    w.length(sig.len());
    for column in &sig {
        w.str(&column.system);
        w.str(&column.type_name);
        w.u8(column.kind);
    }
    w.state(ids);
    w.length(entities.len());
    for &(id, entity) in &entities {
        w.u32(id);
        let generation = world.get::<DetEntityId>(entity).map_or(0, |d| d.0.generation);
        w.u32(generation);
    }
    for column in &hash.columns {
        if let Some(state) = column.column.state() {
            state.save(world, &entities, &mut w);
        }
    }
    let tick = hash.last().map_or(0, |row| row.tick);
    let body = w.into_bytes()?;
    Ok(frame_bytes(
        SnapshotKind::State,
        LOCKSTEP_TAG,
        LOCKSTEP_VERSION,
        tick,
        &body,
    )?)
}

fn load_of<const N: usize>(
    world: &mut World,
    bytes: &[u8],
    limits: DetReadLimits,
) -> Result<LockstepRestore, LockstepSnapshotError> {
    let _span = tracing::trace_span!("lockstep_ecs_load", len = bytes.len()).entered();
    let header = read_header(bytes, limits)?;
    if header.kind != SnapshotKind::State {
        return Err(DetStateError::bad_value(format_args!(
            "a {:?} snapshot, expected a lockstep world",
            header.kind
        ))
        .into());
    }
    if header.tag != LOCKSTEP_TAG {
        return Err(DetStateError::BadTag {
            found: header.tag,
            expected: LOCKSTEP_TAG,
        }
        .into());
    }
    if header.version != LOCKSTEP_VERSION {
        return Err(DetStateError::BadVersion {
            found: header.version,
            expected: LOCKSTEP_VERSION,
        }
        .into());
    }
    let mut r = DetReader::new(&bytes[HEADER_LEN..], limits)?;

    // Decode everything before touching the world.
    let (recorded, last, alloc, handles, appliers) = {
        let hash = world
            .get_resource::<EcsDesyncHash<N>>()
            .ok_or(LockstepSnapshotError::NoLockstepWorld)?;
        let ours = signature(hash)?;
        let recorded = r.u64()?;
        let last = match r.u8()? {
            0 => None,
            1 => {
                let tick = r.u64()?;
                let mut words = [0u64; N];
                for word in &mut words {
                    *word = r.u64()?;
                }
                Some(TraceRow {
                    tick,
                    hashes: SystemHashes { words },
                })
            }
            other => {
                return Err(
                    DetStateError::bad_value(format_args!("newest row presence byte {other}")).into(),
                );
            }
        };
        let theirs = r.seq(|r| {
            Ok(ColumnSig {
                system: r.str()?.to_string(),
                type_name: r.str()?.to_string(),
                kind: r.u8()?,
            })
        })?;
        if ours != theirs {
            let detail = match ours.iter().zip(&theirs).position(|(a, b)| a != b) {
                Some(at) => format!(
                    "column {at}: snapshot `{}` ({}), world `{}` ({})",
                    theirs[at].type_name, theirs[at].system, ours[at].type_name, ours[at].system
                ),
                None => format!("snapshot has {} columns, world has {}", theirs.len(), ours.len()),
            };
            return Err(LockstepSnapshotError::ComponentMismatch { detail });
        }
        let alloc: DetIdAllocator<u32> = r.state()?;
        let count = r.length()?;
        let mut handles: Vec<DetHandle<u32>> = Vec::new();
        for _ in 0..count {
            let handle = DetHandle {
                id: r.u32()?,
                generation: r.u32()?,
            };
            if handles.last().is_some_and(|last| last.id >= handle.id) || !alloc.is_current(handle) {
                return Err(DetStateError::bad_value(format_args!(
                    "entity {handle:?}: out of order, or not live in the snapshot's allocator"
                ))
                .into());
            }
            handles.push(handle);
        }
        let ids: Vec<u32> = handles.iter().map(|h| h.id).collect();
        let mut appliers = Vec::with_capacity(hash.columns.len());
        for column in &hash.columns {
            if let Some(state) = column.column.state() {
                appliers.push(state.decode(&ids, &mut r)?);
            }
        }
        r.finish()?;
        (recorded, last, alloc, handles, appliers)
    };

    // Apply: despawn the lockstep entities (their ids are freed into the old allocator, which is
    // replaced next), then respawn in id order with the snapshot's handles.
    let old: Vec<Entity> = match world.try_query_filtered::<Entity, With<DetEntityId>>() {
        Some(mut query) => query.iter(world).collect(),
        None => Vec::new(),
    };
    for entity in old {
        world.despawn(entity);
    }
    world.insert_resource(DetIds(alloc));
    let entities: Vec<(u32, Entity)> = handles
        .iter()
        .map(|&handle| (handle.id, world.spawn(DetEntityId(handle)).id()))
        .collect();
    for apply in appliers {
        apply(world, &entities);
    }
    if let Some(mut hash) = world.get_resource_mut::<EcsDesyncHash<N>>() {
        hash.recorded = recorded;
        hash.last = last;
    }
    Ok(LockstepRestore {
        tick: header.tick,
        entities: entities.len(),
        recorded,
    })
}

fn ids_of<const N: usize>(world: &World) -> Vec<ComponentId> {
    let mut ids: Vec<ComponentId> = world
        .get_resource::<EcsDesyncHash<N>>()
        .map(|hash| {
            hash.columns
                .iter()
                .filter_map(|c| c.column.component_id(world))
                .collect()
        })
        .unwrap_or_default();
    ids.extend(world.component_id::<DetEntityId>());
    ids.extend(world.component_id::<DetIds>());
    ids
}

/// Save the world's lockstep state (see the [module docs](self)): a framed `regia_detsim::state`
/// snapshot (tag [`LOCKSTEP_TAG`], version [`LOCKSTEP_VERSION`], tick = the newest desync row's
/// label). Never changes the world.
pub fn save_lockstep_world(world: &World) -> Result<Vec<u8>, LockstepSnapshotError> {
    let access = *world
        .get_resource::<LockstepAccess>()
        .ok_or(LockstepSnapshotError::NoLockstepWorld)?;
    (access.save)(world)
}

/// [`load_lockstep_world_with`] under [`DetReadLimits::DEFAULT`].
pub fn load_lockstep_world(
    world: &mut World,
    bytes: &[u8],
) -> Result<LockstepRestore, LockstepSnapshotError> {
    load_lockstep_world_with(world, bytes, DetReadLimits::DEFAULT)
}

/// Restore a snapshot from [`save_lockstep_world`]: check and decode all of it (the world is untouched
/// on any error), then replace every lockstep entity and registered resource. Entities without a
/// [`DetEntityId`] (presentation) are left alone; components a lockstep entity carried that are not
/// registered are gone with it, so presentation that follows a lockstep entity rebuilds from its id.
pub fn load_lockstep_world_with(
    world: &mut World,
    bytes: &[u8],
    limits: DetReadLimits,
) -> Result<LockstepRestore, LockstepSnapshotError> {
    let access = *world
        .get_resource::<LockstepAccess>()
        .ok_or(LockstepSnapshotError::NoLockstepWorld)?;
    (access.load)(world, bytes, limits)
}

/// Two systems of the lockstep schedule that touch a registered column with no order between them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockstepAmbiguity {
    /// One system's name.
    pub first: String,
    /// The other system's name.
    pub second: String,
    /// The registered components and resources (or the lockstep ids) both touch, at least one
    /// writing.
    pub on: Vec<String>,
}

impl fmt::Display for LockstepAmbiguity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} and {} on {}", self.first, self.second, self.on.join(", "))
    }
}

/// Build `schedule` and list every unordered pair of its systems that conflict on a column the
/// world's [`DesyncHashPlugin`] registered, or on [`DetEntityId`] / [`DetIds`]. Empty when the world
/// has no such schedule or registration. Sorted, so two builds compare.
pub fn lockstep_schedule_ambiguities(
    world: &mut World,
    schedule: InternedScheduleLabel,
) -> Vec<LockstepAmbiguity> {
    let Some(access) = world.get_resource::<LockstepAccess>().copied() else {
        return Vec::new();
    };
    let found = world.try_schedule_scope(schedule, |world, schedule| {
        // An ambiguity *error* setting still fills the conflict list; any other build error leaves
        // it empty and is the schedule's own to report when it runs.
        let _ = schedule.initialize(world);
        // After the build: initializing the systems registers the components their queries name.
        let ids = (access.ids)(world);
        // Built systems live in the executable, not the graph: name them from there.
        let names: Vec<(SystemKey, String)> = match schedule.systems() {
            Ok(systems) => systems
                .map(|(key, system)| (key, system.name().to_string()))
                .collect(),
            Err(_) => return Vec::new(),
        };
        let name_of = |key: SystemKey| {
            names
                .iter()
                .find(|(k, _)| *k == key)
                .map_or_else(|| format!("{key:?}"), |(_, name)| name.clone())
        };
        let mut out = Vec::new();
        for (a, b, on) in schedule.graph().conflicting_systems().iter() {
            let mut columns: Vec<String> = on
                .iter()
                .filter(|id| ids.contains(*id))
                .filter_map(|id| world.components().get_name(*id).map(|n| n.to_string()))
                .collect();
            if columns.is_empty() {
                continue;
            }
            columns.sort();
            let mut pair = [name_of(*a), name_of(*b)];
            pair.sort();
            let [first, second] = pair;
            out.push(LockstepAmbiguity {
                first,
                second,
                on: columns,
            });
        }
        out.sort_by(|x, y| (&x.first, &x.second).cmp(&(&y.first, &y.second)));
        out
    });
    found.unwrap_or_default()
}

/// Panic, listing them, if the app's lockstep schedule (the one its [`DesyncHashPlugin`] records in)
/// has an unordered pair of systems on a registered column ([`lockstep_schedule_ambiguities`]). For
/// tests; a [`DesyncHashPlugin::lockstep`] plugin also runs it from [`App::finish_plugins`] in debug builds.
pub fn assert_lockstep_schedule_unambiguous(app: &mut App) {
    let Some(LockstepSchedule(schedule)) = app.world().get_resource::<LockstepSchedule>().copied() else {
        panic!("assert_lockstep_schedule_unambiguous: the app has no DesyncHashPlugin");
    };
    let found = lockstep_schedule_ambiguities(app.world_mut(), schedule);
    if !found.is_empty() {
        let list: Vec<String> = found.iter().map(ToString::to_string).collect();
        panic!(
            "lockstep schedule {schedule:?}: {} unordered system pair(s) on lockstep state (order them with \
             .before/.after/.chain): {}",
            found.len(),
            list.join("; ")
        );
    }
}

#[cfg(test)]
mod tests;
