// SPDX-License-Identifier: MPL-2.0
//! Hub admission of browser sessions: origin, route, join grant, content binding, quotas, a
//! per-peer budget for failed requests and a per-origin rate limit on admissions.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use super::WebNetError;
use crate::crypto::ServerKey;
use crate::wire::{WireReader, WireWriter};

/// Version byte of an encoded [`JoinGrant`].
pub const JOIN_GRANT_VERSION: u8 = 1;
/// Bytes of the keyed BLAKE3 MAC that ends an encoded grant.
pub const JOIN_GRANT_MAC_BYTES: usize = 32;
/// Longest route name in a grant.
pub const MAX_GRANT_ROUTE_BYTES: usize = 64;
/// Longest origin in a grant (`https://host:port`).
pub const MAX_GRANT_ORIGIN_BYTES: usize = 256;

/// Peers (IPv4 address or IPv6 /64) whose failure budgets the hub tracks at once. Past it, and
/// once the idle ones are pruned, new peers share one overflow budget.
pub const MAX_PREAUTH_PEERS: usize = 4096;

/// The overflow key: never a real peer key (an IPv6 /64 key has its low 64 bits zero, an IPv4 key
/// its high 96 bits zero).
const OVERFLOW_PEER: u128 = u128::MAX;

const GRANT_KEY_CONTEXT: &str = "regia_net web join grant mac v1";

/// The hub's grant key. Never in a static package, a log or the agent protocol: `Debug` prints
/// nothing of it.
#[derive(Clone)]
pub struct HubSecret([u8; 32]);

impl HubSecret {
    /// A secret from 32 bytes (the hub generates them from the OS RNG and keeps them private).
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(blake3::derive_key(GRANT_KEY_CONTEXT, &bytes))
    }
}

impl std::fmt::Debug for HubSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HubSecret(..)")
    }
}

/// An expiring, single-use permission for one browser session to join one route. The hub mints it
/// after session discovery; the gateway verifies it on open. It binds the page origin, the route,
/// the game content hash and the end server's static key (which the browser client pins).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinGrant {
    /// Route (server) name.
    pub route: String,
    /// Page origin allowed to use it.
    pub origin: String,
    /// The game's content hash both sides must run.
    pub content_hash: [u8; 32],
    /// The end server's static key.
    pub server_key: ServerKey,
    /// Hub clock second after which the grant is refused.
    pub not_after_s: u64,
    /// Unique id; a used id is refused until it expires.
    pub grant_id: u64,
}

impl JoinGrant {
    fn body(&self) -> Option<Vec<u8>> {
        if self.route.len() > MAX_GRANT_ROUTE_BYTES || self.origin.len() > MAX_GRANT_ORIGIN_BYTES {
            return None;
        }
        let mut w = WireWriter::new();
        w.u8(JOIN_GRANT_VERSION);
        w.bytes_u16(self.route.as_bytes(), MAX_GRANT_ROUTE_BYTES).ok()?;
        w.bytes_u16(self.origin.as_bytes(), MAX_GRANT_ORIGIN_BYTES).ok()?;
        w.raw(&self.content_hash);
        w.raw(&self.server_key.0);
        w.u64(self.not_after_s);
        w.u64(self.grant_id);
        w.finish_checked().ok()
    }

    /// The encoded grant with its MAC; `None` when the route or origin is too long.
    pub fn seal(&self, secret: &HubSecret) -> Option<Vec<u8>> {
        let mut out = self.body()?;
        let mac = blake3::keyed_hash(&secret.0, &out);
        out.extend_from_slice(mac.as_bytes());
        Some(out)
    }

    /// Verifies and decodes a sealed grant. The MAC is checked (in constant time) before any field
    /// is parsed.
    pub fn open(bytes: &[u8], secret: &HubSecret) -> Result<Self, WebNetError> {
        let split = bytes
            .len()
            .checked_sub(JOIN_GRANT_MAC_BYTES)
            .ok_or(WebNetError::GrantInvalid)?;
        let (body, mac) = bytes.split_at(split);
        let mac: [u8; 32] = mac.try_into().map_err(|_| WebNetError::GrantInvalid)?;
        if blake3::keyed_hash(&secret.0, body) != blake3::Hash::from_bytes(mac) {
            return Err(WebNetError::GrantInvalid);
        }
        let parse = || -> Option<Self> {
            let mut r = WireReader::new(body);
            if r.u8().ok()? != JOIN_GRANT_VERSION {
                return None;
            }
            let route = String::from_utf8(r.bytes_u16(MAX_GRANT_ROUTE_BYTES).ok()?.to_vec()).ok()?;
            let origin = String::from_utf8(r.bytes_u16(MAX_GRANT_ORIGIN_BYTES).ok()?.to_vec()).ok()?;
            let content_hash: [u8; 32] = r.array::<32>().ok()?;
            let key: [u8; 32] = r.array::<32>().ok()?;
            let not_after_s = r.u64().ok()?;
            let grant_id = r.u64().ok()?;
            if !r.is_empty() {
                return None;
            }
            Some(Self {
                route,
                origin,
                content_hash,
                server_key: ServerKey(key),
                not_after_s,
                grant_id,
            })
        };
        parse().ok_or(WebNetError::GrantInvalid)
    }
}

/// One route the gateway serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteConfig {
    /// Route name.
    pub name: String,
    /// Content hash of the game the server runs.
    pub content_hash: [u8; 32],
    /// The server's static key.
    pub server_key: ServerKey,
    /// Browser sessions the route admits at once.
    pub max_sessions: u32,
}

/// Configuration of [`HubAdmission`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionConfig {
    /// Exact page origins allowed (`https://game.example`); no wildcards.
    pub allowed_origins: Vec<String>,
    /// Routes.
    pub routes: Vec<RouteConfig>,
    /// Admissions an origin may burst. Only requests whose grant passed every check spend it, so
    /// forged or replayed grants sent with a public origin cannot use it up.
    pub opens_burst: u32,
    /// Seconds per refilled admission, per origin.
    pub refill_s: u64,
    /// Failed requests (unknown route, bad grant MAC, binding, expiry, reuse) a peer may burst
    /// before its requests are refused without running the MAC. A peer is the client's IPv4
    /// address or IPv6 /64.
    pub peer_failures_burst: u32,
    /// Seconds per refilled failure, per peer.
    pub peer_failure_refill_s: u64,
    /// Longest grant lifetime accepted, in seconds from now; longer grants are refused.
    pub max_grant_lifetime_s: u64,
}

impl Default for AdmissionConfig {
    /// No origins and no routes (admits nothing); burst 8, one admission per second per origin; 8
    /// failures, one more every 2 s per peer; 120 s grants.
    fn default() -> Self {
        Self {
            allowed_origins: Vec::new(),
            routes: Vec::new(),
            opens_burst: 8,
            refill_s: 1,
            peer_failures_burst: 8,
            peer_failure_refill_s: 2,
            max_grant_lifetime_s: 120,
        }
    }
}

/// One browser's open request, as the gateway sees it: the client address of the connection, the
/// `Origin` header of the HTTP/3 CONNECT or WebSocket upgrade, the route from the URL path, the
/// grant and the content hash it claims.
#[derive(Debug, Clone, Copy)]
pub struct AdmissionRequest<'a> {
    /// The client's address (TCP peer of the WebSocket, QUIC remote of the WebTransport session).
    /// `Origin` is only a header, so failed requests are charged to this, not to the origin.
    pub peer: IpAddr,
    /// `Origin` header.
    pub origin: &'a str,
    /// Route name.
    pub route: &'a str,
    /// Sealed join grant.
    pub grant: &'a [u8],
    /// Content hash the browser package runs.
    pub content_hash: [u8; 32],
}

/// An admitted session; give it back to [`HubAdmission::release`] when the session ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionTicket {
    /// Route admitted to.
    pub route: String,
    /// The grant's server key, which the browser client pins.
    pub server_key: ServerKey,
    /// The grant id.
    pub grant_id: u64,
    /// A hash binding the session to its grant (the peer identity of the gateway session).
    pub identity: [u8; 32],
}

/// Counters of [`HubAdmission`], one per refusal code.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionStats {
    /// Sessions admitted.
    pub admitted: u64,
    /// `web_origin_denied`.
    pub origin_denied: u64,
    /// `web_rate_limited` (both limits).
    pub rate_limited: u64,
    /// Of `rate_limited`: refused because the peer spent its failure budget (the MAC did not run).
    pub peer_rate_limited: u64,
    /// `web_route_unknown`.
    pub unknown_route: u64,
    /// `web_grant_invalid`.
    pub grant_invalid: u64,
    /// `web_grant_expired`.
    pub grant_expired: u64,
    /// `web_grant_reused`.
    pub grant_reused: u64,
    /// `web_binding_mismatch`.
    pub binding_mismatch: u64,
    /// `web_route_full`.
    pub route_full: u64,
}

/// The hub's admission check for browser sessions (spec 141 § 7, ADR-11806). Order: origin, the
/// peer's failure budget (refused without the MAC once spent), route, grant MAC, binding, expiry,
/// reuse, route quota, then the origin's admission bucket. A refusal from the route lookup, the
/// MAC, the binding, expiry or reuse is charged to the peer. A full route and an empty origin
/// bucket are not. The origin bucket is spent only by a grant that passed every check, so a client
/// that sends the game's public `Origin` with forged grants cannot lock real players out.
/// Refusals carry only a code; no grant bytes, MAC or secret.
#[derive(Debug)]
pub struct HubAdmission {
    config: AdmissionConfig,
    secret: HubSecret,
    sessions: BTreeMap<String, u32>,
    buckets: BTreeMap<String, (u32, u64)>,
    peers: BTreeMap<u128, (u32, u64)>,
    last_prune_s: Option<u64>,
    used: BTreeSet<(u64, u64)>,
    stats: AdmissionStats,
}

/// Refills a token bucket `(tokens, last refill second)` to `now_s`.
fn refill(bucket: &mut (u32, u64), burst: u32, refill_s: u64, now_s: u64) {
    let refill_s = refill_s.max(1);
    let earned = now_s.saturating_sub(bucket.1) / refill_s;
    if earned > 0 {
        bucket.0 = (u64::from(bucket.0) + earned).min(u64::from(burst)) as u32;
        bucket.1 += earned * refill_s;
    }
}

/// The budget key of a client address: the IPv4 address, or the IPv6 /64 (one host's usual
/// allocation). IPv4-mapped IPv6 addresses count as IPv4.
fn peer_key(peer: IpAddr) -> u128 {
    match peer.to_canonical() {
        IpAddr::V4(v4) => u128::from(u32::from(v4)),
        IpAddr::V6(v6) => u128::from(v6) & (u128::MAX << 64),
    }
}

impl HubAdmission {
    /// An admission check with `config` and `secret`.
    pub fn new(config: AdmissionConfig, secret: HubSecret) -> Self {
        Self {
            config,
            secret,
            sessions: BTreeMap::new(),
            buckets: BTreeMap::new(),
            peers: BTreeMap::new(),
            last_prune_s: None,
            used: BTreeSet::new(),
            stats: AdmissionStats::default(),
        }
    }

    /// Mints a sealed grant with this hub's secret (the hub's discovery endpoint calls this).
    pub fn mint(&self, grant: &JoinGrant) -> Option<Vec<u8>> {
        grant.seal(&self.secret)
    }

    /// Counters.
    pub fn stats(&self) -> AdmissionStats {
        self.stats
    }

    /// Live sessions on `route`.
    pub fn sessions(&self, route: &str) -> u32 {
        self.sessions.get(route).copied().unwrap_or(0)
    }

    /// Peers whose failure budgets are tracked (bounded by [`MAX_PREAUTH_PEERS`] plus the shared
    /// overflow budget).
    pub fn tracked_peers(&self) -> usize {
        self.peers.len()
    }

    fn take_token(&mut self, origin: &str, now_s: u64) -> bool {
        let burst = self.config.opens_burst;
        let entry = self.buckets.entry(origin.to_owned()).or_insert((burst, now_s));
        refill(entry, burst, self.config.refill_s, now_s);
        if entry.0 == 0 {
            return false;
        }
        entry.0 -= 1;
        true
    }

    /// The key whose failure budget `peer` uses: its own, or the shared overflow budget when the
    /// table is full of peers that still have failures on their budget (pruned at most once per
    /// hub second, so a spread-out flood costs one scan per second, not one per request).
    fn peer_slot(&mut self, peer: IpAddr, now_s: u64) -> u128 {
        let key = peer_key(peer);
        if self.peers.contains_key(&key) || self.peers.len() < MAX_PREAUTH_PEERS {
            return key;
        }
        if self.last_prune_s != Some(now_s) {
            self.last_prune_s = Some(now_s);
            let (burst, refill_s) = (self.config.peer_failures_burst, self.config.peer_failure_refill_s);
            self.peers.retain(|_, bucket| {
                refill(bucket, burst, refill_s, now_s);
                bucket.0 < burst
            });
        }
        if self.peers.len() < MAX_PREAUTH_PEERS {
            key
        } else {
            OVERFLOW_PEER
        }
    }

    /// True while the peer behind `key` may still fail.
    fn peer_may_try(&mut self, key: u128, now_s: u64) -> bool {
        let burst = self.config.peer_failures_burst;
        let bucket = self.peers.entry(key).or_insert((burst, now_s));
        refill(bucket, burst, self.config.peer_failure_refill_s, now_s);
        bucket.0 > 0
    }

    fn charge_peer(&mut self, key: u128) {
        if let Some(bucket) = self.peers.get_mut(&key) {
            bucket.0 = bucket.0.saturating_sub(1);
        }
    }

    /// Checks `req` at hub second `now_s`.
    pub fn admit(&mut self, req: &AdmissionRequest<'_>, now_s: u64) -> Result<AdmissionTicket, WebNetError> {
        let result = self.check(req, now_s);
        let s = &mut self.stats;
        match &result {
            Ok(_) => s.admitted += 1,
            Err(WebNetError::OriginDenied) => s.origin_denied += 1,
            Err(WebNetError::RateLimited) => s.rate_limited += 1,
            Err(WebNetError::UnknownRoute) => s.unknown_route += 1,
            Err(WebNetError::GrantExpired) => s.grant_expired += 1,
            Err(WebNetError::GrantReused) => s.grant_reused += 1,
            Err(WebNetError::BindingMismatch) => s.binding_mismatch += 1,
            Err(WebNetError::RouteFull) => s.route_full += 1,
            Err(_) => s.grant_invalid += 1,
        }
        result
    }

    fn check(&mut self, req: &AdmissionRequest<'_>, now_s: u64) -> Result<AdmissionTicket, WebNetError> {
        if !self.config.allowed_origins.iter().any(|o| o == req.origin) {
            return Err(WebNetError::OriginDenied);
        }
        let peer = self.peer_slot(req.peer, now_s);
        if !self.peer_may_try(peer, now_s) {
            self.stats.peer_rate_limited += 1;
            return Err(WebNetError::RateLimited);
        }
        let (route, grant) = match self.verify(req, now_s) {
            Ok(checked) => checked,
            Err(error) => {
                self.charge_peer(peer);
                return Err(error);
            }
        };
        let live = self.sessions.get(&route.name).copied().unwrap_or(0);
        if live >= route.max_sessions {
            return Err(WebNetError::RouteFull);
        }
        if !self.take_token(req.origin, now_s) {
            return Err(WebNetError::RateLimited);
        }
        *self.sessions.entry(route.name.clone()).or_insert(0) += 1;
        self.used.insert((grant.not_after_s, grant.grant_id));
        let identity = *blake3::keyed_hash(&self.secret.0, req.grant).as_bytes();
        Ok(AdmissionTicket {
            route: route.name,
            server_key: grant.server_key,
            grant_id: grant.grant_id,
            identity,
        })
    }

    /// Route, grant MAC, binding, expiry and reuse: every refusal a client can cause by what it
    /// sends (charged to its peer budget).
    fn verify(
        &mut self,
        req: &AdmissionRequest<'_>,
        now_s: u64,
    ) -> Result<(RouteConfig, JoinGrant), WebNetError> {
        let route = self
            .config
            .routes
            .iter()
            .find(|r| r.name == req.route)
            .ok_or(WebNetError::UnknownRoute)?
            .clone();
        let grant = JoinGrant::open(req.grant, &self.secret)?;
        if grant.route != route.name
            || grant.origin != req.origin
            || grant.content_hash != route.content_hash
            || req.content_hash != route.content_hash
            || grant.server_key != route.server_key
        {
            return Err(WebNetError::BindingMismatch);
        }
        if now_s > grant.not_after_s || grant.not_after_s - now_s > self.config.max_grant_lifetime_s {
            return Err(WebNetError::GrantExpired);
        }
        self.used.retain(|&(not_after, _)| not_after >= now_s);
        if self.used.iter().any(|&(_, id)| id == grant.grant_id) {
            return Err(WebNetError::GrantReused);
        }
        Ok((route, grant))
    }

    /// Gives a session's quota back.
    pub fn release(&mut self, ticket: &AdmissionTicket) {
        if let Some(live) = self.sessions.get_mut(&ticket.route) {
            *live = live.saturating_sub(1);
        }
    }
}
