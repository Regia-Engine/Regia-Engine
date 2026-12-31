// SPDX-License-Identifier: MPL-2.0
//! The ECS half of the multiplayer pause (spec 124 § 7, ADR-11572): the [`NetPause`] resource on
//! either end, the routing of `TAG_PAUSE` frames into it, and the paused pump that keeps a session
//! alive while the world is frozen.
//!
//! The loop that runs a networked world calls [`net_pause_before_tick`] after `NetSet::Receive`
//! and, when it returns `true` (frozen), [`net_pause_paused_pump`] instead of the world tick;
//! otherwise the tick runs and [`net_pause_after_tick`] sends the pause frames. `NetProcess::tick`
//! (the in-process harness) does exactly that.

use regia_ecs::prelude::*;
use regia_rules::pause::{
    BudgetRow, CountdownKind, PauseCtl, PausePhase, PauseRequest, PauseRoles, PauseVote, PausedCommands,
    TickPolicy,
};

use std::collections::BTreeMap;

use super::{AuthorityRejects, NetPauseEvent, PauseAuthority, PauseMirror};
use crate::message::Channel;
use crate::model::{NetMode, NetTick, PeerId};
use crate::pause_wire::PauseFrame;
use crate::runtime::{Datagram, NetNode};

/// The multiplayer pause of a server-run world (spec 124 § 7, ADR-11572). Insert
/// [`NetPause::server`] on the server and [`NetPause::client`] on each client; without the resource
/// pause frames are read and dropped as before.
///
/// Game code presses controls with [`NetPause::press`] (on the server they are the host console's;
/// on a client they go to the server, which takes the issuer from the connection), reads
/// [`NetPause::view`] for the screen and [`NetPause::drain_events`] for transitions.
#[derive(Resource, Debug, Clone)]
pub struct NetPause {
    authority: Option<PauseAuthority>,
    mirror: PauseMirror,
    inbox: Vec<(PeerId, PauseFrame)>,
    /// Server: how many of `inbox` each connection sent.
    inbox_by: BTreeMap<PeerId, usize>,
    events: Vec<NetPauseEvent>,
    now_us: u64,
    commands: PausedCommands,
    frozen_ticks: u64,
    pump_steps: u64,
    /// Server: the match seat the game installed per connection (ADR-11890 item 4).
    match_seats: BTreeMap<PeerId, u16>,
    /// Server: connections without a match seat take the lowest free seat.
    auto_seat: bool,
}

/// What [`NetPause::view`] shows: the replicated pause state as a screen reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetPauseView {
    /// The local fixed loop is stopped.
    pub frozen: bool,
    /// The phase (`None` on a client before the first state arrived).
    pub phase: Option<PausePhase>,
    /// The agreed tick, while paused or counting down.
    pub at_world_tick: Option<u64>,
    /// The countdown's kind and control ticks left, while it runs.
    pub countdown: Option<(CountdownKind, u64)>,
    /// The pauser's banner name, while paused or counting down.
    pub pauser: Option<String>,
    /// Budget rows, in seat order.
    pub rows: Vec<BudgetRow>,
    /// Open requests.
    pub requests: Vec<PauseRequest>,
    /// The open vote.
    pub vote: Option<PauseVote>,
    /// Client: the proxies settled at the agreed tick (or the settle limit passed).
    pub settled: bool,
    /// This end's seat (a client's from the role summary; `None` on a dedicated server).
    pub seat: Option<u16>,
    /// The policy's mode name.
    pub mode: Option<String>,
}

impl NetPause {
    /// The server's resource: an authority under `policy` (resolved at the session's tick rate),
    /// with the policy's hash and mode name for the summary the clients get.
    pub fn server(policy: TickPolicy, hash: u64, mode: &str) -> Self {
        let commands = policy.while_paused.commands;
        Self {
            authority: Some(PauseAuthority::new(policy, hash, mode)),
            mirror: PauseMirror::default(),
            inbox: Vec::new(),
            inbox_by: BTreeMap::new(),
            events: Vec::new(),
            now_us: 0,
            commands,
            frozen_ticks: 0,
            pump_steps: 0,
            match_seats: BTreeMap::new(),
            auto_seat: true,
        }
    }

    /// A client's resource: a mirror of the server's state.
    pub fn client() -> Self {
        Self {
            authority: None,
            mirror: PauseMirror::default(),
            inbox: Vec::new(),
            inbox_by: BTreeMap::new(),
            events: Vec::new(),
            now_us: 0,
            commands: PausedCommands::Refuse,
            frozen_ticks: 0,
            pump_steps: 0,
            match_seats: BTreeMap::new(),
            auto_seat: true,
        }
    }

    /// The authority (server only).
    pub fn authority(&self) -> Option<&PauseAuthority> {
        self.authority.as_ref()
    }

    /// The authority, mutably (server only).
    pub fn authority_mut(&mut self) -> Option<&mut PauseAuthority> {
        self.authority.as_mut()
    }

    /// The mirror (meaningful on a client).
    pub fn mirror(&self) -> &PauseMirror {
        &self.mirror
    }

    /// Presses a control. On the server it is the host console's input (applied on the next
    /// control tick, refusals as [`NetPauseEvent::Refused`]); on a client it is queued for the
    /// server. Returns its sequence (`None`: a client cannot send an authority-only input).
    pub fn press(&mut self, ctl: PauseCtl) -> Option<u64> {
        match self.authority.as_mut() {
            Some(a) => Some(a.press_host(ctl)),
            None => self.mirror.press(ctl),
        }
    }

    /// Replaces the policy (server; spec 124 § 5). Refused with `pause_policy_locked` while the
    /// world is frozen, and with `pause_policy_off` on a client, which cannot set it.
    pub fn set_policy(&mut self, policy: TickPolicy, hash: u64) -> Result<(), &'static str> {
        let Some(a) = self.authority.as_mut() else {
            return Err("pause_policy_off");
        };
        if a.ledger.is_frozen() {
            return Err("pause_policy_locked");
        }
        self.commands = policy.while_paused.commands;
        a.set_policy(policy, hash);
        Ok(())
    }

    /// Installs `peer`'s match seat (server; spec 124 § 2: `team << 8 | slot` in rules games). It
    /// may run before the connection appears (its first step seats it there) or after (the
    /// authority moves it, [`PauseAuthority::bind`]). Refused with `pause_seat_taken` when another
    /// connection holds the seat, and with `pause_policy_off` on a client.
    pub fn bind_seat(&mut self, peer: PeerId, seat: u16) -> Result<(), &'static str> {
        let Some(a) = self.authority.as_mut() else {
            return Err("pause_policy_off");
        };
        let taken_by_binding = self.match_seats.iter().any(|(p, s)| *s == seat && *p != peer);
        if taken_by_binding {
            return Err("pause_seat_taken");
        }
        if a.seat_of(peer).is_some() {
            a.bind(peer, seat)?;
        } else if a.seated_peers().any(|(p, s)| s == seat && p != peer) {
            return Err("pause_seat_taken");
        }
        self.match_seats.insert(peer, seat);
        Ok(())
    }

    /// Whether a connection without a match seat takes the lowest free seat on its first step
    /// (server; default on). Off, it stays unseated (its presses count as `no_seat`) until
    /// [`NetPause::bind_seat`].
    pub fn set_auto_seat(&mut self, on: bool) {
        self.auto_seat = on;
    }

    /// Renames the policy's mode in the summary the clients get (server).
    pub fn set_mode(&mut self, mode: &str) {
        if let Some(a) = self.authority.as_mut() {
            a.set_mode(mode);
        }
    }

    /// Replaces the role table (server; an authority-only input, applied on the next control
    /// tick).
    pub fn set_roles(&mut self, roles: PauseRoles) {
        if let Some(a) = self.authority.as_mut() {
            a.set_roles(roles);
        }
    }

    /// Replaces the admin seats (server; applied on the next control tick).
    pub fn set_admins(&mut self, admins: Vec<u16>) {
        if let Some(a) = self.authority.as_mut() {
            a.set_admins(admins);
        }
    }

    /// Client: true once after the first state past the agreed tick arrived following a resume
    /// ([`PauseMirror::take_interp_restart`]); the proxy clock rebases then.
    pub fn take_interp_restart(&mut self) -> bool {
        self.authority.is_none() && self.mirror.take_interp_restart()
    }

    /// The world is frozen on this end.
    pub fn is_frozen(&self) -> bool {
        match &self.authority {
            Some(a) => a.ledger.is_frozen(),
            None => self.mirror.is_frozen(),
        }
    }

    /// The running authority has controls waiting for a shared state tick (spec 124 § 7.2).
    pub(crate) fn has_pending_control(&self) -> bool {
        self.authority
            .as_ref()
            .is_some_and(|a| !a.ledger.is_frozen() && !a.queued.is_empty())
    }

    /// How commands that change the world are treated while paused (spec 124 § 7.3, § 12). On a
    /// client it is the policy summary the server sent (`Refuse` before the first).
    pub fn paused_commands(&self) -> PausedCommands {
        if self.authority.is_some() {
            return self.commands;
        }
        match self.mirror.policy() {
            Some(p) if p.queue_commands => PausedCommands::Queue,
            _ => PausedCommands::Refuse,
        }
    }

    /// Fixed ticks this end spent frozen.
    pub fn frozen_ticks(&self) -> u64 {
        self.frozen_ticks
    }

    /// Paused-pump steps run (control steps while frozen).
    pub fn pump_steps(&self) -> u64 {
        self.pump_steps
    }

    /// Server: what the authority rejected so far.
    pub fn rejects(&self) -> AuthorityRejects {
        self.authority
            .as_ref()
            .map(PauseAuthority::rejects)
            .unwrap_or_default()
    }

    /// The local pause clock, microseconds (advanced one tick per fixed step).
    pub fn now_us(&self) -> u64 {
        self.now_us
    }

    /// The events since the last call, oldest first.
    pub fn drain_events(&mut self) -> Vec<NetPauseEvent> {
        std::mem::take(&mut self.events)
    }

    /// The pause state as a screen reads it.
    pub fn view(&self) -> NetPauseView {
        if let Some(a) = &self.authority {
            let l = &a.ledger;
            let (at, pauser) = match &l.phase {
                PausePhase::Running { .. } => (None, None),
                PausePhase::Paused { pause } | PausePhase::Countdown { pause, .. } => {
                    (Some(pause.at_world_tick), Some(pause.by_name.clone()))
                }
            };
            let countdown = match &l.phase {
                PausePhase::Countdown { kind, ends_ctl, .. } => {
                    Some((*kind, ends_ctl.saturating_sub(l.ctl_tick)))
                }
                _ => None,
            };
            return NetPauseView {
                frozen: l.is_frozen(),
                phase: Some(l.phase.clone()),
                at_world_tick: at,
                countdown,
                pauser,
                rows: l.rows.clone(),
                requests: l.requests.clone(),
                vote: l.vote.clone(),
                settled: true,
                seat: None,
                mode: Some(a.mode().to_owned()),
            };
        }
        let s = self.mirror.state();
        let pauser = s.and_then(|s| match &s.phase {
            PausePhase::Running { .. } => None,
            PausePhase::Paused { pause } | PausePhase::Countdown { pause, .. } => Some(pause.by_name.clone()),
        });
        NetPauseView {
            frozen: self.mirror.is_frozen(),
            phase: s.map(|s| s.phase.clone()),
            at_world_tick: s.and_then(super::PauseStateRecord::at_world_tick),
            countdown: s.and_then(super::PauseStateRecord::countdown),
            pauser,
            rows: s.map(|s| s.rows.clone()).unwrap_or_default(),
            requests: s.map(|s| s.requests.clone()).unwrap_or_default(),
            vote: s.and_then(|s| s.vote.clone()),
            settled: self.mirror.is_settled(),
            seat: self.mirror.roles().and_then(|r| r.you),
            mode: self.mirror.policy().map(|p| p.mode.clone()),
        }
    }
}

/// Routes a decoded pause frame from `peer` into [`NetPause`] (a no-op without the resource).
pub(crate) fn route_pause_frame(world: &mut World, peer: PeerId, frame: PauseFrame) {
    if let Some(mut p) = world.get_resource_mut::<NetPause>() {
        let p = &mut *p;
        // One frame holds at most eight records. A client's inbox is the server's own frames.
        if p.authority.is_some() {
            let waiting = p.inbox_by.entry(peer).or_default();
            if *waiting >= super::MAX_QUEUED_PER_PEER {
                return;
            }
            *waiting += 1;
        }
        p.inbox.push((peer, frame));
    }
}

fn tick_us(world: &World) -> u64 {
    let hz = crate::runtime::tick_hz(world);
    if hz > 0.0 {
        (1_000_000.0 / hz).round() as u64
    } else {
        16_667
    }
}

/// After `NetSet::Receive`: steps the pause one control tick and reports whether the world is
/// frozen for this fixed tick (spec 124 § 7.2, § 7.4). Without [`NetPause`] it returns `false`.
///
/// On the server it seats the connections, feeds the authority what they sent and steps it with
/// the last world tick; a frozen authority steps no world tick. On a client it feeds the mirror,
/// polls settle and the resume instant, and holds the fixed loop while frozen.
pub fn net_pause_before_tick(world: &mut World) -> bool {
    if !world.contains_resource::<NetPause>() {
        return false;
    }
    let _span = tracing::trace_span!("net_pause_before_tick").entered();
    let tick_us = tick_us(world);
    let is_server = world
        .get_resource::<NetMode>()
        .copied()
        .unwrap_or_default()
        .is_server();
    if is_server {
        let (tick, peers) = {
            let node = world.resource::<NetNode>();
            (node.tick, node.peers())
        };
        let every = world
            .get_resource::<crate::settings::NetSettings>()
            .map_or(1, |s| s.replication.send_every_ticks.max(1));
        let last = tick.0.saturating_sub(1);
        let coalesced = world
            .get_resource::<crate::replication::ServerReplication>()
            .is_some_and(|r| r.coalesced_tick(NetTick(last)));
        let aligned = tick.0 == 0 || (last.is_multiple_of(every) && !coalesced);
        let mut p = world.resource_mut::<NetPause>();
        let p = &mut *p;
        p.now_us = p.now_us.saturating_add(tick_us);
        let inbox = std::mem::take(&mut p.inbox);
        p.inbox_by.clear();
        let Some(a) = p.authority.as_mut() else {
            return false;
        };
        let seated: Vec<PeerId> = a.seated_peers().map(|(peer, _)| peer).collect();
        for gone in seated.iter().filter(|s| !peers.contains(s)) {
            a.disconnect(*gone);
            // Its seat is free for whoever the game binds there next.
            p.match_seats.remove(gone);
        }
        // A connection takes the match seat the game installed, or the lowest free one with auto
        // seats on (ADR-11890 item 4). A binding whose seat another connection holds waits.
        for peer in &peers {
            if a.seat_of(*peer).is_some() {
                continue;
            }
            match p.match_seats.get(peer).copied() {
                Some(seat) => {
                    let _ = a.bind(*peer, seat);
                }
                None if p.auto_seat => {
                    // The lowest seat neither held nor installed for a connection still to come.
                    let free = (0..=u16::MAX).find(|s| {
                        !p.match_seats.values().any(|m| m == s) && !a.seated_peers().any(|(_, t)| t == *s)
                    });
                    a.connect(*peer, free);
                }
                None => {}
            }
        }
        for (peer, frame) in &inbox {
            a.receive(*peer, frame);
        }
        let step = a.step(u64::from(last), aligned);
        let events = a.drain_events();
        p.events.extend(events);
        if step.frozen {
            p.frozen_ticks += 1;
        }
        step.frozen
    } else {
        let rtt_us = world
            .get_resource::<crate::predict::ClientPrediction>()
            .and_then(|c| c.transport_rtt)
            .map_or(0, |(rtt_ms, _)| (rtt_ms * 1000.0).max(0.0) as u64);
        let applied = world
            .get_resource::<crate::replication::ClientReplication>()
            .and_then(|r| r.applied)
            .map(|t: NetTick| u64::from(t.0));
        let (was_frozen, frozen) = {
            let mut p = world.resource_mut::<NetPause>();
            p.now_us = p.now_us.saturating_add(tick_us);
            let now = p.now_us;
            let was_frozen = p.mirror.is_frozen();
            let inbox = std::mem::take(&mut p.inbox);
            for (_, frame) in &inbox {
                p.mirror.receive(frame, now, rtt_us, tick_us);
            }
            p.mirror.poll(now, applied);
            let events = p.mirror.drain_events();
            p.events.extend(events);
            let frozen = p.mirror.is_frozen();
            if frozen {
                p.frozen_ticks += 1;
            }
            (was_frozen, frozen)
        };
        if was_frozen && !frozen {
            // The margin records that span the pause describe the old instant (§ 7.5 item 1).
            crate::predict::client_pause_resumed(world);
        }
        frozen
    }
}

/// The paused pump (spec 124 § 7.3): runs instead of the world tick while frozen. On the server
/// the malformed scores keep leaking on control ticks; on a client the frames up to the agreed
/// tick are still applied so the proxies settle. Messages whose type is `PausedDelivery::Deliver`
/// are delivered and sent (chat); the rest wait for the resume, on either end. Both ends send
/// their pause frames. `NetNode::tick` and `NetNode::local_ticks` never move, no input is sampled
/// and no state is gathered (ADR-11890 items 1-2).
pub fn net_pause_paused_pump(world: &mut World) {
    let _span = tracing::trace_span!("net_pause_paused_pump").entered();
    let is_server = world
        .get_resource::<NetMode>()
        .copied()
        .unwrap_or_default()
        .is_server();
    if let Some(mut p) = world.get_resource_mut::<NetPause>() {
        p.pump_steps += 1;
    }
    if is_server {
        crate::runtime::leak_paused_tick(world);
    }
    // Chat and other `Deliver` messages: delivered and readable in `Update` (spec 124 § 12). On a
    // client the states up to the agreed tick are applied too; the server sends none past it.
    crate::runtime::paused_apply(world);
    // `Deliver` messages go out on RUMSG frames; `Hold` messages stay queued until the resume.
    crate::runtime::paused_send(world);
    net_pause_after_tick(world);
}

/// Sends the pause frames this end queued (after the world tick, or from the paused pump), on the
/// reliable-unordered class.
pub fn net_pause_after_tick(world: &mut World) {
    let Some(mut p) = world.get_resource_mut::<NetPause>() else {
        return;
    };
    let mut out: Vec<Datagram> = Vec::new();
    match p.authority.as_mut() {
        Some(a) => {
            for (peer, frame) in a.take_outgoing() {
                if let Ok(bytes) = frame.encode() {
                    out.push(Datagram {
                        peer,
                        channel: Channel::ReliableUnordered,
                        bytes,
                    });
                }
            }
        }
        None => {
            for frame in p.mirror.take_outgoing() {
                if let Ok(bytes) = frame.encode() {
                    out.push(Datagram {
                        peer: PeerId::SERVER,
                        channel: Channel::ReliableUnordered,
                        bytes,
                    });
                }
            }
        }
    }
    if !out.is_empty() {
        world.resource_mut::<NetNode>().outbox.extend(out);
    }
}

#[cfg(test)]
mod tests {
    use regia_rules::pause::{PausePolicy, PauseRight};

    use super::*;
    use crate::replication::{ConnWire, ServerReplication, server_gather};
    use crate::settings::NetSettings;
    use crate::slow_seat::SeatTransportSample;

    /// A scheduled send can skip a degraded seat. The authority must wait for a gather that
    /// includes it, since no world state can be sent once frozen (spec 124 § 7.2).
    #[test]
    fn pause_waits_for_non_coalesced_send_tick_for_degraded_seat() {
        let mut world = World::new();
        world.insert_resource(NetMode::DedicatedServer);
        let mut settings = NetSettings::default();
        settings.replication.send_every_ticks = 2;
        world.insert_resource(settings);

        let peer = PeerId(1);
        crate::runtime::server_add_peer(&mut world, peer);
        world
            .resource_mut::<ServerReplication>()
            .add_conn_on(peer, ConnWire::Acked);

        let policy = PausePolicy {
            rights: vec![PauseRight::Host, PauseRight::AnyPlayer],
            ..PausePolicy::network_default()
        };
        let resolved = policy.resolve(60);
        let min_running = resolved.abuse.min_running_ticks as u32;
        world.insert_resource(NetPause::server(resolved, policy.hash(), "open"));

        // Acknowledge the join, then let the seat fall behind.
        let _ = server_gather(&mut world, NetTick(0));
        world.resource_mut::<ServerReplication>().ack_state_at(
            peer,
            NetTick(0),
            None,
            crate::entropy::EntropyMode::Off,
            Some(NetTick(0)),
        );
        world.resource_mut::<ServerReplication>().update_seat_transport(
            peer,
            SeatTransportSample {
                rtt_ms: 120.0,
                ack_interval_ms: 150.0,
                ack_interval_max_ms: 200,
                credit_limited_ms: 0,
                send_allowance_bps: Some(64 * 1024),
                base_rate_bytes: 49_152,
            },
        );

        let skipped = |w: &World| {
            w.resource::<ServerReplication>()
                .seat_health(peer)
                .expect("joined")
                .coalesced_states
        };
        let coalesced_tick = (1..=min_running + 120)
            .find(|&tick| {
                world.resource_mut::<NetNode>().tick = NetTick(tick);
                assert!(!net_pause_before_tick(&mut world));
                if !tick.is_multiple_of(2) {
                    return false;
                }
                let before = skipped(&world);
                let _ = server_gather(&mut world, NetTick(tick));
                tick > min_running && skipped(&world) > before
            })
            .expect("degraded seat skipped a send after the minimum running time");

        world
            .resource_mut::<NetPause>()
            .press(PauseCtl::Pause { name: "Ada".into() });
        world.resource_mut::<NetNode>().tick = NetTick(coalesced_tick + 1);
        assert!(
            !net_pause_before_tick(&mut world),
            "must not freeze on coalesced tick {coalesced_tick}"
        );
        let before = skipped(&world);
        let next_send = coalesced_tick + 2;
        world.resource_mut::<NetNode>().tick = NetTick(next_send);
        assert!(!net_pause_before_tick(&mut world));
        let _ = server_gather(&mut world, NetTick(next_send));
        assert_eq!(skipped(&world), before, "pending pause must include the seat");

        world.resource_mut::<NetNode>().tick = NetTick(next_send + 1);
        assert!(net_pause_before_tick(&mut world));
        assert_eq!(
            world.resource::<NetPause>().view().at_world_tick,
            Some(u64::from(next_send))
        );
    }
}
