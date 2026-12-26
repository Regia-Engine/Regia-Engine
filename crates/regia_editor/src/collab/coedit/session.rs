// SPDX-License-Identifier: MPL-2.0
//! The presence-session hook (spec 127 § 3): a co-editing session is the presence session plus
//! an edit channel, with no separate join flow.
//!
//! - Hosting: the first presence tick of a host opens the edit channel's TCP listener on the
//!   presence address (same IP and port number; presence is UDP). A port that cannot be bound ends
//!   the session with `collab_no_edit_channel`: there is no presence-only co-editing.
//! - Joining: once the presence join is accepted, the participant connects to the host's edit
//!   channel and sends `hello` with the accepted join's nonce; an unreachable channel ends the
//!   join with `collab_no_edit_channel`, and a channel the host closes (refused binding, host
//!   left, silence) ends the presence session with the channel's code.
//! - Every presence tick pumps the channel once (one pump step = one tick, ten per second). The
//!   host checks `hello` against the live presence admission table.
//! - Leaving, host loss and presence timeouts close the channel; committed work stays.
//!
//! Local edits that do not come through the channel are caught here once they settle (one quiet
//! tick after the last change, so a drag or a scrub is caught once, at its end):
//!
//! - An edit with a request plan ([`package`](super::package): property edits such as an
//!   Inspector field, a gizmo drag or a visibility toggle, and structural edits such as an Outliner
//!   drag and drop, a create or delete menu item, an added or removed component) is packaged: the
//!   local entry is undone and the edit goes out as GUID-addressed requests valued as the world
//!   held them (§ 6.4: one request per field at gesture end; intermediate values never leave).
//!   The host commits them at once; a participant's land with their commits.
//! - Anything else (a prefab spawn, a spawn of several records, an undo or redo, an edit a commit
//!   landed on before it settled) is not packaged: the host pushes the whole level to every
//!   participant as a snapshot; a participant, which is not the committer, puts the change back by
//!   resyncing from the host's snapshot. Both are counted (`unreplicated_edits`).
//!
//! Nothing diverges silently.
//!
//! The in-process presence transport of the presence tests has no edit channel: only a real UDP
//! presence socket opens one.

use std::net::SocketAddr;

use regia_core::id::Guid;
use regia_ecs::prelude::*;
use regia_scene::prelude::LevelId;
use serde_json::Value;

use super::super::transport::Transport;
use super::super::{Admission, Role, Session};
use super::client::EditClient;
use super::ecs::EcsEditWorld;
use super::frame::{Document, EditCommand, RequestId};
use super::host::{EditHost, command_from_request};
use super::link::{ClientLink, HostLink};
use super::{AdmissionList, AdmissionRow, AdmissionState, CoeditSession, NO_EDIT_CHANNEL};
use crate::command::UndoStack;

/// The presence host's participant id (the presence wave assigns 1 to the host).
pub const HOST_PARTICIPANT: u64 = 1;

enum Link {
    Host(HostLink),
    Client(ClientLink),
}

/// The sockets and pump counter behind a [`CoeditSession`].
#[derive(Resource)]
pub struct Pump {
    link: Link,
    step: u64,
}

impl Pump {
    pub(in crate::collab) fn trust_status(&self) -> (Option<String>, Option<&'static str>) {
        match &self.link {
            Link::Host(host) => (Some(host.fingerprint()), None),
            Link::Client(client) => (
                client.fingerprint(),
                Some(if client.pinned() { "pinned" } else { "unpinned" }),
            ),
        }
    }

    /// Pump steps run so far.
    #[must_use]
    pub fn step(&self) -> u64 {
        self.step
    }
}

/// Watches the edit world's undo state and open level for changes made outside the edit channel.
#[derive(Resource, Default)]
pub struct LocalState {
    seen: u64,
    seen_level: Option<LevelId>,
    changed: bool,
    /// A commit landed while a local change was still settling: the change is not the top entry
    /// alone any more, so it is not packaged.
    mixed: bool,
    /// Changes that could not be packaged (host: snapshots pushed; participant: changes put back).
    pub caught: u64,
    /// Settled property edits sent as `editor.set_property` requests.
    pub packaged: u64,
}

fn state_id(world: &World) -> u64 {
    world.get_resource::<UndoStack>().map_or(0, UndoStack::state_id)
}

fn open_level_id(world: &World) -> Option<LevelId> {
    world
        .get_resource::<crate::level_io::OpenLevel>()
        .map(|open| open.id)
}

/// Records the current undo state and open level as the channel's own. Called when the session
/// opens, when the host pushes a snapshot, and at the end of a pump, so a snapshot that restored
/// `OpenLevel` is the level the next pump compares.
pub fn mark_seen(world: &mut World) {
    let state = state_id(world);
    let level = open_level_id(world);
    if let Some(mut local) = world.get_resource_mut::<LocalState>() {
        local.seen = state;
        local.seen_level = level;
    }
}

/// Records the undo state as coming through the channel. Does not record the open level: a level
/// switch in the same frame is still outside the channel, and the next pump compares it.
pub(super) fn mark_seen_edit(world: &mut World) {
    let state = state_id(world);
    if let Some(mut local) = world.get_resource_mut::<LocalState>() {
        local.seen = state;
    }
}

/// If the host's open level (or project) changed in a live session, updates `host`'s document,
/// pushes a snapshot of the new level to every participant, clears any pending settle flag and
/// counts the outside change. Returns `true` when the document changed.
pub(super) fn sync_host_document(world: &mut World, host: &mut EditHost) -> bool {
    if !world.contains_resource::<LocalState>() {
        return false;
    }
    let current = document(world);
    if current == *host.document() {
        return false;
    }
    host.set_document(current);
    host.push_snapshot(&mut EcsEditWorld(world));
    if let Some(mut local) = world.get_resource_mut::<LocalState>() {
        local.changed = false;
        local.mixed = false;
        local.caught += 1;
    }
    mark_seen(world);
    true
}

/// Whether the participant's open level changed outside the channel (even if `UndoStack::state_id`
/// stayed 0 across the reset). Clears any pending settle flag when it did.
fn local_level_changed(world: &mut World) -> bool {
    let level = open_level_id(world);
    let state = state_id(world);
    let Some(mut local) = world.get_resource_mut::<LocalState>() else {
        return false;
    };
    if level != local.seen_level {
        local.seen_level = level;
        local.seen = state;
        local.changed = false;
        local.mixed = false;
        true
    } else {
        false
    }
}

/// Whether a change made outside the channel has settled and should be handled now, and whether
/// a commit landed on it while it settled. A change seen this tick waits for one quiet tick (a
/// drag or a scrub is handled once, at its end).
fn settled_outside_change(world: &mut World) -> Option<bool> {
    let state = state_id(world);
    let mut local = world.get_resource_mut::<LocalState>()?;
    if state != local.seen {
        local.seen = state;
        local.changed = true;
        None
    } else if local.changed {
        local.changed = false;
        Some(std::mem::take(&mut local.mixed))
    } else {
        None
    }
}

/// Marks a pending local change as mixed when the pump that just ran applied commits.
fn note_commits(world: &mut World, before: u64, after: u64) {
    if let Some(mut local) = world.get_resource_mut::<LocalState>()
        && local.changed
        && after != before
    {
        local.mixed = true;
    }
}

fn count(world: &mut World, packaged: bool) {
    if let Some(mut local) = world.get_resource_mut::<LocalState>() {
        if packaged {
            local.packaged += 1;
        } else {
            local.caught += 1;
        }
    }
}

/// The settled local edit as checked channel requests `(method, params, decoded command)` in
/// apply order ([`package::plan`](super::package::plan)). `None` when the edit has no plan or a
/// request would not decode; checked before anything is undone.
fn requests(world: &World) -> Option<Vec<(&'static str, Value, EditCommand)>> {
    super::package::plan(world)?
        .into_iter()
        .map(|(method, params)| {
            let command = command_from_request(method, &params, Guid::new_random).ok()?;
            Some((method, params, command))
        })
        .collect()
}

/// The host: undoes its own settled edit and commits it again through the pipeline as requests
/// (one commit each, sent to every participant). `false` when the edit has no plan or a request
/// was refused; the caller then pushes a snapshot.
fn host_package(world: &mut World, host: &mut EditHost) -> bool {
    let Some(requests) = requests(world) else {
        return false;
    };
    if !crate::command::undo_world(world) {
        return false;
    }
    for (method, params, command) in requests {
        let request = host.local_request(RequestId::new_random(), method, params, command.touched());
        if host
            .submit_local(request, &mut EcsEditWorld(world))
            .code
            .is_some()
        {
            return false;
        }
    }
    true
}

/// A participant: undoes its own settled edit (it is not the committer) and sends it as
/// requests; they land with their commits. `false` when the edit has no plan; the caller then
/// puts it back from a snapshot.
fn client_package(world: &mut World, client: &mut EditClient) -> bool {
    let Some(requests) = requests(world) else {
        return false;
    };
    if !crate::command::undo_world(world) {
        return false;
    }
    client.submit_package(requests);
    true
}

/// The session document: the project directory's name and the open level's id.
fn document(world: &World) -> Document {
    let project = world
        .get_resource::<regia_agent::AgentSettings>()
        .and_then(|s| s.project_dir.as_ref())
        .and_then(|dir| dir.file_name())
        .map(|name| name.to_string_lossy().chars().take(64).collect::<String>())
        .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
        .unwrap_or_else(|| "project".into());
    let level = world
        .get_resource::<crate::level_io::OpenLevel>()
        .map_or_else(|| "level".into(), |open| open.id.to_string());
    Document { project, level }
}

/// The presence admission table as the edit channel's `hello` check reads it.
fn admissions(presence: &Session) -> AdmissionList {
    match &presence.role {
        Role::Host(h) => AdmissionList(
            h.peers
                .iter()
                .map(|(endpoint, peer)| {
                    (
                        peer.nonce,
                        AdmissionRow {
                            endpoint: *endpoint,
                            state: match peer.admission {
                                Admission::Pending => AdmissionState::Pending,
                                Admission::Accepted => AdmissionState::Accepted,
                                Admission::Rejected => AdmissionState::Rejected,
                            },
                            participant: peer.participant.id,
                        },
                    )
                })
                .collect(),
        ),
        _ => AdmissionList::default(),
    }
}

/// Ends the edit channel (if any): a host's channels close `collab_host_left`; the world keeps
/// every committed edit.
pub fn teardown(world: &mut World) {
    let pump = world.remove_resource::<Pump>();
    let session = world.remove_resource::<CoeditSession>();
    world.remove_resource::<LocalState>();
    if let Some(CoeditSession::Host { mut host, .. }) = session {
        if host.export
            && let Some(project) = super::agent::project_root(world)
            && let Err(error) = super::agent::write_log(&host, &project)
        {
            tracing::warn!(target: "regia_editor", "Session log export failed: {}", error.message);
        }
        if let Some(Pump {
            link: Link::Host(mut link),
            ..
        }) = pump
        {
            link.end(&mut host);
        }
    }
}

/// Ends the presence session because its edit channel cannot run.
fn end_presence(world: &mut World, presence: &mut Session, code: &str) {
    teardown(world);
    presence.leave();
    presence.error = Some(code.into());
}

/// One edit-channel pump, run right after the presence update of the same tick (`tick_at`).
pub(in crate::collab) fn pump(world: &mut World, presence: &mut Session) {
    let real = matches!(presence.transport, Some(Transport::Udp(_)));
    if matches!(presence.role, Role::Off) || !real {
        if world.contains_resource::<Pump>() {
            teardown(world);
        }
        return;
    }
    let _span = tracing::info_span!(target: "regia_editor", "coedit::session_pump").entered();
    if !world.contains_resource::<Pump>() && !open(world, presence) {
        return;
    }
    let Some(mut pump) = world.remove_resource::<Pump>() else {
        return;
    };
    let Some(mut session) = world.remove_resource::<CoeditSession>() else {
        return;
    };
    pump.step += 1;
    let mut closed = None;
    let (mut before, mut after) = (0, 0);
    match (&mut pump.link, &mut session) {
        (Link::Host(link), CoeditSession::Host { host, .. }) => {
            if let Role::Host(h) = &presence.role {
                host.set_name(HOST_PARTICIPANT, &h.own.name);
                for peer in h.peers.values().filter(|p| p.admission == Admission::Accepted) {
                    host.set_name(peer.participant.id, &peer.participant.name);
                }
            }
            if !sync_host_document(world, host)
                && let Some(mixed) = settled_outside_change(world)
            {
                let packaged = !mixed && host_package(world, host);
                if !packaged {
                    host.push_snapshot(&mut EcsEditWorld(world));
                }
                count(world, packaged);
            }
            let table = admissions(presence);
            before = host.sequence();
            link.pump(host, pump.step, &table, &mut EcsEditWorld(world));
            after = host.sequence();
        }
        (Link::Client(link), CoeditSession::Client { client, .. }) => {
            if let Role::Client(c) = &presence.role {
                for p in &c.roster {
                    client.set_name(p.id, &p.name);
                }
            }
            if local_level_changed(world) {
                client.revert_local_edits();
                count(world, false);
            } else if let Some(mixed) = settled_outside_change(world) {
                let packaged = !mixed && client_package(world, client);
                if !packaged {
                    client.revert_local_edits();
                }
                count(world, packaged);
            }
            before = client.sequence();
            link.pump(client, pump.step, &mut EcsEditWorld(world));
            after = client.sequence();
            closed = client.closed().map(str::to_owned);
        }
        _ => closed = Some(NO_EDIT_CHANNEL.to_owned()),
    }
    note_commits(world, before, after);
    world.insert_resource(session);
    world.insert_resource(pump);
    mark_seen(world);
    if let Some(code) = closed {
        end_presence(world, presence, &code);
    }
}

/// Opens the edit channel right after `editor.collab_host` when port 0 already reserved the TCP
/// listener, so host-only co-editing methods (`editor.collab_edit_scope`, `editor.collab_export_log`)
/// work immediately without waiting for the first presence tick.
pub(in crate::collab) fn open_host_if_reserved(world: &mut World) {
    let has_reserved = world
        .get_resource::<Session>()
        .is_some_and(|s| matches!(s.role, Role::Host(_)) && s.edit_listener.is_some());
    if !has_reserved || world.contains_resource::<Pump>() {
        return;
    }
    world.resource_scope(|world, mut presence: Mut<Session>| {
        let _ = open(world, &mut presence);
    });
}

/// Opens the edit channel for a presence host (at once) or an accepted participant. `false` while
/// there is nothing to open yet, or when the session had to end.
fn open(world: &mut World, presence: &mut Session) -> bool {
    let Some(local) = presence.transport.as_ref().and_then(|t| t.address().ok()) else {
        return false;
    };
    // Taken before the role match so the listener move does not overlap that borrow.
    let reserved = presence.edit_listener.take();
    let project = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone());
    match &presence.role {
        Role::Host(h) => {
            // The edit epoch follows the presence epoch (its low 64 bits; never 0, which `hello` uses
            // for "no earlier world").
            let epoch = u64::try_from(h.epoch.as_u128() & u128::from(u64::MAX))
                .unwrap_or(1)
                .max(1);
            let bound = match reserved {
                Some(listener) => Ok(listener),
                None => std::net::TcpListener::bind(local),
            };
            let bound = bound.and_then(|listener| {
                let identity = super::noise::identity(project.as_deref())?;
                HostLink::with_identity(listener, identity)
            });
            match bound {
                Ok(link) => {
                    let address = link.address().unwrap_or(local);
                    let mut host = EditHost::new(epoch, HOST_PARTICIPANT, document(world));
                    host.assets = super::assets::AssetReplicator::for_project(project.as_deref());
                    world.insert_resource(CoeditSession::Host { host, address });
                    world.insert_resource(Pump {
                        link: Link::Host(link),
                        step: 0,
                    });
                }
                Err(error) => {
                    tracing::warn!(target: "regia_editor", "coedit: the edit channel cannot listen on {local}: {error}");
                    end_presence(world, presence, NO_EDIT_CHANNEL);
                    return false;
                }
            }
        }
        Role::Client(c) => {
            // Accepted: the presence snapshot named this participant.
            if c.id.is_none() || c.epoch.is_none() {
                return false;
            }
            let host_address: SocketAddr = c.host;
            let nonce = c.nonce;
            match ClientLink::connect_project(host_address, project) {
                Ok(link) => {
                    let mut client = EditClient::new(nonce, None);
                    client.set_local_document(document(world));
                    world.insert_resource(CoeditSession::Client {
                        client,
                        address: host_address,
                    });
                    world.insert_resource(Pump {
                        link: Link::Client(link),
                        step: 0,
                    });
                }
                Err(code) => {
                    end_presence(world, presence, code);
                    return false;
                }
            }
        }
        Role::Off => return false,
    }
    world.insert_resource(LocalState::default());
    mark_seen(world);
    true
}
