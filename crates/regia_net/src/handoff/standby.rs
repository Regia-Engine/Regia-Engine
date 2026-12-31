// SPDX-License-Identifier: MPL-2.0
//! Overlap the challenge and pinned key exchange with silence detection on a spare socket.

use super::{HandoffClient, HostLink, Phase, PromotionPlan, ResumeTarget, SuccessorRoute};
use crate::client::{ClientConfig, ClientState, HANDSHAKE_REFRESH_MS, NetClient};
use crate::payload::NetGame;
use crate::server::{NetServer, ServerConfig};
use crate::socket::DatagramSocket;
use crate::wire::WireError;

/// Optional spare transport for direct two-socket hand-off (ADR-17431).
///
/// Keep driving the original link and calling [`HandoffClient::poll`]. While watching,
/// pass that same link to [`Self::prepare`] after each poll that returned no action.
/// Only give [`Self::arm`] or [`Self::resume`] the actual decision from `poll`.
/// A listener cannot admit a peer during preparation, and a follower sends no ticket.
/// No hand-off event or vote is produced by the spare connection.
pub struct HandoffStandby<G: NetGame, S: DatagramSocket> {
    endpoint: Endpoint<G, S>,
    server: ServerConfig,
    client: ClientConfig,
    join: G::JoinData,
}

enum Endpoint<G: NetGame, S: DatagramSocket> {
    Idle(S),
    Listening(Box<PromotionPlan>, Box<NetServer<G, S>>),
    Dialing(ResumeTarget, Box<NetClient<G, S>>),
}

impl<G: NetGame, S: DatagramSocket> Endpoint<G, S> {
    fn socket(self) -> S {
        match self {
            Self::Idle(socket) => socket,
            Self::Listening(_, server) => server.standby_socket(),
            Self::Dialing(_, client) => client.into_socket(),
        }
    }
}

impl<G: NetGame, S: DatagramSocket> HandoffStandby<G, S> {
    /// Reserves a spare socket. The policies stay fixed for this attempt. The initial
    /// join data is used unless [`Self::resume_with`] supplies the final report.
    /// Supply the port advertised by the successor, and a separate socket on followers.
    pub fn new(socket: S, server: ServerConfig, mut client: ClientConfig, join: G::JoinData) -> Self {
        // A credential issued by the current host is never valid on a successor.
        client.resumption = None;
        Self {
            endpoint: Endpoint::Idle(socket),
            server,
            client,
            join,
        }
    }

    /// True while the spare socket has a provisional transport.
    pub fn preparing(&self) -> bool {
        !matches!(self.endpoint, Endpoint::Idle(_))
    }

    /// Returns the spare socket, forgetting any provisional exchange.
    pub fn into_socket(self) -> S {
        self.endpoint.socket()
    }

    /// Pumps the spare during the second half of the silence interval. For very long
    /// intervals, start within the lifetime of a pending exchange and its connect deadline.
    /// A fresh packet on the old link cancels preparation. An invalid join encoding
    /// ends this attempt with the same error as [`NetClient::connect`].
    pub fn prepare(
        mut self,
        handoff: &HandoffClient,
        now_ms: u64,
        link: HostLink,
        promotable: bool,
    ) -> Result<Self, WireError> {
        let (loss_ms, takeover_ms) = handoff.thresholds();
        let silent = now_ms.saturating_sub(link.last_heard_ms);
        let lead = (loss_ms / 2).min(takeover_ms / 2).min(HANDSHAKE_REFRESH_MS / 2);
        let target = handoff.roster().and_then(|r| r.successors.first()).filter(|row| {
            matches!(handoff.phase, Phase::Watching)
                && handoff.me.is_some()
                && !handoff.returning_host
                && !link.ended
                && (loss_ms - lead..loss_ms).contains(&silent)
                && matches!(row.route, SuccessorRoute::Direct(_))
        });
        let Some(target) = target else {
            if self.preparing() {
                self.endpoint = Endpoint::Idle(self.endpoint.socket());
            }
            return Ok(self);
        };
        let _span = tracing::trace_span!("regia_net::prepare_handoff").entered();
        if Some(target.peer) == handoff.me {
            if !promotable || handoff.port == 0 {
                self.endpoint = Endpoint::Idle(self.endpoint.socket());
                return Ok(self);
            }
            if !matches!(&self.endpoint, Endpoint::Listening(plan, _)
                if plan.route == target.route && plan.identity.public() == target.key)
            {
                let socket = self.endpoint.socket();
                let Some(plan) = handoff.plan(0) else {
                    self.endpoint = Endpoint::Idle(socket);
                    return Ok(self);
                };
                let server = NetServer::new(socket, plan.server_config(self.server.clone()));
                self.endpoint = Endpoint::Listening(Box::new(plan), Box::new(server));
            }
            if let Endpoint::Listening(_, server) = &mut self.endpoint {
                server.prepare_handoff(now_ms);
            }
        } else {
            let next = target.resume_target(0, takeover_ms);
            if !matches!(&self.endpoint, Endpoint::Dialing(old, _) if old == &next) {
                let config = next.client_config(self.client.clone());
                let client = NetClient::connect(self.endpoint.socket(), next.addr, config, &self.join)?;
                self.endpoint = Endpoint::Dialing(next, Box::new(client));
            }
            if let Endpoint::Dialing(_, client) = &mut self.endpoint {
                client.receive(now_ms);
                // Once the pinned exchange finishes, the next flush would send the join.
                if !client.is_sealed() {
                    client.flush(now_ms);
                }
            }
        }
        Ok(self)
    }

    /// Opens the listener for an actual `Arm` decision. A different plan starts fresh.
    /// Apply the plan once to this server before receiving, as on the ordinary path.
    pub fn arm(self, plan: &PromotionPlan) -> NetServer<G, S> {
        match self.endpoint {
            Endpoint::Listening(old, server)
                if old.epoch == plan.epoch
                    && old.rank == plan.rank
                    && old.own_peer == plan.own_peer
                    && old.port == plan.port
                    && old.route == plan.route
                    && old.identity.public() == plan.identity.public()
                    && old.adopt == plan.adopt
                    && old.spectators == plan.spectators
                    && old.host_seat == plan.host_seat
                    && old.host_ticket == plan.host_ticket =>
            {
                *server
            }
            endpoint => NetServer::new(endpoint.socket(), plan.server_config(self.server)),
        }
    }

    /// As [`Self::resume`], with new game data frozen at the actual loss decision.
    /// Include the last confirmed tick here to deliver it in the authenticated
    /// [`crate::ServerEvent::PeerResumed`] without waiting for another round trip.
    /// The encoding and size checks are the same as for [`NetClient::connect`].
    pub fn resume_with(
        mut self,
        target: &ResumeTarget,
        join: G::JoinData,
    ) -> Result<NetClient<G, S>, WireError> {
        self.join = join;
        self.resume(target)
    }

    /// Opens a direct connection for an actual `Resume` decision. The first normal flush
    /// may now present the ticket. An ended or changed attempt reconnects from scratch.
    /// Resolve relay routes separately with [`super::ResumePath`] and [`Self::into_socket`].
    pub fn resume(self, target: &ResumeTarget) -> Result<NetClient<G, S>, WireError> {
        match self.endpoint {
            Endpoint::Dialing(old, mut client)
                if old == *target && matches!(client.state(), ClientState::Connecting) =>
            {
                client.begin_handoff_attempt(&self.join)?;
                Ok(*client)
            }
            endpoint => NetClient::connect(
                endpoint.socket(),
                target.addr,
                target.client_config(self.client),
                &self.join,
            ),
        }
    }
}
