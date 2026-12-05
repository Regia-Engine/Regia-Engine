// SPDX-License-Identifier: MPL-2.0
//! Stateful hub admission and sleeping-client schedules (ADR-11098).
use super::{BUG_PREFIX, FuzzInput, FuzzTarget};
use regia_net::lobby::hub::{HubServer, HubSettings, HubWire, ReachKind, ReachOffer};
use regia_net::lobby::{LobbyId, LobbySpec, LobbyVisibility};
use regia_net::nat::{Candidate, CandidateKind};
use regia_net::{ClientConfig, CryptoMode, LoopbackNet, NetClient, NetServer, ServerConfig};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};

// Length-framed sequences keep truncated/hostile headers testable in the shared registry.
fn records(bytes: &[u8], width: usize, cap: usize) -> Result<&[u8], String> {
    let Some(header) = bytes.first_chunk::<2>() else {
        return Err("missing operation count".into());
    };
    let count = usize::from(u16::from_be_bytes(*header));
    if count == 0 || count > cap || bytes.len() != 2 + count * width {
        return Err(format!("expected 1..={cap} complete operations of {width} bytes"));
    }
    Ok(&bytes[2..])
}
fn admission_fixture() -> Vec<u8> {
    // Create two rooms per block, reject the third, then join/ask/approve/expire.
    let mut out = 8u16.to_be_bytes().to_vec();
    out.extend([
        0, 0, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 1, 3, 0, 0, 2, 3, 0, 0, 3, 3, 0, 0, 8, 3, 1, 0, 6, 0, 0, 255,
    ]);
    out
}
fn retain_pending(hub: &HubServer, charges: &mut BTreeMap<regia_net::lobby::MemberId, usize>) {
    let live: Vec<_> = hub
        .joins()
        .into_iter()
        .filter(|j| j.state == "asked" || j.state == "planned")
        .map(|j| j.member)
        .collect();
    charges.retain(|member, _| live.contains(member));
}

fn admission(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let bytes = records(bytes, 4, 256)?;
    let mut h = HubServer::with_secret(
        HubSettings {
            max_members: 250,
            ..HubSettings::default()
        },
        [31; 32],
    );
    let members: Vec<_> = (0..16u8)
        .map(|i| {
            let m = h.connect(&format!("m{i}"), 0);
            if let Ok(m) = m {
                h.set_member_address(m, IpAddr::from([198, 51, 100, i / 4]));
            }
            m
        })
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    let mut charged = BTreeMap::new();
    let mut blocks: Vec<usize> = (0..16).map(|i| i / 4).collect();
    let mut pending = BTreeMap::new();
    let mut now = 0u64;
    let mapped = {
        // `ReachOffer` is `non_exhaustive` (ADR-10378): another crate assigns its fields.
        let mut offer = ReachOffer::default();
        offer.candidates = vec![Candidate::new(
            CandidateKind::Mapped,
            SocketAddr::from(([203, 0, 113, 1], 7777)),
        )];
        offer
    };
    let (ops, _) = bytes.as_chunks::<4>();
    for &[op, who, which, delta] in ops {
        now += u64::from(delta) * 25;
        h.expire_reach(now);
        retain_pending(&h, &mut pending);
        let index = usize::from(who % 16);
        let member = members[index];
        let lobby = LobbyId(u64::from(which % 32) + 1);
        match op % 9 {
            0 => {
                if let Ok(l) = h.create(
                    member,
                    &LobbySpec {
                        max_members: 250,
                        visibility: if which.is_multiple_of(2) {
                            LobbyVisibility::Public
                        } else {
                            LobbyVisibility::Private
                        },
                        ..LobbySpec::default()
                    },
                    now,
                ) {
                    charged.insert(l, blocks[index]);
                    let _ = h.offer_reach(member, l, mapped.clone(), now);
                }
            }
            1 => {
                let _ = h.join(member, lobby, None, now);
            }
            2 => {
                if h.ask_reach(member, lobby, ReachOffer::default(), now).is_ok() {
                    pending.entry(member).or_insert(blocks[index]);
                }
            }
            3 => {
                if let Some(room) = h.lobby_info(lobby) {
                    let _ = h.approve(room.owner, lobby, member, true, now);
                }
            }
            4 => h.leave(member, lobby, now),
            5 => {
                let _ = h.reach_done(member, lobby, ReachKind::Mapped, 0, now);
            }
            6 => {
                let _ = h.heartbeat(member, now);
            }
            7 => {
                if let Some(l) = h.lobby_info(lobby) {
                    h.leave(l.owner, lobby, now);
                }
            }
            _ => {
                blocks[index] = usize::from(which % 4);
                h.set_member_address(member, IpAddr::from([198, 51, 100, which % 4]));
            }
        }
        retain_pending(&h, &mut pending);
        if h.load().pending_asks != pending.len() {
            return Err(format!("{BUG_PREFIX}pending allocation model diverged"));
        }
        charged.retain(|l, _| h.lobby_info(*l).is_some());
        for block in 0..4 {
            if charged.values().filter(|b| **b == block).count() > 2 {
                return Err(format!("{BUG_PREFIX}address lobby charge exceeded"));
            }
            if pending.values().filter(|source| **source == block).count() > 4 {
                return Err(format!("{BUG_PREFIX}address pending ask budget exceeded"));
            }
        }
        for m in &members {
            drop(h.take_events(*m));
        }
    }
    // The longest pending lifetime: a Planned row lives at least a punch session (ADR-12289).
    let lifetime = h
        .load()
        .ask_timeout_ms
        .max(regia_net::nat::NAT_SESSION_LIFETIME_MS);
    h.expire_reach(now + lifetime);
    if h.load().pending_asks != 0 {
        return Err(format!("{BUG_PREFIX}abandoned asks survived their deadline"));
    }
    Ok(h.report().lobbies.to_le_bytes().to_vec())
}

fn poll_fixture() -> Vec<u8> {
    vec![0, 4, 0, 0, 20, 0, 78, 32, 255, 255]
}
fn polling(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let bytes = records(bytes, 2, 32)?;
    let net = LoopbackNet::new();
    let addr = SocketAddr::from(([198, 51, 100, 1], 7810));
    let mut server = NetServer::<HubWire, _>::with_secret(
        net.bind(addr).map_err(|e| e.to_string())?,
        ServerConfig {
            crypto: CryptoMode::Required,
            ..ServerConfig::default()
        },
        [32; 32],
    );
    let mut client = NetClient::<HubWire, _>::connect(
        net.bind(SocketAddr::from(([198, 51, 100, 2], 7811)))
            .map_err(|e| e.to_string())?,
        addr,
        ClientConfig {
            crypto: CryptoMode::Required,
            ..ClientConfig::default()
        },
        &(),
    )
    .map_err(|e| e.to_string())?;
    let mut now = 0;
    for _ in 0..100 {
        now += 10;
        client.update(now);
        server.update(now);
    }
    if !client.is_connected() {
        return Err(format!("{BUG_PREFIX}fixture handshake failed"));
    }
    // Anchor the model's startup-grace floor at the server's admission timestamp (which is not
    // earlier than the client's join-send anchor, ADR-11739): once the server's grace has
    // passed and no game data arrived, an over-timeout poll gap cannot leave the client alive.
    let Some(admitted_ms) = server.session().peers().next().map(|p| p.joined_ms) else {
        return Err(format!("{BUG_PREFIX}fixture server missing admitted peer"));
    };
    let policy = ClientConfig::default().timeouts();
    let (gaps, _) = bytes.as_chunks::<2>();
    for gap in gaps {
        let gap = u64::from(u16::from_be_bytes(*gap));
        // Authenticated backlog: produce server packets while the client socket is unread.
        server.update(now + gap.min(1));
        now += gap;
        let connected = client.is_connected();
        client.receive(now);
        let past_grace = now.saturating_sub(admitted_ms) >= policy.start_grace_ms;
        if connected && gap >= policy.timeout_ms && past_grace && client.is_connected() {
            return Err(format!("{BUG_PREFIX}stale backlog revived an over-timeout poll"));
        }
        client.flush(now);
        server.update(now);
    }
    Ok(vec![u8::from(client.is_connected())])
}

pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![
        FuzzTarget {
            name: "net.hub_admission",
            format: None,
            format_version: 1,
            round_trip: false,
            input: FuzzInput::Bytes {
                fixture: admission_fixture,
                load: admission,
            },
        },
        FuzzTarget {
            name: "net.client_poll_gap",
            format: None,
            format_version: 1,
            round_trip: false,
            input: FuzzInput::Bytes {
                fixture: poll_fixture,
                load: polling,
            },
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixtures_are_deterministic() {
        for target in targets() {
            if let FuzzInput::Bytes { fixture, load } = target.input {
                assert_eq!(load(&fixture()), load(&fixture()));
                assert!(load(&fixture()).is_ok());
            }
        }
    }

    #[test]
    fn client_poll_gap_enforces_admission_grace_floor() {
        // Server admits at t=30 ms while the handshake loop finishes at t=1000 ms.
        // Gaps [9035, 20000] land at t=30035 ms: past server admission + 30000 ms grace
        // (30030 ms), before Accept-anchored grace (30040 ms) and the old 1000 ms window.
        let mut input = 2u16.to_be_bytes().to_vec();
        input.extend(9_035u16.to_be_bytes());
        input.extend(20_000u16.to_be_bytes());
        assert_eq!(
            polling(&input),
            Ok(vec![0]),
            "client must disconnect once the server's admission grace floor has passed"
        );
    }
}
