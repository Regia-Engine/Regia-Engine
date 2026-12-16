// SPDX-License-Identifier: MPL-2.0
//! A scripted lockstep seat rejoin in virtual milliseconds.
//!
//! The seat joins, its client is dropped until the server holds the peer dormant, and the same
//! seat comes back with the transport resume ticket. The host resumes the seat on `PeerResumed`,
//! sends it the catch-up it needs, and the seat steps back to the live edge. The recorded times
//! are what `reconnect_within_grace` judges; the proof is what the return showed. No wall clock.

use std::collections::BTreeSet;
use std::io;
use std::net::SocketAddr;

use regia_net::conditioner::ConditionerConfig;
use regia_net::handshake::RESUME_TICKET_BYTES;
use regia_net::lockstep::net::{
    LockstepCarrier, SeatLink, SeatPeers, host_receive, seat_receive, send_host, send_seat,
};
use regia_net::lockstep::{
    HostEvent, HostRole, LockstepConfig, LockstepError, LockstepHost, LockstepSeat, SeatEvent, SeatId, Stamp,
};
use regia_net::{
    ClientConfig, ClientEvent, LoopbackNet, LoopbackSocket, NetClient, NetGame, NetServer, PeerId,
    ServerConfig, ServerEvent,
};

use crate::lockstep::LockstepRejoin;

const STEP_MS: u64 = 5;
/// One-way delay of each direction.
const DELAY_MS: u64 = 60;
const SEAT: SeatId = SeatId(1);
const PLAY_MS: u64 = 2_000;
/// Virtual milliseconds the returning seat has to connect and step to the live edge.
const RETURN_BUDGET_MS: u64 = 5_000;
/// Virtual steps spent waiting for the silent peer to go dormant.
const DORMANT_STEPS: u32 = 20_000;
/// How many frames before the newest the scripted catch-up's state is from. A host's state is its
/// last checkpoint, some frames old, so the returning seat has frames to step and its first
/// datagram after taking the state says it is catching up: that flag is what makes the host count
/// the datagrams of its new chain.
const CATCHUP_AGO_TICKS: u64 = 16;

struct Game;

impl NetGame for Game {
    type Message = Vec<u8>;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "soak.lockstep.resume";
    const PROTOCOL_VERSION: u32 = 1;
}

impl LockstepCarrier for Game {
    fn wrap(payload: Vec<u8>) -> Vec<u8> {
        let mut m = Vec::with_capacity(payload.len() + 1);
        m.push(0);
        m.extend(payload);
        m
    }

    fn unwrap(message: &Vec<u8>) -> Option<&[u8]> {
        match message.split_first() {
            Some((0, rest)) => Some(rest),
            _ => None,
        }
    }
}

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn delayed(seed: u64) -> ConditionerConfig {
    ConditionerConfig {
        enabled: true,
        seed,
        delay_ms: DELAY_MS,
        ..ConditionerConfig::default()
    }
}

fn client(
    net: &LoopbackNet,
    port: u16,
    resume: Option<[u8; RESUME_TICKET_BYTES]>,
) -> io::Result<NetClient<Game, LoopbackSocket>> {
    let socket = net.bind(addr(0))?;
    let mut c = NetClient::connect(
        socket,
        addr(port),
        ClientConfig {
            name: "seat".into(),
            resume,
            ..ClientConfig::default()
        },
        &(),
    )
    .map_err(|e| io::Error::other(e.to_string()))?;
    c.set_conditioner(delayed(7));
    Ok(c)
}

/// What the scripted rejoin measured and what it proved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptedRejoin {
    /// The record `reconnect_within_grace` judges.
    pub rejoin: LockstepRejoin,
    /// What the seat's return showed.
    pub proof: RejoinProof,
}

/// What the scripted rejoin showed about the seat's return: a lockstep resume, not only a
/// transport connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RejoinProof {
    /// The `PeerId` that held the seat before the drop.
    pub peer_before: PeerId,
    /// The `PeerId` `PeerResumed` carried: the same one.
    pub peer_resumed: PeerId,
    /// The seat's live binding after the return ([`SeatPeers::peer_of`]): the same peer.
    pub peer_after: PeerId,
    /// When the host resumed the seat ([`SeatLink::Resumed`]), virtual milliseconds.
    pub resumed_ms: u64,
    /// Lockstep payloads the host accepted from the seat after its return: its inputs datagrams,
    /// with the acknowledgements and votes they carry.
    pub accepted_after_return: u32,
    /// When the host saw the seat back at the live edge ([`HostEvent::SeatCaughtUp`]), virtual
    /// milliseconds.
    pub caught_up_ms: u64,
}

struct Match {
    net: LoopbackNet,
    port: u16,
    server: NetServer<Game, LoopbackSocket>,
    host: LockstepHost<Game>,
    seats: SeatPeers,
    now: u64,
    /// The newest frame the host built.
    newest: Option<u64>,
    /// Seats the host marked lagging (their stream payloads had no connection) that have not
    /// been sent a catch-up yet.
    lagging: BTreeSet<SeatId>,
    /// Virtual time the returning client was made; payloads from the seat count from there.
    returned_at: Option<u64>,
    /// The `PeerId` of the `PeerResumed` the host acted on.
    resumed_peer: Option<PeerId>,
    /// When the host resumed the seat.
    resumed_ms: Option<u64>,
    /// When the host saw the seat back at the live edge.
    caught_up_ms: Option<u64>,
    /// Lockstep payloads the host accepted from the seat since `returned_at`.
    accepted_after_return: u32,
}

impl Match {
    fn new() -> io::Result<Self> {
        let net = LoopbackNet::new();
        let port = 9;
        let socket = net.bind(addr(port))?;
        let mut server = NetServer::<Game, _>::with_secret(
            socket,
            ServerConfig {
                resume_grace_ms: 30_000,
                ..ServerConfig::default()
            },
            [23; 32],
        );
        server.set_conditioner(delayed(3));
        let mut host = LockstepHost::<Game>::new(LockstepConfig::default(), HostRole::Observer);
        host.add_seat(SEAT);
        Ok(Self {
            net,
            port,
            server,
            host,
            seats: SeatPeers::default(),
            now: 0,
            newest: None,
            lagging: BTreeSet::new(),
            returned_at: None,
            resumed_peer: None,
            resumed_ms: None,
            caught_up_ms: None,
            accepted_after_return: 0,
        })
    }

    /// One host pass: events (a join takes the seat when nobody holds it; a returning peer
    /// resumes it), payloads, frames out, and the catch-up a lagging seat with a connection is
    /// owed.
    fn host_pass(&mut self) -> io::Result<()> {
        self.server.receive(self.now);
        while let Some(event) = self.server.poll_event() {
            // `on_event` resumes the seat on `PeerResumed` before the match arms read it.
            match self.seats.on_event(&mut self.host, &event, self.now) {
                Some(SeatLink::Resumed { seat }) => {
                    self.resumed_ms = Some(self.now);
                    // The seat was silent past the frame log (the transport's silence timeout is
                    // twice the log): its return goes through a catch-up, sent below in this pass.
                    self.lagging.insert(seat);
                }
                Some(SeatLink::Refused { seat }) => {
                    return Err(io::Error::other(format!(
                        "the host refused seat {}'s resume (it left, or its resume window passed)",
                        seat.0
                    )));
                }
                Some(SeatLink::Lost { seat }) => {
                    return Err(io::Error::other(format!(
                        "seat {}'s peer left for good before the seat was back",
                        seat.0
                    )));
                }
                _ => {}
            }
            match event {
                ServerEvent::PeerJoined { peer, .. }
                    if self.seats.peer_of(SEAT).is_none()
                        && self.seats.seat_of(peer).is_none()
                        && !self.host.started() =>
                {
                    self.seats.bind(SEAT, peer);
                }
                ServerEvent::PeerResumed { peer, .. } => {
                    self.resumed_peer = Some(peer);
                }
                ServerEvent::Message {
                    peer,
                    channel,
                    message,
                } => {
                    if let Some(seat) = self.seats.seat_of(peer) {
                        match host_receive(&mut self.host, seat, channel, &message, self.now) {
                            Some(Ok(())) => {
                                if self.returned_at.is_some() {
                                    self.accepted_after_return += 1;
                                }
                            }
                            Some(Err(e)) => {
                                return Err(io::Error::other(format!(
                                    "the host refused a payload from seat {}: {e}",
                                    seat.0
                                )));
                            }
                            None => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if !self.host.started() && self.seats.peer_of(SEAT).is_some() {
            self.host.start(self.now);
        }
        while let Some(frame) = self.host.poll_frame(self.now) {
            self.newest = Some(frame.tick);
        }
        while let Some(event) = self.host.poll_event() {
            match event {
                HostEvent::SeatLagging { seat } => {
                    self.lagging.insert(seat);
                }
                HostEvent::SeatCaughtUp { seat: SEAT, .. } if self.returned_at.is_some() => {
                    self.caught_up_ms = Some(self.now);
                }
                _ => {}
            }
        }
        // A lagging seat gets the game's state (here: none) and the frames since as soon as it
        // has a connection: for the ticket flow that is the pass of its resume.
        let ready: Vec<SeatId> = self
            .lagging
            .iter()
            .copied()
            .filter(|seat| self.seats.peer_of(*seat).is_some())
            .collect();
        for seat in ready {
            if let Some(tick) = self.newest.map(|newest| newest.saturating_sub(CATCHUP_AGO_TICKS))
                && self.host.catch_up(seat, tick, &[], self.now).is_ok()
            {
                self.lagging.remove(&seat);
            }
        }
        let seats = &self.seats;
        send_host(&mut self.server, &mut self.host, |s| seats.peer_of(s), self.now);
        self.server.flush(self.now);
        Ok(())
    }
}

/// A refused input stamp that is the application's own timing (a frame that stepped no tick
/// leaves its capture taken) is not a failure of the return; every other refusal is.
fn stamped(r: Result<Stamp, LockstepError>, what: &str) -> io::Result<()> {
    match r {
        Ok(_) | Err(LockstepError::CaptureClosed) => Ok(()),
        Err(e) => Err(io::Error::other(format!("{what}: {e}"))),
    }
}

/// One seat pass: events, payloads in, the catch-up's state taken, inputs out. True when
/// `ClientEvent::Connected` fired on this pass.
fn seat_pass(
    c: &mut NetClient<Game, LoopbackSocket>,
    seat: &mut LockstepSeat<Game>,
    now: u64,
) -> io::Result<bool> {
    c.receive(now);
    let mut connected = false;
    while let Some(event) = c.poll_event() {
        match event {
            ClientEvent::Connected { .. } => connected = true,
            ClientEvent::Message { channel, message } => {
                if let Some(Err(e)) = seat_receive(seat, channel, &message, now) {
                    return Err(io::Error::other(format!("the seat refused a host payload: {e}")));
                }
            }
            ClientEvent::Ended(end) => {
                return Err(io::Error::other(format!(
                    "the seat's connection ended: {}",
                    end.as_str()
                )));
            }
            _ => {}
        }
    }
    while let Some(event) = seat.poll_event() {
        if let SeatEvent::StateReady { .. } = event {
            // The scripted game has no state to load; taking it is what lets the seat step the
            // frames of its catch-up.
            drop(seat.take_state());
        }
    }
    while seat.next_frame().is_some() {
        stamped(seat.submit_input(&0), "the seat's input was refused")?;
    }
    send_seat(c, seat, now);
    c.flush(now);
    Ok(connected)
}

/// Drops a seated client and brings it back on the transport resume ticket.
///
/// `start_ms` and `link_up_ms` are the virtual time the new client is created (the return path
/// is up immediately; the outage is the silence before that). `connected_ms` is the virtual time
/// of `ClientEvent::Connected`. The grace is measured from `link_up_ms`, not from the drop.
///
/// The proof holds only what the run showed: the peer that held the seat is the one that came
/// back and holds it again, the host resumed the seat, took its payloads and saw it at the live
/// edge. Any other outcome is an error.
///
/// # Errors
///
/// The seat did not join, its peer never went dormant, the host refused its resume or a payload,
/// the seat's connection ended, or it did not connect and catch up within its budget.
pub fn scripted_lockstep_rejoin() -> io::Result<ScriptedRejoin> {
    let mut m = Match::new()?;
    let mut c = client(&m.net, m.port, None)?;
    let mut seat = LockstepSeat::<Game>::new(LockstepConfig::default(), SEAT);
    stamped(seat.submit_input(&0), "the seat's first input was refused")?;
    while m.now < PLAY_MS {
        m.now += STEP_MS;
        seat_pass(&mut c, &mut seat, m.now)?;
        m.host_pass()?;
    }
    if !c.is_connected() {
        return Err(io::Error::other("the seat did not join"));
    }
    if !m.host.started() {
        return Err(io::Error::other("the match did not start"));
    }
    let peer_before = m
        .seats
        .peer_of(SEAT)
        .ok_or_else(|| io::Error::other("the seat holds no peer after its join"))?;
    let ticket = c
        .resume_ticket()
        .ok_or_else(|| io::Error::other("the accept carried no resume ticket"))?;
    // The seat's link dies: nothing from it until the transport holds its peer dormant.
    drop(c);
    let mut dormant = false;
    for _ in 0..DORMANT_STEPS {
        m.now += STEP_MS;
        m.host_pass()?;
        if m.server.dormant_peers().count() == 1 {
            dormant = true;
            break;
        }
    }
    if !dormant {
        return Err(io::Error::other("the silent seat's peer never went dormant"));
    }
    // It comes back from a new socket and steps until the host has it at the live edge.
    let start_ms = m.now;
    m.returned_at = Some(start_ms);
    let mut c = client(&m.net, m.port, Some(ticket))?;
    let mut connected_ms = None;
    while m.now < start_ms + RETURN_BUDGET_MS && m.caught_up_ms.is_none() {
        m.now += STEP_MS;
        if seat_pass(&mut c, &mut seat, m.now)? && connected_ms.is_none() {
            connected_ms = Some(m.now);
        }
        m.host_pass()?;
    }
    let connected_ms = connected_ms.ok_or_else(|| io::Error::other("the seat never connected again"))?;
    let peer_resumed = m
        .resumed_peer
        .ok_or_else(|| io::Error::other("the returning client never resumed the seat's peer"))?;
    if peer_resumed != peer_before {
        return Err(io::Error::other(format!(
            "PeerResumed carried peer {}, the seat held {}",
            peer_resumed.0, peer_before.0
        )));
    }
    let peer_after = m
        .seats
        .peer_of(SEAT)
        .ok_or_else(|| io::Error::other("the seat has no live peer after its return"))?;
    if peer_after != peer_before {
        return Err(io::Error::other(format!(
            "another peer ({}) holds the seat after its return, not {}",
            peer_after.0, peer_before.0
        )));
    }
    let resumed_ms = m
        .resumed_ms
        .ok_or_else(|| io::Error::other("the host did not resume the seat on its peer's return"))?;
    if m.accepted_after_return == 0 {
        return Err(io::Error::other(
            "the host accepted no payload from the seat after its return",
        ));
    }
    let caught_up_ms = m
        .caught_up_ms
        .ok_or_else(|| io::Error::other("the returning seat never stepped to the live edge"))?;
    Ok(ScriptedRejoin {
        rejoin: LockstepRejoin {
            seat: SEAT.0,
            kind: "scripted".into(),
            start_ms,
            link_up_ms: start_ms,
            connected_ms: Some(connected_ms),
            resumed_ms: Some(resumed_ms),
            caught_up_ms: Some(caught_up_ms),
        },
        proof: RejoinProof {
            peer_before,
            peer_resumed,
            peer_after,
            resumed_ms,
            accepted_after_return: m.accepted_after_return,
            caught_up_ms,
        },
    })
}
