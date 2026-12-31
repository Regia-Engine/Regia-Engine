// SPDX-License-Identifier: MPL-2.0
//! Reserved successor sockets and ongoing join-path control for the ECS adapter.

use std::net::SocketAddr;
use std::sync::{Mutex, PoisonError};

use super::{LinkSocket, MigrationSocketBinder};
use crate::crypto::ServerKey;
use crate::handoff::{ResumePath, ResumeTarget, SuccessorRoute};
use crate::server_host::{JoinTicket, RelayRegistrar, relay_split};

/// Relay reservations and route controllers owned by one migration adapter.
#[derive(Default)]
pub(super) struct Routes {
    /// Configured rendezvous, retained when the link resets.
    pub(super) relay: Option<SocketAddr>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    reserved: Option<(Option<LinkSocket>, RelayRegistrar)>,
    attempting: Option<(ResumePath<LinkSocket>, ResumeTarget)>,
    active: Option<ResumePath<LinkSocket>>,
    announced: Option<SuccessorRoute>,
}

impl Routes {
    /// Keeps the reservation and accepted relay connection alive.
    pub(super) fn update(&mut self, now: u64) {
        let _span = tracing::trace_span!("net.handoff_routes_update").entered();
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, registrar)) = &mut state.reserved {
            registrar.update(now);
        }
        if let Some(path) = &mut state.active {
            let _ = path.update(now);
        }
    }

    /// Reserves the future game socket and returns each new code once.
    pub(super) fn reserve(
        &mut self,
        key: ServerKey,
        listen: SocketAddr,
        binder: &MigrationSocketBinder,
        now: u64,
    ) -> Result<Option<SuccessorRoute>, String> {
        let _span = tracing::trace_span!("net.handoff_reservation").entered();
        let Some(relay) = self.relay else {
            return Ok(None);
        };
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        if state.reserved.is_none() {
            let socket = binder(listen).map_err(|_| "ecs_migration_bind")?;
            let (game, control) = relay_split(socket, relay);
            let registrar =
                RelayRegistrar::new(Box::new(control), relay, &JoinTicket::from_game_socket(Some(key)))
                    .map_err(|e| e.code().to_owned())?;
            state.reserved = Some((Some(Box::new(game)), registrar));
        }
        let Some((_, registrar)) = &mut state.reserved else {
            return Ok(None);
        };
        registrar.update(now);
        if registrar.join_code().is_none() {
            return Ok(None);
        }
        let route = SuccessorRoute::from_registrar(registrar, key).map_err(|e| e.code().to_owned())?;
        if state.announced == Some(route) {
            return Ok(None);
        }
        state.announced = Some(route);
        Ok(Some(route))
    }

    /// Holds announcements until the relay has assigned a usable code.
    pub(super) fn waiting(&mut self) -> bool {
        self.relay.is_some()
            && self
                .state
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner)
                .reserved
                .as_ref()
                .is_none_or(|(_, r)| r.join_code().is_none())
    }

    /// Moves the reserved game socket once, only for the roster's current registration and key.
    pub(super) fn take_reserved(&mut self, route: SuccessorRoute, key: ServerKey) -> Option<LinkSocket> {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        if state.announced != Some(route) {
            return None;
        }
        let SuccessorRoute::Relay { join_code, .. } = route else {
            return None;
        };
        let (game, registrar) = state.reserved.as_mut()?;
        if registrar.server_key() != Some(key) || registrar.join_code()?.as_bytes() != join_code.as_slice() {
            return None;
        }
        game.take()
    }

    /// Releases a failed or disarmed reservation so it can be recreated.
    pub(super) fn disarm(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        state.reserved = None;
        state.announced = None;
    }

    /// Starts a second socket's resume path while retaining the accepted path.
    pub(super) fn start(&mut self, socket: LinkSocket, target: ResumeTarget) -> Result<(), String> {
        let path = ResumePath::new(
            socket,
            &target,
            crate::server_host::relay_path::fresh_allocation_key(),
        )
        .map_err(|e| e.code().to_owned())?;
        self.state
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .attempting = Some((path, target));
        Ok(())
    }

    /// Advances the attempted path and exposes its socket once its key is verified.
    pub(super) fn resolved(
        &mut self,
        now: u64,
    ) -> Result<Option<(LinkSocket, SocketAddr, ResumeTarget)>, String> {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        let Some((path, target)) = &mut state.attempting else {
            return Ok(None);
        };
        path.update(now).map_err(|e| e.code().to_owned())?;
        Ok(path
            .take_socket()
            .map(|(socket, addr)| (Box::new(socket) as LinkSocket, addr, target.clone())))
    }

    /// Discards the attempted controller when its election step ends.
    pub(super) fn cancel_attempt(&mut self) {
        self.state
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .attempting = None;
    }

    /// Releases obsolete client paths while retaining the promoted server's registration.
    pub(super) fn became_host(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        state.active = None;
        state.attempting = None;
    }

    /// Keeps the accepted controller for ICE nomination and allocation refresh.
    pub(super) fn accepted(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        state.active = state.attempting.take().map(|(path, _)| path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::ServerIdentity;
    use crate::relay::RelayServer;
    use crate::socket::LoopbackNet;
    use std::sync::Arc;

    #[test]
    fn promotion_requires_the_live_reserved_code_and_identity() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<Routes>();
        let net = LoopbackNet::new();
        let relay_addr: SocketAddr = ([192, 0, 2, 1], 7800).into();
        let listen: SocketAddr = ([203, 0, 113, 1], 7780).into();
        let mut relay = RelayServer::new(net.bind(relay_addr).expect("relay"), 48);
        let network = net.clone();
        let binder: MigrationSocketBinder =
            Arc::new(move |addr| Ok(Box::new(network.bind(addr)?) as LinkSocket));
        let key = ServerIdentity::derived(&[47; 32]).expect("identity").public();
        let mut routes = Routes {
            relay: Some(relay_addr),
            ..Routes::default()
        };
        assert!(routes.waiting());
        let mut ready = None;
        for step in 0..100 {
            routes.update(step * 10);
            relay.update(step * 10);
            if let Some(route) = routes.reserve(key, listen, &binder, step * 10).expect("reserve") {
                ready = Some(route);
                break;
            }
        }
        let route = ready.expect("registration ready");
        assert!(!routes.waiting());
        let mut stale = route;
        if let SuccessorRoute::Relay { join_code, .. } = &mut stale {
            join_code[0] = if join_code[0] == b'A' { b'B' } else { b'A' };
        }
        assert!(routes.take_reserved(stale, key).is_none());
        let forged = ServerIdentity::derived(&[48; 32])
            .expect("other identity")
            .public();
        assert!(routes.take_reserved(route, forged).is_none());
        let promoted_socket = routes.take_reserved(route, key).expect("reserved socket");
        assert!(routes.take_reserved(route, key).is_none());
        routes.became_host();
        let lease_s = u64::from(crate::server_host::join::JOIN_LOBBY_LIFETIME_S);
        let steps = lease_s / 10 + 3;
        for step in 1..=steps {
            routes.update(step * 10_000);
            relay.update(step * 10_000);
        }
        assert_eq!(
            relay.core().lobby_count(),
            1,
            "promotion retains the renewable registration"
        );
        assert!(
            routes
                .reserve(key, listen, &binder, steps * 10_000)
                .expect("renewed route")
                .is_none()
        );
        drop(promoted_socket);
    }
}
