// SPDX-License-Identifier: MPL-2.0
//! Editor events extensions and agents subscribe to, and startup entries (ADR-13288).
//!
//! The bus ([`EditorEventBus`], an edit-world resource) numbers every [`EditorEvent`] with one
//! sequence and hands each record once, in that order, to every extension handler registered
//! with [`super::ToolExtensionContext::register_event_handler`] and to every agent subscription
//! (`editor.events_subscribe` / `editor.events_poll`).
//!
//! Where events come from:
//!
//! - state the editor already holds is compared with what the bus saw last ([`observe`]): the open
//!   level (`level_closed` for the one that went, then `level_opened`), the level selection
//!   (`selection_changed`) and play-in-editor (`play_started`, `play_stopped`). The comparison
//!   runs before every emitted event, before every poll and once a frame, so a save that follows an
//!   open in the same frame still comes after its `level_opened`;
//! - edits on the undo history (`properties_changed`, ADR-16856): what was edited since the last
//!   event, one event per origin (the user and agents together, and each extension). A drag, a
//!   scrub or a slider makes no event while the pointer is held and one when it is released. An
//!   edit an extension's own code made is not handed to that extension's handlers; everyone else
//!   gets it. A preview that is never pushed on the history is not an edit;
//! - operations emit where they finish: a level save from File ▸ Save, Save all or the agent
//!   (`level_saved`, `crate::level_io::save_level_and_terrain` and `save_level_document`; autosave
//!   copies are not saves), an import (`asset_imported`, one per created file, from the background
//!   import worker and the synchronous imports), a document saved through its editor's save hook
//!   (`asset_saved`, `crate::doc_autosave::save_doc`), a Content Browser or agent move, rename,
//!   and its undo and redo (`asset_moved`), and a delete (`asset_deleted`).
//!
//! Extension handlers run in [`dispatch`] (the `Last` schedule of the editor extension plugin),
//! in id order per event; a handler that emits an event sees it later in the same dispatch. An
//! `Err` or a panic in a handler is logged and kept in the failures `editor.events_info` lists;
//! the next handler still runs. Agent subscriptions are bounded queues
//! ([`SUBSCRIPTION_CAPACITY`]): when a subscriber does not poll, the oldest records go and the
//! poll reports how many were dropped. At most [`MAX_SUBSCRIPTIONS`] stay open: a new one closes
//! the subscription polled longest ago, so an agent that reconnects without unsubscribing cannot
//! grow the bus. Handler records queue only once a dispatcher is installed ([`enable_dispatch`]),
//! so an editor without the extension plugin (safe mode) keeps no backlog nothing drains.
//!
//! Startup entries ([`StartupDesc`]) run once each, in id order, in the first dispatch after a
//! project is open (`crate::agent_ext::EditorProject` has a root), and again when another project
//! opens. A project's own scripts are extensions in its `extensions/` folder and register their
//! entries the same way.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_framework::extension::ExtensionRegistry;
use regia_framework::extension::registry::RegistrationKind;
use regia_scene::prelude::LevelId;
use serde_json::{Value, json};

use super::context::EditorExtensions;
use super::origin::with_extension;
use crate::command::{CommandTouch, UndoStack};

/// How many records an agent subscription keeps before the oldest go.
pub const SUBSCRIPTION_CAPACITY: usize = 1024;

/// How many agent subscriptions stay open; a new one past this closes the one polled longest ago.
pub const MAX_SUBSCRIPTIONS: usize = 32;

/// How many handler failures `editor.events_info` keeps.
const FAILURE_CAPACITY: usize = 64;

/// What happened in the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorEvent {
    /// A level became the open level. `path` is project-relative (`/`-separated) inside the
    /// project, `None` for an untitled level.
    LevelOpened {
        /// Where the level is stored.
        path: Option<String>,
    },
    /// The open level was written to its file by a save (not an autosave copy).
    LevelSaved {
        /// Where it was written.
        path: String,
    },
    /// The open level stopped being open (another level or a new one replaced it).
    LevelClosed {
        /// Where the level is stored, `None` for an untitled level.
        path: Option<String>,
    },
    /// An import created an asset.
    AssetImported {
        /// The project-relative path of the created file.
        path: String,
    },
    /// An asset document was saved by its editor.
    AssetSaved {
        /// The project-relative path of the saved file.
        path: String,
    },
    /// An asset was moved or renamed (an undo of a move is a move back).
    AssetMoved {
        /// Where it was.
        from: String,
        /// Where it is now.
        to: String,
    },
    /// An asset was deleted.
    AssetDeleted {
        /// The project-relative path it had.
        path: String,
    },
    /// The level selection changed.
    SelectionChanged {
        /// The selected entities, in selection order.
        entities: Vec<Entity>,
    },
    /// A play-in-editor session started.
    PlayStarted {
        /// `play` or `simulate`.
        kind: String,
    },
    /// The play-in-editor session ended.
    PlayStopped,
    /// Edits, an undo or a redo changed the level or an asset, and no pointer drag is going on.
    PropertiesChanged {
        /// The extension whose code made the edits (its own handlers do not get the event), `None`
        /// for the user and agents.
        extension: Option<String>,
        /// What was edited, each target once, in the order of the first edit.
        edits: Vec<CommandTouch>,
        /// Whether more was edited than `edits` lists: read everything again.
        truncated: bool,
    },
}

/// The kind of an [`EditorEvent`], what handlers and subscriptions filter on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EditorEventKind {
    /// [`EditorEvent::LevelOpened`].
    LevelOpened,
    /// [`EditorEvent::LevelSaved`].
    LevelSaved,
    /// [`EditorEvent::LevelClosed`].
    LevelClosed,
    /// [`EditorEvent::AssetImported`].
    AssetImported,
    /// [`EditorEvent::AssetSaved`].
    AssetSaved,
    /// [`EditorEvent::AssetMoved`].
    AssetMoved,
    /// [`EditorEvent::AssetDeleted`].
    AssetDeleted,
    /// [`EditorEvent::SelectionChanged`].
    SelectionChanged,
    /// [`EditorEvent::PlayStarted`].
    PlayStarted,
    /// [`EditorEvent::PlayStopped`].
    PlayStopped,
    /// [`EditorEvent::PropertiesChanged`].
    PropertiesChanged,
}

impl EditorEventKind {
    /// Every kind, in the order the book lists them.
    pub const ALL: [Self; 11] = [
        Self::LevelOpened,
        Self::LevelSaved,
        Self::LevelClosed,
        Self::AssetImported,
        Self::AssetSaved,
        Self::AssetMoved,
        Self::AssetDeleted,
        Self::SelectionChanged,
        Self::PlayStarted,
        Self::PlayStopped,
        Self::PropertiesChanged,
    ];

    /// The lowercase name the agent surface uses.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::LevelOpened => "level_opened",
            Self::LevelSaved => "level_saved",
            Self::LevelClosed => "level_closed",
            Self::AssetImported => "asset_imported",
            Self::AssetSaved => "asset_saved",
            Self::AssetMoved => "asset_moved",
            Self::AssetDeleted => "asset_deleted",
            Self::SelectionChanged => "selection_changed",
            Self::PlayStarted => "play_started",
            Self::PlayStopped => "play_stopped",
            Self::PropertiesChanged => "properties_changed",
        }
    }

    /// The kind named `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

impl EditorEvent {
    /// Its kind.
    #[must_use]
    pub fn kind(&self) -> EditorEventKind {
        match self {
            Self::LevelOpened { .. } => EditorEventKind::LevelOpened,
            Self::LevelSaved { .. } => EditorEventKind::LevelSaved,
            Self::LevelClosed { .. } => EditorEventKind::LevelClosed,
            Self::AssetImported { .. } => EditorEventKind::AssetImported,
            Self::AssetSaved { .. } => EditorEventKind::AssetSaved,
            Self::AssetMoved { .. } => EditorEventKind::AssetMoved,
            Self::AssetDeleted { .. } => EditorEventKind::AssetDeleted,
            Self::SelectionChanged { .. } => EditorEventKind::SelectionChanged,
            Self::PlayStarted { .. } => EditorEventKind::PlayStarted,
            Self::PlayStopped => EditorEventKind::PlayStopped,
            Self::PropertiesChanged { .. } => EditorEventKind::PropertiesChanged,
        }
    }

    /// The event's fields as the agent surface shows them (`data` of a polled record).
    #[must_use]
    pub fn data(&self) -> Value {
        match self {
            Self::LevelOpened { path } | Self::LevelClosed { path } => json!({ "path": path }),
            Self::LevelSaved { path }
            | Self::AssetImported { path }
            | Self::AssetSaved { path }
            | Self::AssetDeleted { path } => json!({ "path": path }),
            Self::AssetMoved { from, to } => json!({ "from": from, "to": to }),
            Self::SelectionChanged { entities } => {
                json!({ "entities": entities.iter().map(|e| e.to_bits()).collect::<Vec<_>>() })
            }
            Self::PlayStarted { kind } => json!({ "kind": kind }),
            Self::PlayStopped => json!({}),
            Self::PropertiesChanged {
                extension,
                edits,
                truncated,
            } => json!({ "extension": extension, "edits": edits, "truncated": truncated }),
        }
    }

    /// The extension that caused the event and is not told of it.
    fn origin(&self) -> Option<&str> {
        match self {
            Self::PropertiesChanged { extension, .. } => extension.as_deref(),
            _ => None,
        }
    }
}

/// One numbered event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorEventRecord {
    /// The bus sequence number, from 1, one per event.
    pub seq: u64,
    /// The event.
    pub event: EditorEvent,
}

impl EditorEventRecord {
    /// `{ seq, kind, data }`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({ "seq": self.seq, "kind": self.event.kind().name(), "data": self.event.data() })
    }
}

/// Handles one event; `Err` is logged and listed, the next handler still runs.
pub type EventRun = Arc<dyn Fn(&mut World, &EditorEventRecord) -> Result<(), String> + Send + Sync>;

/// An editor event handler an extension registers.
#[derive(Clone)]
pub struct EventHandlerDesc {
    /// `<ext>.<handler>`.
    pub id: String,
    /// The kinds it wants; empty means every kind.
    pub kinds: Vec<EditorEventKind>,
    /// The callback.
    pub run: EventRun,
}

impl EventHandlerDesc {
    /// A handler for every kind.
    pub fn new(id: impl Into<String>, run: EventRun) -> Self {
        Self {
            id: id.into(),
            kinds: Vec::new(),
            run,
        }
    }

    /// Whether it takes `kind`.
    #[must_use]
    pub fn takes(&self, kind: EditorEventKind) -> bool {
        self.kinds.is_empty() || self.kinds.contains(&kind)
    }
}

/// Runs once after a project opens; `Ok` is a status line, `Err` a failure message.
pub type StartupRun = Arc<dyn Fn(&mut World) -> Result<String, String> + Send + Sync>;

/// A startup entry an extension (or a project's own extension) registers.
#[derive(Clone)]
pub struct StartupDesc {
    /// `<ext>.<entry>`.
    pub id: String,
    /// A short name for the log and `editor.events_info`.
    pub title: String,
    /// The callback.
    pub run: StartupRun,
}

/// What one startup entry did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupOutcome {
    /// The entry id.
    pub id: String,
    /// Its owner.
    pub owner: String,
    /// The project it ran for.
    pub project: PathBuf,
    /// `Ok(status)` or `Err(message)` (a panic is `Err`).
    pub result: Result<String, String>,
}

/// A handler failure `editor.events_info` lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandlerFailure {
    /// The handler id.
    pub handler: String,
    /// The record it failed on.
    pub seq: u64,
    /// The message (a panic is `the handler panicked`).
    pub message: String,
}

#[derive(Debug, Default)]
struct Subscription {
    kinds: Vec<EditorEventKind>,
    queue: VecDeque<EditorEventRecord>,
    dropped: u64,
    /// The bus's `next_seq` when it was opened or last polled: the oldest goes first past
    /// [`MAX_SUBSCRIPTIONS`].
    touched: u64,
}

/// What the bus saw of the editor's state last ([`observe`]).
#[derive(Debug, Default)]
struct Seen {
    level: Option<(LevelId, Option<PathBuf>)>,
    level_path: Option<String>,
    selection: Vec<Entity>,
    play: Option<String>,
}

/// Paths import workers created, collected off the edit world and emitted by [`observe`].
pub type ImportInbox = Arc<Mutex<Vec<String>>>;

/// The editor event bus (an edit-world resource; [`emit`] creates it).
#[derive(Resource, Default)]
pub struct EditorEventBus {
    next_seq: u64,
    pending: VecDeque<EditorEventRecord>,
    subscriptions: BTreeMap<u64, Subscription>,
    next_subscription: u64,
    seen: Seen,
    imports: ImportInbox,
    startup_project: Option<PathBuf>,
    startup: Vec<StartupOutcome>,
    failures: VecDeque<HandlerFailure>,
    /// Whether [`dispatch`] runs (the extension plugin is installed): only then do records wait
    /// in `pending` for the handlers.
    dispatching: bool,
}

impl EditorEventBus {
    /// The inbox an import worker pushes created paths to (`crate::editor_jobs::spawn_import`).
    #[must_use]
    pub fn import_inbox(&self) -> ImportInbox {
        Arc::clone(&self.imports)
    }

    /// The last sequence number handed out (0 before the first event).
    #[must_use]
    pub fn last_seq(&self) -> u64 {
        self.next_seq
    }

    /// What the startup entries did for the open project.
    #[must_use]
    pub fn startup_outcomes(&self) -> &[StartupOutcome] {
        &self.startup
    }

    /// Recent handler failures, oldest first.
    pub fn failures(&self) -> impl Iterator<Item = &HandlerFailure> {
        self.failures.iter()
    }

    fn push(&mut self, event: EditorEvent) {
        self.next_seq += 1;
        let record = EditorEventRecord {
            seq: self.next_seq,
            event,
        };
        let kind = record.event.kind();
        for subscription in self.subscriptions.values_mut() {
            if !subscription.kinds.is_empty() && !subscription.kinds.contains(&kind) {
                continue;
            }
            if subscription.queue.len() >= SUBSCRIPTION_CAPACITY {
                subscription.queue.pop_front();
                subscription.dropped += 1;
            }
            subscription.queue.push_back(record.clone());
        }
        if self.dispatching {
            self.pending.push_back(record);
        }
    }

    /// Opens an agent subscription for `kinds` (empty: every kind) and answers its id. It gets the
    /// events from now on.
    /// Past [`MAX_SUBSCRIPTIONS`] the subscription polled longest ago closes first.
    pub fn subscribe(&mut self, kinds: Vec<EditorEventKind>) -> u64 {
        while self.subscriptions.len() >= MAX_SUBSCRIPTIONS {
            let Some(stalest) = self
                .subscriptions
                .iter()
                .min_by_key(|(id, sub)| (sub.touched, **id))
                .map(|(id, _)| *id)
            else {
                break;
            };
            self.subscriptions.remove(&stalest);
        }
        self.next_subscription += 1;
        self.subscriptions.insert(
            self.next_subscription,
            Subscription {
                kinds,
                touched: self.next_seq,
                ..Subscription::default()
            },
        );
        self.next_subscription
    }

    /// Takes up to `max` waiting records of `subscription`, oldest first, and how many were
    /// dropped since the last poll. `None` for an unknown subscription.
    pub fn poll(&mut self, subscription: u64, max: usize) -> Option<(Vec<EditorEventRecord>, u64)> {
        let sub = self.subscriptions.get_mut(&subscription)?;
        sub.touched = self.next_seq;
        let take = max.min(sub.queue.len());
        let records = sub.queue.drain(..take).collect();
        let dropped = std::mem::take(&mut sub.dropped);
        Some((records, dropped))
    }

    /// Closes `subscription`; `false` when there was none.
    pub fn unsubscribe(&mut self, subscription: u64) -> bool {
        self.subscriptions.remove(&subscription).is_some()
    }
}

/// `path` as events show it: project-relative with `/` inside the project, else as given.
#[must_use]
pub fn shown_path(world: &World, path: &Path) -> String {
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone());
    let relative = root
        .as_deref()
        .and_then(|root| path.strip_prefix(root).ok())
        .unwrap_or(path);
    relative.to_string_lossy().replace('\\', "/")
}

/// Marks the bus as drained by [`dispatch`] (the extension plugin calls this when it schedules
/// it): from now on records also wait for the extension handlers.
pub fn enable_dispatch(world: &mut World) {
    world
        .get_resource_or_insert_with(EditorEventBus::default)
        .dispatching = true;
}

/// Records `event` on the bus, after the state changes [`observe`] finds, so the order matches
/// what happened.
pub fn emit(world: &mut World, event: EditorEvent) {
    observe(world);
    world
        .get_resource_or_insert_with(EditorEventBus::default)
        .push(event);
}

/// Emits [`EditorEvent::LevelSaved`] for a level written to `path`.
pub fn level_saved(world: &mut World, path: &Path) {
    let path = shown_path(world, path);
    emit(world, EditorEvent::LevelSaved { path });
}

/// Emits [`EditorEvent::AssetDeleted`] for `rel`, a path under the project's `assets/` with or
/// without that prefix (the forms the delete calls take); the event shows `assets/<path>`.
pub fn asset_deleted(world: &mut World, rel: &str) {
    let rel = rel.replace('\\', "/");
    let relative = rel.strip_prefix("assets/").unwrap_or(&rel);
    let path = format!("assets/{relative}");
    emit(world, EditorEvent::AssetDeleted { path });
}

/// Emits [`EditorEvent::AssetImported`] for each project-relative path an import created.
pub fn assets_imported<S: AsRef<str>>(world: &mut World, paths: &[S]) {
    for path in paths {
        let path = path.as_ref().replace('\\', "/");
        emit(world, EditorEvent::AssetImported { path });
    }
}

/// Queues [`EditorEvent::AssetImported`] for each path an import created, from code that holds
/// only `&World` (the import runs that do not own the world mutably); [`observe`] emits them in
/// the queued order. Nothing is queued when no bus exists (nobody has subscribed or dispatched).
pub fn note_imported<S: AsRef<str>>(world: &World, paths: &[S]) {
    if let Some(bus) = world.get_resource::<EditorEventBus>() {
        push_imported(&bus.imports, paths);
    }
}

/// Appends `paths` to an import inbox (an import worker's copy of [`EditorEventBus::import_inbox`]).
pub fn push_imported<S: AsRef<str>>(inbox: &ImportInbox, paths: &[S]) {
    if let Ok(mut queued) = inbox.lock() {
        queued.extend(paths.iter().map(|p| p.as_ref().replace('\\', "/")));
    }
}

/// Whether the undo history holds edits to report now: none while the pointer is held, so a drag is
/// one event when it settles.
fn edits_settled(world: &World) -> bool {
    world
        .get_resource::<UndoStack>()
        .is_some_and(UndoStack::has_changes)
        && !crate::command::pointer_held(world)
}

/// Emits one [`EditorEvent::PropertiesChanged`] per origin of the settled edits, then compares the
/// open level, the selection and play state with what the bus saw last and emits what changed; also
/// emits the paths import workers created since the last call. Cheap: a few
/// resource reads and one selection comparison; unchanged state allocates nothing.
pub fn observe(world: &mut World) {
    if let Some(bus) = world.get_resource::<EditorEventBus>() {
        let same_level = match (
            world.get_resource::<crate::level_io::OpenLevel>(),
            bus.seen.level.as_ref(),
        ) {
            (Some(open), Some((id, path))) => open.id == *id && open.path.as_deref() == path.as_deref(),
            (None, None) => true,
            _ => false,
        };
        let same_selection = world
            .get_resource::<crate::selection::Selection>()
            .map_or(bus.seen.selection.is_empty(), |selection| {
                selection.entities() == bus.seen.selection.as_slice()
            });
        let same_play = world
            .get_resource::<crate::pie::PieStatus>()
            .and_then(|status| status.kind.map(|kind| kind.as_str()))
            == bus.seen.play.as_deref();
        if same_level
            && same_selection
            && same_play
            && !edits_settled(world)
            && bus.imports.lock().map(|inbox| inbox.is_empty()).unwrap_or(true)
        {
            return;
        }
    }
    let _span = tracing::info_span!("editor_event_observe").entered();
    let level = world
        .get_resource::<crate::level_io::OpenLevel>()
        .map(|open| (open.id, open.path.clone()));
    let level_path = level
        .as_ref()
        .and_then(|(_, path)| path.as_deref().map(|path| shown_path(world, path)));
    let selection: Vec<Entity> = world
        .get_resource::<crate::selection::Selection>()
        .map(|selection| selection.entities().to_vec())
        .unwrap_or_default();
    let play = world
        .get_resource::<crate::pie::PieStatus>()
        .and_then(|status| status.kind.map(|kind| kind.as_str().to_owned()));
    let edits = if edits_settled(world) {
        world
            .get_resource_mut::<UndoStack>()
            .map(|mut stack| stack.bypass_change_detection().take_changes())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut bus = world.get_resource_or_insert_with(EditorEventBus::default);
    for note in edits {
        bus.push(EditorEvent::PropertiesChanged {
            extension: note.origin.as_deref().map(str::to_owned),
            edits: note.touches,
            truncated: note.truncated,
        });
    }
    let imported: Vec<String> = bus
        .imports
        .lock()
        .map(|mut inbox| std::mem::take(&mut *inbox))
        .unwrap_or_default();
    if level != bus.seen.level {
        if bus.seen.level.take().is_some() {
            let path = bus.seen.level_path.take();
            bus.push(EditorEvent::LevelClosed { path });
        }
        if level.is_some() {
            bus.push(EditorEvent::LevelOpened {
                path: level_path.clone(),
            });
        }
        bus.seen.level = level;
        bus.seen.level_path = level_path;
    }
    if selection != bus.seen.selection {
        bus.seen.selection.clone_from(&selection);
        bus.push(EditorEvent::SelectionChanged { entities: selection });
    }
    if play != bus.seen.play {
        match &play {
            Some(kind) => bus.push(EditorEvent::PlayStarted { kind: kind.clone() }),
            None => bus.push(EditorEvent::PlayStopped),
        }
        bus.seen.play = play;
    }
    for path in imported {
        bus.push(EditorEvent::AssetImported { path });
    }
}

/// The live event handlers, `(owner, handler)` in id order.
#[must_use]
pub fn handlers(world: &World) -> Vec<(String, EventHandlerDesc)> {
    let (Some(editor), Some(registry)) = (
        world.get_resource::<EditorExtensions>(),
        world.get_resource::<ExtensionRegistry>(),
    ) else {
        return Vec::new();
    };
    editor
        .event_handlers
        .iter()
        .filter(|(name, (owner, _))| {
            registry.owner_of(RegistrationKind::EditorEventHandler, name) == Some(owner.as_str())
        })
        .map(|(_, (owner, handler))| (owner.clone(), handler.clone()))
        .collect()
}

/// The live startup entries, `(owner, entry)` in id order.
#[must_use]
pub fn startup_entries(world: &World) -> Vec<(String, StartupDesc)> {
    let (Some(editor), Some(registry)) = (
        world.get_resource::<EditorExtensions>(),
        world.get_resource::<ExtensionRegistry>(),
    ) else {
        return Vec::new();
    };
    editor
        .startup
        .iter()
        .filter(|(name, (owner, _))| {
            registry.owner_of(RegistrationKind::EditorStartup, name) == Some(owner.as_str())
        })
        .map(|(_, (owner, entry))| (owner.clone(), entry.clone()))
        .collect()
}

/// Most records one dispatch hands to handlers; the rest wait for the next frame (a handler that
/// emits on every event cannot hold the frame).
const DISPATCH_BUDGET: usize = 4096;

/// Once a frame: [`observe`], the startup entries when a project opened since the last run, then
/// every waiting record to the extension handlers that take its kind, except the handlers of the
/// extension that made the edit it reports.
pub fn dispatch(world: &mut World) {
    observe(world);
    run_startup(world);
    if world
        .get_resource::<EditorEventBus>()
        .is_none_or(|bus| bus.pending.is_empty())
    {
        return;
    }
    let _span = tracing::info_span!("editor_event_dispatch").entered();
    let handlers = handlers(world);
    if handlers.is_empty() {
        if let Some(mut bus) = world.get_resource_mut::<EditorEventBus>() {
            bus.pending.clear();
        }
        return;
    }
    for _ in 0..DISPATCH_BUDGET {
        let Some(record) = world
            .get_resource_mut::<EditorEventBus>()
            .and_then(|mut bus| bus.pending.pop_front())
        else {
            break;
        };
        let kind = record.event.kind();
        for (owner, handler) in handlers
            .iter()
            .filter(|(owner, handler)| handler.takes(kind) && record.event.origin() != Some(owner.as_str()))
        {
            let run = Arc::clone(&handler.run);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                with_extension(world, owner, |world| run(world, &record))
            }))
            .unwrap_or_else(|_| Err("the handler panicked".to_owned()));
            if let Err(message) = result {
                tracing::warn!(target: "regia_editor", "event handler {} on {}: {message}", handler.id, kind.name());
                let mut bus = world.get_resource_or_insert_with(EditorEventBus::default);
                if bus.failures.len() >= FAILURE_CAPACITY {
                    bus.failures.pop_front();
                }
                bus.failures.push_back(HandlerFailure {
                    handler: handler.id.clone(),
                    seq: record.seq,
                    message,
                });
            }
        }
    }
}

/// Runs the startup entries once for the open project (see the module docs).
fn run_startup(world: &mut World) {
    let Some(project) = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.as_ref())
    else {
        return;
    };
    if world
        .get_resource::<EditorEventBus>()
        .is_some_and(|bus| bus.startup_project.as_ref() == Some(project))
    {
        return;
    }
    let project = project.clone();
    let entries = startup_entries(world);
    {
        let mut bus = world.get_resource_or_insert_with(EditorEventBus::default);
        bus.startup_project = Some(project.clone());
        bus.startup.clear();
    }
    if entries.is_empty() {
        return;
    }
    let _span = tracing::info_span!("editor_startup_entries").entered();
    for (owner, entry) in entries {
        let run = Arc::clone(&entry.run);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_extension(world, &owner, |world| run(world))
        }))
        .unwrap_or_else(|_| Err("the startup entry panicked".to_owned()));
        match &result {
            Ok(status) => tracing::info!(target: "regia_editor", "startup {}: {status}", entry.id),
            Err(message) => tracing::warn!(target: "regia_editor", "startup {}: {message}", entry.id),
        }
        world
            .get_resource_or_insert_with(EditorEventBus::default)
            .startup
            .push(StartupOutcome {
                id: entry.id,
                owner,
                project: project.clone(),
                result,
            });
    }
}

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn bad_kind(name: &str) -> RpcError {
    RpcError::new(
        protocol::INVALID_PARAMS,
        "events_bad_kind",
        format!("`{name}` is not an editor event kind"),
        format!(
            "use one of: {}",
            EditorEventKind::ALL.map(EditorEventKind::name).join(", ")
        ),
    )
}

fn subscription_not_found(id: u64) -> RpcError {
    RpcError::new(
        protocol::NOT_FOUND,
        "events_subscription_not_found",
        format!("no editor event subscription {id}"),
        "open one with editor.events_subscribe",
    )
}

fn subscription_param(params: &Value, method: &str) -> Result<u64, RpcError> {
    params
        .get("subscription")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::invalid_params(format!("{method}: `subscription` (integer) is required")))
}

fn events_subscribe(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut kinds = Vec::new();
    match params.get("kinds") {
        None | Some(Value::Null) => {}
        Some(Value::Array(names)) => {
            for name in names {
                let name = name.as_str().ok_or_else(|| {
                    RpcError::invalid_params("editor.events_subscribe: `kinds` holds strings")
                })?;
                kinds.push(EditorEventKind::parse(name).ok_or_else(|| bad_kind(name))?);
            }
        }
        Some(_) => {
            return Err(RpcError::invalid_params(
                "editor.events_subscribe: `kinds` is an array of kind names",
            ));
        }
    }
    // What already happened is not this subscription's: settle it before the subscription opens.
    observe(world);
    // The bus stores "every kind" as an empty list; the answer names the kinds actually kept.
    let kept: &[EditorEventKind] = if kinds.is_empty() {
        &EditorEventKind::ALL
    } else {
        &kinds
    };
    let names: Vec<&str> = kept.iter().map(|kind| kind.name()).collect();
    let id = world
        .get_resource_or_insert_with(EditorEventBus::default)
        .subscribe(kinds);
    Ok(json!({ "subscription": id, "kinds": names }))
}

fn events_poll(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = subscription_param(params, "editor.events_poll")?;
    let max = match params.get("max") {
        None | Some(Value::Null) => SUBSCRIPTION_CAPACITY,
        Some(max) => max
            .as_u64()
            .map(|max| usize::try_from(max).unwrap_or(usize::MAX))
            .ok_or_else(|| RpcError::invalid_params("editor.events_poll: `max` is a non-negative integer"))?,
    };
    observe(world);
    let (records, dropped) = world
        .get_resource_or_insert_with(EditorEventBus::default)
        .poll(id, max)
        .ok_or_else(|| subscription_not_found(id))?;
    Ok(json!({
        "subscription": id,
        "events": records.iter().map(EditorEventRecord::to_json).collect::<Vec<_>>(),
        "dropped": dropped,
    }))
}

fn events_unsubscribe(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = subscription_param(params, "editor.events_unsubscribe")?;
    let removed = world
        .get_resource_mut::<EditorEventBus>()
        .is_some_and(|mut bus| bus.unsubscribe(id));
    if !removed {
        return Err(subscription_not_found(id));
    }
    Ok(json!({ "subscription": id, "removed": true }))
}

fn events_info(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let handlers: Vec<Value> = handlers(world)
        .into_iter()
        .map(|(owner, handler)| {
            json!({
                "id": handler.id,
                "kinds": handler.kinds.iter().map(|kind| kind.name()).collect::<Vec<_>>(),
                "owner": owner,
            })
        })
        .collect();
    let bus = world.get_resource::<EditorEventBus>();
    let outcomes = bus.map(EditorEventBus::startup_outcomes).unwrap_or_default();
    let startup: Vec<Value> = startup_entries(world)
        .into_iter()
        .map(|(owner, entry)| {
            let outcome = outcomes.iter().find(|outcome| outcome.id == entry.id);
            json!({
                "id": entry.id,
                "title": entry.title,
                "owner": owner,
                "ran": outcome.is_some(),
                "ok": outcome.map(|outcome| outcome.result.is_ok()),
                "message": outcome.map(|outcome| match &outcome.result {
                    Ok(text) | Err(text) => text.clone(),
                }),
            })
        })
        .collect();
    let failures: Vec<Value> = bus
        .into_iter()
        .flat_map(EditorEventBus::failures)
        .map(|failure| json!({ "handler": failure.handler, "seq": failure.seq, "message": failure.message }))
        .collect();
    Ok(json!({
        "kinds": EditorEventKind::ALL.map(EditorEventKind::name),
        "last_seq": bus.map_or(0, EditorEventBus::last_seq),
        "subscriptions": bus.map_or(0, |bus| bus.subscriptions.len()),
        "handlers": handlers,
        "startup": startup,
        "failures": failures,
    }))
}

/// The agent methods of the editor event bus, installed by `agent_ext::all_methods`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.events_subscribe",
                tool: "editor_events_subscribe",
                description: "Opens a subscription to editor events (level opened, saved, closed; asset imported, saved, moved, deleted; selection changed; play started, stopped; properties changed, once after a drag settles). It gets every event from now on, once each and in order; read them with editor.events_poll. Errors: events_bad_kind.",
                params: &[ParamSchema {
                    name: "kinds",
                    kind: "array",
                    required: false,
                    description: "Event kinds to keep (level_opened, level_saved, level_closed, asset_imported, asset_saved, asset_moved, asset_deleted, selection_changed, play_started, play_stopped, properties_changed); default: every kind.",
                }],
                result: "{ subscription, kinds: [string] }",
                mutating: false,
                permission: Permission::Read,
            },
            events_subscribe as Handler,
        ),
        (
            MethodSchema {
                name: "editor.events_poll",
                tool: "editor_events_poll",
                description: "Takes the waiting events of a subscription, oldest first, each { seq, kind, data } (data: path; from and to for asset_moved; entities for selection_changed; kind for play_started; extension, edits: [{ document, entity, guid, asset, property }] and truncated for properties_changed). A taken event is not answered again; dropped counts events lost because the subscription held 1024 unread. Errors: events_subscription_not_found.",
                params: &[
                    ParamSchema {
                        name: "subscription",
                        kind: "integer",
                        required: true,
                        description: "The id editor.events_subscribe answered.",
                    },
                    ParamSchema {
                        name: "max",
                        kind: "integer",
                        required: false,
                        description: "Take at most this many (default: all waiting).",
                    },
                ],
                result: "{ subscription, events: [{ seq, kind, data }], dropped }",
                mutating: false,
                permission: Permission::Read,
            },
            events_poll as Handler,
        ),
        (
            MethodSchema {
                name: "editor.events_unsubscribe",
                tool: "editor_events_unsubscribe",
                description: "Closes an editor event subscription. Errors: events_subscription_not_found.",
                params: &[ParamSchema {
                    name: "subscription",
                    kind: "integer",
                    required: true,
                    description: "The id editor.events_subscribe answered.",
                }],
                result: "{ subscription, removed }",
                mutating: false,
                permission: Permission::Read,
            },
            events_unsubscribe as Handler,
        ),
        (
            MethodSchema {
                name: "editor.events_info",
                tool: "editor_events_info",
                description: "The editor event kinds, the last sequence number, how many agent subscriptions are open, the extension event handlers (id, kinds, owner), the startup entries with what each did for the open project, and recent handler failures.",
                params: &[],
                result: "{ kinds: [string], last_seq, subscriptions, handlers: [{ id, kinds, owner }], startup: [{ id, title, owner, ran, ok, message }], failures: [{ handler, seq, message }] }",
                mutating: false,
                permission: Permission::Read,
            },
            events_info as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_round_trip_their_names() {
        for kind in EditorEventKind::ALL {
            assert_eq!(EditorEventKind::parse(kind.name()), Some(kind));
        }
        assert_eq!(EditorEventKind::parse("level_renamed"), None);
    }

    #[test]
    fn a_subscription_gets_each_event_once_in_order_and_counts_drops() {
        let mut bus = EditorEventBus::default();
        let all = bus.subscribe(Vec::new());
        let saves = bus.subscribe(vec![EditorEventKind::LevelSaved]);
        bus.push(EditorEvent::LevelSaved { path: "a".into() });
        bus.push(EditorEvent::PlayStopped);
        let (records, dropped) = bus.poll(all, usize::MAX).expect("subscribed");
        assert_eq!(records.iter().map(|r| r.seq).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(dropped, 0);
        assert!(bus.poll(all, usize::MAX).expect("subscribed").0.is_empty());
        let (records, _) = bus.poll(saves, usize::MAX).expect("subscribed");
        assert_eq!(records.len(), 1);
        for _ in 0..SUBSCRIPTION_CAPACITY + 3 {
            bus.push(EditorEvent::PlayStopped);
        }
        let (records, dropped) = bus.poll(all, usize::MAX).expect("subscribed");
        assert_eq!((records.len(), dropped), (SUBSCRIPTION_CAPACITY, 3));
        assert!(bus.unsubscribe(all));
        assert!(bus.poll(all, 1).is_none());
    }

    #[test]
    fn a_subscription_past_the_limit_closes_the_one_polled_longest_ago() {
        let mut bus = EditorEventBus::default();
        let first = bus.subscribe(Vec::new());
        let ids: Vec<u64> = (1..MAX_SUBSCRIPTIONS)
            .map(|_| bus.subscribe(Vec::new()))
            .collect();
        bus.push(EditorEvent::PlayStopped);
        // Polling the first one makes the second the stalest.
        assert!(bus.poll(first, 1).is_some());
        let newest = bus.subscribe(Vec::new());
        assert_eq!(bus.subscriptions.len(), MAX_SUBSCRIPTIONS);
        assert!(bus.poll(ids[0], 1).is_none(), "the stalest subscription closed");
        assert!(bus.poll(first, 1).is_some());
        assert!(bus.poll(newest, 1).is_some());
    }

    #[test]
    fn handler_records_wait_only_once_a_dispatcher_is_installed() {
        let mut world = World::new();
        let all = world
            .get_resource_or_insert_with(EditorEventBus::default)
            .subscribe(Vec::new());
        emit(&mut world, EditorEvent::PlayStopped);
        assert!(world.resource::<EditorEventBus>().pending.is_empty());
        enable_dispatch(&mut world);
        emit(&mut world, EditorEvent::PlayStopped);
        assert_eq!(world.resource::<EditorEventBus>().pending.len(), 1);
        let (records, _) = world
            .resource_mut::<EditorEventBus>()
            .poll(all, usize::MAX)
            .expect("subscribed");
        assert_eq!(records.len(), 2, "agent subscriptions hear events either way");
    }

    #[test]
    fn observe_reports_level_selection_and_play_changes_once() {
        let mut world = World::new();
        enable_dispatch(&mut world);
        world.init_resource::<crate::selection::Selection>();
        observe(&mut world);
        assert!(world.resource::<EditorEventBus>().pending.is_empty());
        let id = LevelId(regia_core::id::Guid::new_random());
        world.insert_resource(crate::level_io::OpenLevel {
            id,
            path: Some(PathBuf::from("assets/a.level.ron")),
        });
        world.insert_resource(crate::pie::PieStatus {
            kind: Some(crate::pie::PlayKind::Play),
            ..Default::default()
        });
        observe(&mut world);
        observe(&mut world);
        let kinds: Vec<&str> = world
            .resource::<EditorEventBus>()
            .pending
            .iter()
            .map(|r| r.event.kind().name())
            .collect();
        assert_eq!(kinds, ["level_opened", "play_started"]);
    }
}
