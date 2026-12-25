// SPDX-License-Identifier: MPL-2.0
//! Opt-in ECS adapter for the successor journal and authenticated host handoff (SP-47,
//! ADR-10603). Insert [`crate::link::migration::NetLinkMigration`] next to
//! [`crate::link::NetLink`]. Every registered replicated component is captured, including owner-only and irrelevant entities; ordinary client
//! replication is never used as a promotion snapshot.
//!
//! The host records exact codec values at each fixed tick. Successors keep a separate shadow;
//! the live client world is replaced only when the existing handoff core commits a promotion.
//! A game must register every piece of simulation state it needs after migration. Rendering,
//! sockets and per-connection baselines are rebuilt locally.

mod routes;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use regia_ecs::prelude::*;

use super::{LinkEnd, LinkSocket, NetLink, Rejoin, lock_mut};
use crate::bridge::NetFrame;
use crate::connection::{Channel, StreamId};
use crate::handoff::{
    HandoffAction, HandoffClient, HandoffConfig, HandoffEvent, HandoffHost, HandoffStatus, HostLink,
    PromotionPlan,
};
use crate::migration::{JournalConfig, JournalHost, JournalStatus, JournalSuccessor, ShadowWorld};
use crate::model::{LocalPeer, NetMode, NetTick, PeerId};
use crate::payload::NetGame;
use crate::replication::migration_snapshot::{MigrationTypes, Snapshot};

pub use crate::replication::migration_snapshot::{register_migration_component, register_migration_resource};
use crate::runtime::{NetNode, ensure_resources};
use crate::socket::UdpTransport;
use crate::status::NetAgentState;

/// Opens a socket on a requested address: an ephemeral client socket, or the successor's
/// announced listen address. A custom datagram transport supplies this for both paths.
pub type MigrationSocketBinder = Arc<dyn Fn(SocketAddr) -> std::io::Result<LinkSocket> + Send + Sync>;

/// Per-app host-migration settings. This is runtime configuration, not a saved content format.
#[derive(Debug, Clone)]
pub struct MigrationConfig {
    /// Address at which this client can become a host. Clients must choose a nonzero port;
    /// direct migration advertises the address the original host observed. With a relay,
    /// this socket is reserved and announced through its join code.
    pub listen_addr: SocketAddr,
    /// Successor count, budget and full-state cadence.
    pub journal: JournalConfig,
    /// Host-loss, successor timeout and quorum policy.
    pub handoff: HandoffConfig,
}

impl Default for MigrationConfig {
    fn default() -> Self {
        Self {
            listen_addr: ([0, 0, 0, 0], 0).into(),
            journal: JournalConfig::default(),
            handoff: HandoffConfig::default(),
        }
    }
}

struct Endpoint {
    end: super::SharedEnd,
    world: World,
    armed_clock: Option<(u64, u64, u32)>,
}

impl Endpoint {
    fn new(mut end: Box<dyn LinkEnd>, world: &World) -> Self {
        end.prepare_protocol(world);
        let mut scratch = World::new();
        scratch.insert_resource(NetMode::Client);
        ensure_resources(&mut scratch);
        Self {
            end: std::sync::Arc::new(Mutex::new(end)),
            world: scratch,
            armed_clock: None,
        }
    }
    fn receive(&mut self, now: u64) -> Vec<super::LinkEvent> {
        let mut events = Vec::new();
        lock_mut(&mut self.end).receive(&mut self.world, now, &mut events);
        events
    }
    fn flush(&mut self, now: u64) {
        lock_mut(&mut self.end).flush(&mut self.world, now);
    }
}

/// The journal and handoff adapter of one [`NetLink`]. Insert on the host and every client
/// before the link runs. It publishes automatically through `net.migration` under the link's
/// label and keeps the game's [`crate::link::LinkEvent`] queue intact.
#[derive(Resource)]
pub struct NetLinkMigration {
    config: MigrationConfig,
    requested_listen_addr: SocketAddr,
    routes: routes::Routes,
    generation: Option<u64>,
    binder: MigrationSocketBinder,
    host: Option<JournalHost>,
    host_handoff: Option<HandoffHost>,
    previous: Option<Snapshot>,
    successor: JournalSuccessor<Snapshot>,
    client: HandoffClient,
    pending_announcement: Option<Vec<u8>>,
    armed: Option<Endpoint>,
    plan: Option<PromotionPlan>,
    attempt: Option<Endpoint>,
    next_resume: Option<super::ResumePlan>,
    host_open: Option<super::ClientOpener>,
    promotion_retry: Option<(u64, u64)>,
    last_capture: Option<u64>,
    events: std::collections::VecDeque<HandoffEvent>,
    refusal: Option<String>,
    refused: u64,
}

impl std::fmt::Debug for NetLinkMigration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetLinkMigration")
            .field("journal", &self.journal_status())
            .field("handoff", &self.handoff_status())
            .finish_non_exhaustive()
    }
}

impl NetLinkMigration {
    /// Uses UDP sockets for successor hosting and reconnect attempts.
    pub fn new(config: MigrationConfig) -> Self {
        Self::with_binder(config, Arc::new(|addr| Ok(Box::new(UdpTransport::bind(addr)?))))
    }

    /// Uses the same caller-supplied datagram transport for hosting and reconnects. The binder
    /// must honor the requested listen port, and allocate a fresh port when it is zero.
    pub fn with_binder(config: MigrationConfig, binder: MigrationSocketBinder) -> Self {
        let client = HandoffClient::new(config.handoff).with_port(config.listen_addr.port());
        let requested_listen_addr = config.listen_addr;
        Self {
            config,
            requested_listen_addr,
            routes: routes::Routes::default(),
            generation: None,
            binder,
            host: None,
            host_handoff: None,
            previous: None,
            successor: JournalSuccessor::new(Snapshot::default()),
            client,
            pending_announcement: None,
            armed: None,
            plan: None,
            attempt: None,
            next_resume: None,
            host_open: None,
            promotion_retry: None,
            last_capture: None,
            events: Default::default(),
            refusal: None,
            refused: 0,
        }
    }

    /// Reserves each appointed successor's future game socket with this relay. Its registrar
    /// stays alive through promotion; resume attempts use ICE checks and relay fallback.
    /// The listen port must be nonzero, as for direct migration.
    pub fn with_relay(mut self, relay: SocketAddr) -> Self {
        if self.routes.relay != Some(relay) {
            self.routes.disarm();
            self.routes.relay = Some(relay);
        }
        self
    }

    /// Supplies join data for the original host to return as a client after isolation.
    /// Unit join data works automatically; games with a nonempty payload set this before hosting.
    /// The value is retained behind a lock and is never included in the agent readout.
    pub fn set_host_join_data<G: NetGame<Message = NetFrame>>(&mut self, join: G::JoinData) {
        self.host_open = Some(join_opener::<G>(join));
    }

    /// Current unfiltered journal readout, also published by `net.migration`. Adapter failures
    /// appear as lowercase `ecs_migration_*` codes in `last_refusal`.
    pub fn journal_status(&self) -> JournalStatus {
        let mut status = self
            .host
            .as_ref()
            .map_or_else(|| self.successor.status(), JournalHost::status);
        status.refused = status.refused.saturating_add(self.refused);
        if self.refusal.is_some() {
            status.last_refusal.clone_from(&self.refusal);
        }
        status
    }

    /// The core's roster, election, quorum and resumed-player readout.
    pub fn handoff_status(&self) -> HandoffStatus {
        if self.client.is_host() {
            self.client.status()
        } else {
            self.host_handoff
                .as_ref()
                .map_or_else(|| self.client.status(), HandoffHost::status)
        }
    }

    /// Drains one bounded game-facing host-loss/resume/promotion event. Link events remain on
    /// [`crate::link::NetLink::take_events`]. At most [`crate::link::MAX_LINK_EVENTS`] migration events are kept.
    pub fn poll_event(&mut self) -> Option<HandoffEvent> {
        self.events.pop_front()
    }

    fn refuse(&mut self, code: impl Into<String>) {
        let code = code.into();
        tracing::warn!(target: "regia_net", code, "ECS host-migration adapter refused an operation");
        self.refused = self.refused.saturating_add(1);
        self.refusal = Some(code);
    }

    fn make_host(&mut self, epoch: Option<u32>) {
        if self.host.is_none() {
            let mut config = self.config.journal.clone();
            config.part_bytes = config.part_bytes.min(crate::bridge::FRAME_PART_BYTES);
            self.host = Some(JournalHost::new(config));
            let host = HandoffHost::new(self.config.handoff);
            self.host_handoff = Some(match epoch {
                Some(e) => host.with_epoch(e),
                None => host,
            });
        }
    }

    fn capture(&mut self, world: &World, tick: u64, now: u64) -> Result<(), String> {
        if self.last_capture == Some(tick) {
            return Ok(());
        }
        self.make_host(None);
        let snapshot = Snapshot::capture(world)?;
        let host = self.host.as_mut().ok_or("ecs_migration_no_host")?;
        let full_wanted = self.previous.is_none() || host.full_wanted(now);
        if let Some(previous) = &self.previous {
            let delta = snapshot.delta(previous)?;
            if delta.len() > crate::bridge::FRAME_PART_BYTES - 64 {
                host.reseed_full(now, tick, snapshot.bytes()?, snapshot.digest())
                    .map_err(|e| e.code().to_owned())?;
            } else {
                host.record_tick(tick, &[], &delta, full_wanted.then(|| snapshot.digest()))
                    .map_err(|e| e.code().to_owned())?;
                if full_wanted {
                    host.record_full(now, tick, snapshot.bytes()?, snapshot.digest())
                        .map_err(|e| e.code().to_owned())?;
                }
            }
        } else {
            host.record_full(now, tick, snapshot.bytes()?, snapshot.digest())
                .map_err(|e| e.code().to_owned())?;
        }
        self.previous = Some(snapshot);
        self.last_capture = Some(tick);
        Ok(())
    }

    fn publish(&self, label: &str, state: &mut NetAgentState) {
        state.publish_migration(label, self.journal_status());
        state.publish_handoff(label, self.handoff_status());
    }

    fn drive(&mut self, link: &mut NetLink, world: &mut World, now: u64, events: &mut Vec<super::LinkEvent>) {
        if link.migration_stopped {
            return;
        }
        self.routes.update(now);
        if let Some(end) = link.end.as_ref() {
            let end = super::lock(end);
            if end.is_server() {
                let deposed = self
                    .host_handoff
                    .as_ref()
                    .is_some_and(|h| h.deposed(end.all_peers_silent()));
                if !deposed {
                    let _ = self.client.poll(now, HostLink::gone(), false);
                    self.drain_events();
                    return;
                }
                let Some(client) = self.host_handoff.as_ref().and_then(|h| h.comeback(now)) else {
                    return;
                };
                let Some(open) = self.host_open.clone().or_else(|| end.comeback_opener()) else {
                    if self.refusal.as_deref() != Some("ecs_migration_host_join") {
                        self.refuse("ecs_migration_host_join");
                    }
                    return;
                };
                let server = end.local_addr().unwrap_or(self.config.listen_addr);
                drop(end);
                link.clear_end();
                self.routes.disarm();
                link.resume = Some(super::ResumePlan {
                    server,
                    opts: link.options.clone(),
                    open,
                    ticket: None,
                    credential: None,
                    opener: None,
                });
                if self.config.listen_addr.port() == 0 {
                    self.config.listen_addr = server;
                }
                self.client = client.with_port(self.config.listen_addr.port());
                self.pending_announcement = None;
                self.host = None;
                self.host_handoff = None;
                self.previous = None;
                self.last_capture = None;
                self.successor = JournalSuccessor::new(Snapshot::default());
                world.insert_resource(NetMode::Client);
                world.insert_resource(LocalPeer(self.client.peer()));
                world.resource_mut::<NetNode>().inbox.clear();
                world.resource_mut::<NetNode>().outbox.clear();
                crate::replication::client_session_started(world);
            }
        } else if link.resume.is_none() {
            return;
        }
        if self.config.listen_addr.port() == 0 {
            if self.refusal.as_deref() != Some("ecs_migration_listen_port") {
                self.refuse("ecs_migration_listen_port");
            }
            return;
        }
        if link.end.as_ref().is_some_and(|e| {
            let e = super::lock(e);
            e.connected() && !e.sealed()
        }) {
            if self.refusal.as_deref() != Some("ecs_migration_encryption_required") {
                self.refuse("ecs_migration_encryption_required");
            }
            return;
        }
        if let Some(peer) = world.resource::<LocalPeer>().0 {
            self.client.set_peer(peer);
        }
        if !self.client.set_appointed(self.successor.is_successor()) {
            self.refuse("ecs_migration_identity");
        }
        if self.successor.is_successor()
            && let Some(key) = self.client.promotion_key()
        {
            match self
                .routes
                .reserve(key, self.config.listen_addr, &self.binder, now)
            {
                Ok(Some(route)) => {
                    self.pending_announcement = None;
                    if let Err(error) = self.client.set_route(route) {
                        self.refuse(error.code());
                    }
                }
                Ok(None) => {}
                Err(code) => self.refuse(code),
            }
        }
        if let Some(armed) = self.armed.as_mut() {
            for event in armed.receive(now) {
                if let super::LinkEvent::Resumed { peer, .. } = event {
                    self.client.peer_resumed(now, peer);
                }
            }
            if let Some((at, tick, hz)) = armed.armed_clock {
                let target = tick.saturating_add(now.saturating_sub(at).saturating_mul(u64::from(hz)) / 1000);
                lock_mut(&mut armed.end).idle_tick(target);
            }
            armed.flush(now);
        }
        let heard = link
            .end
            .as_ref()
            .map_or(HostLink::gone(), |end| super::lock(end).host_link());
        // A follower that could not send across the host loss found nobody on its first pass:
        // go round the roster again while the lost host stays silent and the seats are held.
        if self.attempt.is_none() {
            self.client.retry_roster(now, heard);
        }
        let waiting = self
            .promotion_retry
            .is_some_and(|(at, until)| now < until && heard.last_heard_ms <= at);
        let action = if waiting {
            None
        } else {
            self.promotion_retry = None;
            self.client.poll(now, heard, self.successor.promotable())
        };
        if let Some(action) = action {
            let promotion = matches!(
                &action,
                HandoffAction::Arm(_) | HandoffAction::Promote(_) | HandoffAction::Commit
            );
            let resume = matches!(&action, HandoffAction::Resume(_));
            if let Err(code) = self.act(action, link, world, now) {
                if promotion {
                    self.armed = None;
                    self.plan = None;
                    self.routes.disarm();
                    self.promotion_retry = self.client.promotion_failed(now).map(|until| (now, until));
                }
                if resume {
                    self.client.resume_failed(now);
                }
                self.refuse(code);
            }
        }
        match self.routes.resolved(now) {
            Ok(Some((socket, addr, target))) => {
                if let Err(code) = self.open_resume(socket, addr, target, link, world) {
                    self.routes.cancel_attempt();
                    self.client.resume_failed(now);
                    self.refuse(code);
                }
            }
            Ok(None) => {}
            Err(code) => {
                self.routes.cancel_attempt();
                self.attempt = None;
                self.client.resume_failed(now);
                self.refuse(code);
            }
        }
        if let Some(attempt) = self.attempt.as_mut() {
            let attempt_events = attempt.receive(now);
            let accepted = attempt_events.iter().find_map(|e| {
                if let super::LinkEvent::Connected { peer, .. } = e {
                    Some(*peer)
                } else {
                    None
                }
            });
            let ended = attempt_events
                .iter()
                .any(|e| matches!(e, super::LinkEvent::Ended { .. }));
            attempt.flush(now);
            if let Some(peer) = accepted {
                if let Some(attempt) = self.attempt.take() {
                    self.client.resumed(now, peer);
                    self.routes.accepted();
                    self.pending_announcement = None;
                    self.successor = JournalSuccessor::new(Snapshot::default());
                    // Discard all state buffered from the old server before accepting rollback.
                    world.resource_mut::<NetNode>().forget_server();
                    world.resource_mut::<NetNode>().inbox.clear();
                    world.resource_mut::<NetNode>().outbox.clear();
                    world.resource_mut::<NetNode>().closed = None;
                    crate::recorder::playback::reset_client_world(world);
                    world.insert_resource(LocalPeer(Some(peer)));
                    world.resource_mut::<NetNode>().inbox = attempt.world.resource::<NetNode>().inbox.clone();
                    link.replace_end(attempt.end);
                    if let Some(plan) = self.next_resume.take() {
                        link.options = plan.opts.clone();
                        link.resume = Some(plan);
                    }
                    link.reconnecting = None;
                    link.last_peer = Some(peer);
                    let from = link.client_grade;
                    let to = crate::quality::LinkGrade::Good;
                    if from != to {
                        events.push(super::LinkEvent::QualityChanged {
                            peer: PeerId::SERVER,
                            from,
                            to,
                        });
                    }
                    link.client_grade = to;
                    link.refresh_ticket();
                    events.push(super::LinkEvent::PeerRestored { peer: PeerId::SERVER });
                }
            } else if ended {
                self.attempt = None;
                self.routes.cancel_attempt();
                self.client.resume_failed(now);
            }
        }
        self.drain_events();
    }

    fn drain_events(&mut self) {
        while let Some(event) = self.client.poll_event() {
            if self.events.len() == super::MAX_LINK_EVENTS {
                self.events.pop_front();
            }
            self.events.push_back(event);
        }
    }

    fn act(
        &mut self,
        action: HandoffAction,
        link: &mut NetLink,
        world: &mut World,
        now: u64,
    ) -> Result<(), String> {
        match action {
            HandoffAction::Arm(mut plan) | HandoffAction::Promote(mut plan) => {
                self.successor.world().prepare_plan(&mut plan)?;
                self.client.remap_host_seat(plan.host_seat);
                if !self.successor.promotable() {
                    return Err("ecs_migration_not_warm".into());
                }
                let socket = match plan.route {
                    crate::handoff::SuccessorRoute::Direct(_) => {
                        (self.binder)(self.config.listen_addr).map_err(|_| "ecs_migration_bind")?
                    }
                    crate::handoff::SuccessorRoute::Relay { .. } => self
                        .routes
                        .take_reserved(plan.route, plan.identity.public())
                        .ok_or("handoff_route_pending")?,
                };
                let end = link.end.as_ref().ok_or("ecs_migration_no_client")?;
                let mut end = super::lock(end).promoted(
                    socket,
                    &plan,
                    &link.options,
                    self.successor.applied_tick().unwrap_or(0),
                )?;
                if let crate::handoff::SuccessorRoute::Relay { relay, .. } = plan.route {
                    end.add_relay_ip(relay.ip());
                }
                let mut armed = Endpoint::new(end, world);
                armed.armed_clock = Some((
                    now,
                    self.successor.applied_tick().unwrap_or(0),
                    link.options.tick_rate_hz.max(1),
                ));
                self.armed = Some(armed);
                self.plan = Some(*plan);
                if self.client.is_host() {
                    self.commit(link, world)?;
                }
            }
            HandoffAction::Commit => self.commit(link, world)?,
            HandoffAction::Disarm => {
                self.armed = None;
                self.plan = None;
                self.routes.disarm();
            }
            HandoffAction::Resume(target) => {
                self.attempt = None;
                self.routes.cancel_attempt();
                let bind = SocketAddr::new(self.config.listen_addr.ip(), 0);
                let socket = (self.binder)(bind).map_err(|_| "ecs_migration_bind")?;
                if matches!(target.route, crate::handoff::SuccessorRoute::Relay { .. }) {
                    self.routes.start(socket, target)?;
                } else {
                    self.open_resume(socket, target.addr, target, link, world)?;
                }
            }
            HandoffAction::StayWithHost | HandoffAction::ReturnToHost => {
                self.attempt = None;
                self.routes.cancel_attempt();
                self.next_resume = None;
            }
        }
        let _ = now;
        Ok(())
    }

    fn open_resume(
        &mut self,
        socket: LinkSocket,
        addr: SocketAddr,
        target: crate::handoff::ResumeTarget,
        link: &mut NetLink,
        world: &World,
    ) -> Result<(), String> {
        let mut opts = link.options.clone();
        opts.server_key = Some(target.server_key);
        opts.crypto = crate::CryptoMode::Required;
        opts.known_hosts = None;
        let plan = link.resume.as_ref().ok_or("ecs_migration_no_client")?;
        let mut end = (plan.open)(
            socket,
            addr,
            &opts,
            Some(Rejoin {
                ticket: target.ticket,
                credential: None,
            }),
            Some(super::AttemptOptions {
                timeout_ms: target.takeover_ms,
                handshake_resend_ms: Some(crate::handoff::HANDOFF_HANDSHAKE_RESEND_MS),
            }),
        )
        .map_err(|e| e.code().to_owned())?;
        if let Some(tap) = &link.capture {
            end.set_capture(Some(tap.clone()));
        }
        self.attempt = Some(Endpoint::new(end, world));
        let mut next = plan.clone();
        next.server = addr;
        next.opts = opts;
        next.ticket = Some(target.ticket);
        next.credential = None;
        if matches!(target.route, crate::handoff::SuccessorRoute::Relay { .. }) {
            // The path controller refreshes this socket's mapping; reconnects reuse that socket.
            next.opener = None;
        }
        self.next_resume = Some(next);
        Ok(())
    }

    fn commit(&mut self, link: &mut NetLink, world: &mut World) -> Result<(), String> {
        if !self.successor.promotable() {
            return Err("ecs_migration_not_warm".into());
        }
        let plan = self.plan.as_ref().ok_or("ecs_migration_no_plan")?;
        let armed = self.armed.as_mut().ok_or("ecs_migration_no_plan")?;
        let tick = lock_mut(&mut armed.end)
            .simulation_tick()
            .max(self.successor.applied_tick().unwrap_or(0));
        self.successor
            .world()
            .restore(world, plan.own_peer, plan.host_seat, tick)?;
        // The armed bridge already holds the accepted connections. Rebuild their runtime
        // replication state against the new authority, while preserving the transport links.
        for (peer, _) in lock_mut(&mut armed.end).peer_addrs() {
            crate::runtime::server_add_peer(world, peer);
        }
        for (peer, _) in &plan.adopt {
            if !world.resource::<NetNode>().has_link(*peer) {
                crate::runtime::server_add_peer(world, *peer);
                crate::resume::server_peer_dormant(world, *peer);
            }
        }
        crate::runtime::server_add_peer(world, plan.host_seat);
        crate::resume::server_peer_dormant(world, plan.host_seat);
        if let Some(armed) = self.armed.take() {
            link.replace_end(armed.end);
        }
        link.resume = None;
        link.reconnecting = None;
        self.attempt = None;
        self.previous = None;
        self.last_capture = None;
        let epoch = plan.epoch;
        self.routes.became_host();
        self.make_host(Some(epoch));
        Ok(())
    }
}

/// Records after each authoritative fixed tick, after ids and changes have been gathered.
pub(crate) fn capture(world: &mut World, tick: NetTick) {
    let _span = tracing::trace_span!("net_migration_capture").entered();
    let Some(mut migration) = world.remove_resource::<NetLinkMigration>() else {
        return;
    };
    let now = world.get_resource::<NetLink>().map_or(0, NetLink::now_ms);
    if let Err(code) = migration.capture(world, u64::from(tick.0), now) {
        migration.refuse(code);
    }
    world.insert_resource(migration);
}

pub(super) fn drive(
    link: &mut NetLink,
    world: &mut World,
    now: u64,
    events: &mut Vec<super::LinkEvent>,
) -> bool {
    let Some(mut migration) = world.remove_resource::<NetLinkMigration>() else {
        return false;
    };
    let was_active =
        migration.client.migrating() || migration.client.is_armed() || migration.attempt.is_some();
    migration.drive(link, world, now, events);
    let active = migration.client.migrating() || migration.client.is_armed() || migration.client.is_host();
    if was_active || active {
        events.retain(|e| {
            !matches!(
                e,
                super::LinkEvent::Ended { .. } | super::LinkEvent::ReconnectFailed { .. }
            )
        });
        world.resource_mut::<NetNode>().closed = None;
    }
    // On exhaustion the ordinary reconnect path can still restore a retained host connection.
    // If it already ended, give the game one terminal event after the handoff readout.
    if was_active
        && !active
        && migration.attempt.is_none()
        && link.end.as_ref().is_some_and(|e| super::lock(e).ended())
    {
        world.resource_mut::<NetNode>().closed = Some(crate::handshake::DisconnectReason::Left);
        events.push(super::LinkEvent::Ended {
            reason: "host_migration_failed".into(),
        });
    }
    world.insert_resource(migration);
    was_active || active
}

pub(super) fn publish(world: &mut World, label: &str) {
    if let Some(migration) = world.remove_resource::<NetLinkMigration>() {
        migration.publish(label, &mut world.resource_mut::<NetAgentState>());
        world.insert_resource(migration);
    }
}

/// Consume migration messages before the bridge's replication reassembly. The bulk and RPC
/// streams are independent: their parts must never enter a replication frame's partial buffer.
pub(crate) fn intercept(
    world: &mut World,
    server: bool,
    peer: PeerId,
    channel: Channel,
    frame: &NetFrame,
) -> bool {
    let reserved = channel == Channel::GAME_RPC
        || channel == Channel::Stream(StreamId::BULK)
        || (server && channel == Channel::Unreliable);
    if !reserved {
        return false;
    }
    let journal = crate::migration::is_journal_payload(&frame.bytes);
    let handoff = crate::handoff::is_handoff_payload(&frame.bytes);
    if !journal && !handoff {
        return false;
    }
    let Some(mut adapter) = world.get_resource_mut::<NetLinkMigration>() else {
        return false;
    };
    let correct_channel = if handoff {
        channel == Channel::GAME_RPC
    } else if server {
        channel == Channel::Unreliable
    } else {
        channel == Channel::Stream(StreamId::BULK)
    };
    if !frame.last || !correct_channel {
        adapter.refuse("ecs_migration_channel");
        return true;
    }
    let result = if server {
        if handoff {
            adapter
                .host_handoff
                .as_mut()
                .ok_or("ecs_migration_no_host")
                .and_then(|h| h.on_payload(peer, &frame.bytes).map_err(|e| e.code()))
        } else {
            adapter
                .host
                .as_mut()
                .ok_or("ecs_migration_no_host")
                .and_then(|h| h.on_payload(peer, &frame.bytes).map_err(|e| e.code()))
        }
    } else if handoff {
        adapter.client.on_payload(&frame.bytes).map_err(|e| e.code())
    } else {
        adapter.successor.on_payload(&frame.bytes).map_err(|e| e.code())
    };
    if let Err(code) = result {
        adapter.refuse(code);
    }
    true
}

pub(super) fn pump_server<G: NetGame<Message = NetFrame>>(
    world: &mut World,
    now: u64,
    server: &mut crate::NetServer<G, LinkSocket>,
) {
    if let Some(mut adapter) = world.get_resource_mut::<NetLinkMigration>() {
        if server.config().crypto != crate::CryptoMode::Required {
            if adapter.refusal.as_deref() != Some("ecs_migration_encryption_required") {
                adapter.refuse("ecs_migration_encryption_required");
            }
            return;
        }
        adapter.make_host(None);
        if let Some(host) = adapter.host.as_mut() {
            host.pump_server(now, server, |bytes| NetFrame { last: true, bytes });
        }
        let NetLinkMigration {
            host: Some(host),
            host_handoff: Some(handoff),
            ..
        } = &mut *adapter
        else {
            return;
        };
        handoff.pump_server(server, host, |bytes| NetFrame { last: true, bytes });
    }
}

pub(super) fn pump_client<G: NetGame<Message = NetFrame>>(
    world: &mut World,
    client: &mut crate::NetClient<G, LinkSocket>,
) {
    if !client.is_sealed() {
        return;
    }
    if let Some(mut adapter) = world.get_resource_mut::<NetLinkMigration>() {
        adapter.flush_announcements(|bytes| {
            client.send(
                Channel::GAME_RPC,
                &NetFrame {
                    last: true,
                    bytes: bytes.to_vec(),
                },
            )
        });
        if let Some(bytes) = adapter.successor.poll_ack() {
            let _ = client.send(Channel::Unreliable, &NetFrame { last: true, bytes });
        }
    }
}

impl NetLinkMigration {
    fn flush_announcements(&mut self, mut send: impl FnMut(&[u8]) -> Result<(), crate::SendError>) {
        if self.routes.waiting() {
            return;
        }
        while let Some(bytes) = self
            .pending_announcement
            .take()
            .or_else(|| self.client.poll_out())
        {
            if send(&bytes).is_err() {
                self.pending_announcement = Some(bytes);
                self.refuse("ecs_migration_send");
                break;
            }
        }
    }
}

/// Establishes the opt-in protocol marker before either endpoint starts its handshake.
pub(super) fn prepare(world: &mut World) {
    if world.contains_resource::<NetLinkMigration>() {
        world.init_resource::<MigrationTypes>();
        let generation = world.get_resource::<NetLink>().map_or(0, |l| l.generation);
        let mut adapter = world.resource_mut::<NetLinkMigration>();
        if adapter.generation != Some(generation) {
            let host_open = adapter.host_open.take();
            let relay = adapter.routes.relay;
            let mut config = adapter.config.clone();
            config.listen_addr = adapter.requested_listen_addr;
            *adapter = NetLinkMigration::with_binder(config, adapter.binder.clone());
            adapter.host_open = host_open;
            adapter.routes.relay = relay;
            adapter.generation = Some(generation);
        }
    }
}

/// Erases a game's join payload without cloning it or adding a Sync bound.
pub(super) fn join_opener<G: NetGame<Message = NetFrame>>(join: G::JoinData) -> super::ClientOpener {
    let join = Mutex::new(join);
    Arc::new(move |socket, server, opts, ticket, timeout| {
        let join = join.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        super::open_client::<G>(socket, server, opts, ticket, timeout, &join)
    })
}

pub(super) fn peer_resumed(world: &mut World, now: u64, peer: PeerId) {
    if let Some(mut adapter) = world.get_resource_mut::<NetLinkMigration>() {
        adapter.client.peer_resumed(now, peer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn successor_announcement_survives_backpressure_without_duplicate_delivery() {
        let mut adapter = NetLinkMigration::new(MigrationConfig::default());
        adapter.pending_announcement = Some(vec![0x48, 2, 17]);
        for _ in 0..3 {
            let mut attempts = 0;
            adapter.flush_announcements(|bytes| {
                assert_eq!(bytes, [0x48, 2, 17]);
                attempts += 1;
                Err(crate::SendError::Backpressure(32))
            });
            assert_eq!(attempts, 1, "a full queue must not spin in one pump");
        }
        let mut delivered = Vec::new();
        adapter.flush_announcements(|bytes| {
            delivered.push(bytes.to_vec());
            Ok(())
        });
        adapter.flush_announcements(|bytes| {
            delivered.push(bytes.to_vec());
            Ok(())
        });
        assert_eq!(delivered, [vec![0x48, 2, 17]]);
        assert!(adapter.pending_announcement.is_none());
    }
    #[test]
    fn replication_continuations_never_enter_migration_control() {
        let mut world = World::new();
        world.insert_resource(NetLinkMigration::new(MigrationConfig::default()));
        let frame = NetFrame {
            last: false,
            bytes: vec![0x48, 0],
        };
        assert!(!intercept(
            &mut world,
            false,
            PeerId::SERVER,
            crate::bridge::BRIDGE_RELIABLE,
            &frame
        ));
        assert_eq!(world.resource::<NetLinkMigration>().journal_status().refused, 0);
        assert!(intercept(
            &mut world,
            false,
            PeerId::SERVER,
            Channel::GAME_RPC,
            &frame
        ));
        assert_eq!(
            world
                .resource::<NetLinkMigration>()
                .journal_status()
                .last_refusal
                .as_deref(),
            Some("ecs_migration_channel")
        );
    }
}
