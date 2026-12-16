// SPDX-License-Identifier: MPL-2.0
//! A lock the scene-query and character paths can push into without a mutable recorder.
//!
//! Those paths already hold the physics world immutably. The recorder itself stays mutable only on
//! the capture system. While the matching channel is off, a push is one atomic load and allocates
//! nothing.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use regia_app::prelude::*;
use tracing::debug_span;

use super::{CharacterRecord, PhysicsRecorder, QueryRecord, RecordChannels, UserDrawRecord};

/// Queued scene queries, character moves and user draws waiting for the capture system.
#[derive(Resource)]
pub struct CaptureInbox {
    queries_on: AtomicBool,
    characters_on: AtomicBool,
    user_on: AtomicBool,
    any_on: AtomicBool,
    dirty: AtomicBool,
    queues: Mutex<Queues>,
}

struct Queues {
    queries: Vec<QueryRecord>,
    characters: Vec<CharacterRecord>,
    user: Vec<UserDrawRecord>,
}

impl Default for CaptureInbox {
    fn default() -> Self {
        Self {
            queries_on: AtomicBool::new(false),
            characters_on: AtomicBool::new(false),
            user_on: AtomicBool::new(false),
            any_on: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            queues: Mutex::new(Queues {
                queries: Vec::new(),
                characters: Vec::new(),
                user: Vec::new(),
            }),
        }
    }
}

impl std::fmt::Debug for CaptureInbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let queues = self.queues.lock().unwrap_or_else(|p| p.into_inner());
        f.debug_struct("CaptureInbox")
            .field("queries_on", &self.queries_on.load(Ordering::Relaxed))
            .field("characters_on", &self.characters_on.load(Ordering::Relaxed))
            .field("user_on", &self.user_on.load(Ordering::Relaxed))
            .field("queued_queries", &queues.queries.len())
            .field("queued_characters", &queues.characters.len())
            .field("queued_user", &queues.user.len())
            .finish()
    }
}

impl CaptureInbox {
    /// Whether a scene query would be kept. One atomic load; the caller builds the record only
    /// when this is true.
    #[must_use]
    pub fn queries_armed(&self) -> bool {
        self.queries_on.load(Ordering::Relaxed)
    }

    /// Whether a character move would be kept.
    #[must_use]
    pub fn characters_armed(&self) -> bool {
        self.characters_on.load(Ordering::Relaxed)
    }

    /// Whether a user draw pushed through the inbox would be kept.
    #[must_use]
    pub fn user_armed(&self) -> bool {
        self.user_on.load(Ordering::Relaxed)
    }

    /// Recording with any pushed channel on, or a queue the capture system has not drained.
    #[must_use]
    pub fn is_hot(&self) -> bool {
        self.any_on.load(Ordering::Relaxed) || self.dirty.load(Ordering::Relaxed)
    }

    /// Copies the recorder's channel flags. `recording` is false once the capture has stopped,
    /// which disarms every push.
    pub fn sync_armed_flags(&self, recording: bool, channels: RecordChannels) {
        self.queries_on
            .store(recording && channels.queries, Ordering::Relaxed);
        self.characters_on
            .store(recording && channels.characters, Ordering::Relaxed);
        self.user_on.store(recording && channels.user, Ordering::Relaxed);
        let any = recording && (channels.queries || channels.characters || channels.user);
        self.any_on.store(any, Ordering::Relaxed);
    }

    /// Queues a scene query. Does nothing (and the caller should not have built `record`) when
    /// [`Self::queries_armed`] is false.
    pub fn push_query(&self, record: QueryRecord) {
        if !self.queries_armed() {
            return;
        }
        let mut queues = self.queues.lock().unwrap_or_else(|p| p.into_inner());
        queues.queries.push(record);
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Queues a character move. The record is [`Copy`](std::marker::Copy), so building it while
    /// the channel is off does not allocate; this still returns before the lock in that case.
    pub fn push_character(&self, record: CharacterRecord) {
        if !self.characters_armed() {
            return;
        }
        let mut queues = self.queues.lock().unwrap_or_else(|p| p.into_inner());
        queues.characters.push(record);
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Queues a user draw.
    pub fn push_user(&self, record: UserDrawRecord) {
        if !self.user_armed() {
            return;
        }
        let mut queues = self.queues.lock().unwrap_or_else(|p| p.into_inner());
        queues.user.push(record);
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Takes the queued records and clears the dirty flag under the same lock, so a push that
    /// was waiting on the lock marks the inbox dirty again.
    pub fn take(&self) -> (Vec<QueryRecord>, Vec<CharacterRecord>, Vec<UserDrawRecord>) {
        let mut queues = self.queues.lock().unwrap_or_else(|p| p.into_inner());
        self.dirty.store(false, Ordering::Relaxed);
        (
            std::mem::take(&mut queues.queries),
            std::mem::take(&mut queues.characters),
            std::mem::take(&mut queues.user),
        )
    }
}

/// Moves queued records into the recorder, then refreshes the armed flags from its state.
pub fn sync_inbox(mut recorder: ResMut<PhysicsRecorder>, inbox: Res<CaptureInbox>) {
    let _span = debug_span!(target: "regia_physics", "physics_record_inbox").entered();
    let (queries, characters, user) = inbox.take();
    recorder.take_pushed(queries, characters, user);
    let recording = recorder.is_recording();
    let channels = recorder.capture().map(|c| c.channels).unwrap_or_default();
    inbox.sync_armed_flags(recording, channels);
}

/// Runs while a capture is recording or the inbox still holds records from the last one.
#[must_use]
pub fn inbox_live(recorder: Option<Res<PhysicsRecorder>>, inbox: Option<Res<CaptureInbox>>) -> bool {
    recorder.as_ref().is_some_and(|r| r.is_recording()) || inbox.as_ref().is_some_and(|i| i.is_hot())
}

/// Drains the inbox into the recorder on this world. A world without either resource is unchanged.
pub fn drain_into(world: &mut World) {
    let Some((queries, characters, user)) = world.get_resource::<CaptureInbox>().map(|inbox| inbox.take())
    else {
        return;
    };
    if let Some(mut recorder) = world.get_resource_mut::<PhysicsRecorder>() {
        recorder.take_pushed(queries, characters, user);
    }
}
