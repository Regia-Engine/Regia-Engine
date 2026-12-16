// SPDX-License-Identifier: MPL-2.0
//! `net.lobby_hub_policy` (ADR-11065): hostile request sequences against a lobby hub core with a
//! request policy installed.
//!
//! An input is framed records; each record is a session byte (four sessions) then a hub message in
//! its wire form. Every request is applied to a `HubServer` that holds a `GameProtocolPolicy`
//! (a fixed game id, protocol `17`, a display-text check), then the directory is flushed and drained.
//! A bug is a listed lobby or a flushed card that fails the policy, or a refusal by the policy
//! that changed the directory generation or a room. The output is the listed lobbies in a canonical
//! form (deterministic: a fixed invite secret, a clock stepped per record).

use std::collections::BTreeMap;

use regia_net::lobby::hub::{
    GameProtocolPolicy, HubError, HubEvent, HubMessage, HubRequest, HubServer, HubSettings,
};
use regia_net::lobby::{LobbyId, LobbySpec, LobbyVisibility, MemberId};
use regia_net::wire::{WireReader, WireWriter};

use super::{BUG_PREFIX, FuzzInput, FuzzTarget};

/// Records one input holds at most.
const MAX_RECORDS: usize = 64;
/// Sessions the input addresses.
const SESSIONS: u8 = 4;
/// Lobby ids checked for changes (ids are sequential from 1; an input makes at most 64).
const CHECKED_LOBBIES: u64 = 66;

fn policy() -> GameProtocolPolicy {
    GameProtocolPolicy {
        game_key: "regia.game".into(),
        game: "partner-game".into(),
        protocol_key: "regia.protocol".into(),
        allowed: vec!["17".into()],
        other_games: false,
        text: Some(|v| {
            !v.chars().any(|c| {
                c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
        }),
    }
}

fn frame(records: &[Vec<u8>]) -> Vec<u8> {
    let mut w = WireWriter::new();
    w.u8(u8::try_from(records.len()).unwrap_or(u8::MAX));
    for r in records.iter().take(usize::from(u8::MAX)) {
        let _ = w.bytes_u16(r, usize::from(u16::MAX));
    }
    w.finish()
}

fn unframe(b: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let mut r = WireReader::new(b);
    let count = usize::from(r.u8().map_err(|e| e.to_string())?);
    if count == 0 || count > MAX_RECORDS {
        return Err(format!("{count} records: 1..={MAX_RECORDS}"));
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(
            r.bytes_u16(usize::from(u16::MAX))
                .map_err(|e| e.to_string())?
                .to_vec(),
        );
    }
    r.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

fn record(session: u8, request: HubRequest) -> Vec<u8> {
    let mut out = vec![session];
    out.extend(request.to_bytes().unwrap_or_default());
    out
}

fn data(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

/// A release listing, an old one, a downgrade, a deletion, bad text, a join, a list and a leave.
fn fixture() -> Vec<u8> {
    let create = |request, pairs: &[(&str, &str)]| HubRequest::Create {
        request,
        visibility: LobbyVisibility::Public,
        max_members: 8,
        joinable: true,
        data: data(pairs),
    };
    let lobby = LobbyId(1);
    let records = vec![
        record(
            0,
            create(
                1,
                &[
                    ("regia.game", "partner-game"),
                    ("regia.protocol", "17"),
                    ("name", "Ice"),
                ],
            ),
        ),
        record(
            1,
            create(2, &[("regia.game", "partner-game"), ("regia.protocol", "16")]),
        ),
        record(
            0,
            HubRequest::SetData {
                lobby,
                key: "regia.protocol".into(),
                value: Some("16".into()),
            },
        ),
        record(
            0,
            HubRequest::SetData {
                lobby,
                key: "regia.protocol".into(),
                value: None,
            },
        ),
        record(
            0,
            HubRequest::SetData {
                lobby,
                key: "name".into(),
                value: Some("a\u{202e}b".into()),
            },
        ),
        record(
            2,
            HubRequest::Join {
                request: 3,
                lobby,
                token: None,
            },
        ),
        record(
            2,
            HubRequest::SetMemberData {
                lobby,
                key: "name".into(),
                value: Some("x\u{2066}".into()),
            },
        ),
        record(
            3,
            HubRequest::List {
                request: 4,
                dir_gen: 0,
                presence_gen: 0,
            },
        ),
        record(3, HubRequest::ListOnce { request: 5 }),
        record(2, HubRequest::Leave { lobby }),
    ];
    frame(&records)
}

/// Every room's data by id (the ids an input can reach).
fn rooms(core: &HubServer) -> BTreeMap<u64, BTreeMap<String, String>> {
    (1..=CHECKED_LOBBIES)
        .filter_map(|id| core.lobby_info(LobbyId(id)).map(|info| (id, info.data)))
        .collect()
}

fn apply(core: &mut HubServer, member: MemberId, request: HubRequest, now: u64) -> Result<(), HubError> {
    match request {
        HubRequest::Hello { .. } | HubRequest::Heartbeat => core.heartbeat(member, now),
        HubRequest::List {
            dir_gen,
            presence_gen,
            ..
        } => {
            core.check_list(Some(member), now)?;
            core.note_cursor(member, dir_gen, presence_gen);
            core.flush_member(member);
            Ok(())
        }
        HubRequest::ListOnce { .. } => {
            core.check_list(None, now)?;
            drop(core.list_once_pages());
            Ok(())
        }
        HubRequest::WatchPresence(watch) => core.set_watch_presence(member, watch, now),
        HubRequest::SetPresence(p) => core.set_presence(member, p, now),
        HubRequest::SetFriends(list) => core.set_friends(member, &list, now),
        HubRequest::Create {
            visibility,
            max_members,
            joinable,
            data,
            ..
        } => core
            .create(
                member,
                &LobbySpec {
                    visibility,
                    max_members,
                    data,
                    joinable,
                },
                now,
            )
            .map(|_| ()),
        HubRequest::Join { lobby, token, .. } => core.join(member, lobby, token, now),
        HubRequest::Leave { lobby } => {
            core.leave(member, lobby, now);
            Ok(())
        }
        HubRequest::SetData { lobby, key, value } => {
            core.set_data(member, lobby, &key, value.as_deref(), now)
        }
        HubRequest::SetMemberData { lobby, key, value } => {
            core.set_member_data(member, lobby, &key, value.as_deref(), now)
        }
        HubRequest::SetJoinable { lobby, joinable } => core.set_joinable(member, lobby, joinable, now),
        HubRequest::SetServer { lobby, server } => core.confirm_session(member, lobby, server, now),
        HubRequest::Invite { lobby, handle } => core.invite(member, lobby, &handle, now).map(|_| ()),
        HubRequest::Mute {
            lobby,
            member: target,
            muted,
        } => core.mute(member, lobby, target, muted, now),
        HubRequest::Chat { scope, text } => core.chat(member, scope, &text, now),
        HubRequest::Offer { lobby, offer } => core.offer_reach(member, lobby, offer, now),
        HubRequest::AskReach { lobby, offer } => core.ask_reach(member, lobby, offer, now),
        HubRequest::Approve {
            lobby,
            member: target,
            approve,
        } => core.approve(member, lobby, target, approve, now).map(|_| ()),
        HubRequest::ReachDone {
            lobby,
            path,
            punch_attempts,
        } => core.reach_done(member, lobby, path, punch_attempts, now),
        // The v0.7.2 dedicated-server calls. A delegated create runs the policy's `Create` view.
        HubRequest::CreateDelegated {
            visibility,
            max_members,
            joinable,
            data,
            server_key,
            ..
        } => core
            .create_delegated(
                member,
                &LobbySpec {
                    visibility,
                    max_members,
                    data,
                    joinable,
                },
                server_key,
                now,
            )
            .map(|_| ()),
        HubRequest::RegisterServer { presence } => core.register_server(member, &presence, now),
        HubRequest::RevokeBinding { server_key, serial } => {
            core.revoke_binding(member, server_key, serial, now)
        }
        HubRequest::SetReachMode { lobby, relay_only } => core.set_reach_mode(member, lobby, relay_only, now),
        HubRequest::SetBans { lobby, keys } => core.set_bans(member, lobby, &keys, now),
        HubRequest::CloseLobby { lobby } => core.close_lobby(member, lobby, now),
        // `AnnounceWire` is the host's (the dialect, not core state); later variants change nothing here.
        _ => Ok(()),
    }
}

fn load(b: &[u8]) -> Result<Vec<u8>, String> {
    let records = unframe(b)?;
    let policy = policy();
    let mut core = HubServer::with_secret(HubSettings::default(), [0x3C; 32]);
    core.set_request_policy(policy.clone());
    let members: Vec<MemberId> = (0..SESSIONS)
        .map(|i| core.connect(&format!("s{i}"), 0).map_err(|e| e.code().to_owned()))
        .collect::<Result<_, _>>()?;
    for (step, record) in records.iter().enumerate() {
        let now = 7 * (step as u64 + 1);
        let (&session, bytes) = record.split_first().ok_or("an empty record")?;
        let member = members[usize::from(session % SESSIONS)];
        let HubMessage::Request(request) = HubMessage::decode_bounded(bytes).map_err(|e| e.to_string())?
        else {
            return Err("an event, not a request".into());
        };
        let before = (core.generations().0, rooms(&core));
        if let Err(HubError::Policy(code)) = apply(&mut core, member, request, now)
            && (core.generations().0, rooms(&core)) != before
        {
            return Err(format!(
                "{BUG_PREFIX}a request the policy refused ({code}) changed the hub"
            ));
        }
        for card in core.lobbies() {
            if policy.check_data(&card.data).is_err() {
                return Err(format!("{BUG_PREFIX}listed lobby {} fails the policy", card.id.0));
            }
        }
        core.flush();
        for m in &members {
            for event in core.take_events(*m) {
                if let HubEvent::Directory(page) = event
                    && page.lobbies.iter().any(|c| policy.check_data(&c.data).is_err())
                {
                    return Err(format!("{BUG_PREFIX}a flushed card fails the policy"));
                }
            }
        }
    }
    let mut w = WireWriter::new();
    for card in core.lobbies() {
        w.u64(card.id.0);
        for (k, v) in &card.data {
            let _ = w.bytes_u16(k.as_bytes(), usize::from(u16::MAX));
            let _ = w.bytes_u16(v.as_bytes(), usize::from(u16::MAX));
        }
    }
    Ok(w.finish())
}

/// The ADR-11065 target.
pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "net.lobby_hub_policy",
        format: None,
        format_version: regia_net::lobby::hub::HUB_WIRE_VERSION,
        round_trip: false,
        input: FuzzInput::Bytes { fixture, load },
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fixture loads; only the release listing is left listed.
    #[test]
    fn the_fixture_leaves_only_the_release_listing() {
        let out = load(&fixture()).expect("loads");
        let mut r = WireReader::new(&out);
        assert_eq!(r.u64().ok(), Some(1), "lobby 1 is listed");
        assert_eq!(load(&fixture()), Ok(out), "deterministic");
    }

    /// A cut input and an event record are refused, not bugs.
    #[test]
    fn bad_inputs_are_refused() {
        let mut cut = fixture();
        cut.truncate(cut.len() / 2);
        assert!(load(&cut).is_err_and(|e| !e.starts_with(BUG_PREFIX)));
        let event = HubEvent::ListDone { request: 1 }.to_bytes().expect("encodes");
        let mut rec = vec![0];
        rec.extend(event);
        assert!(load(&frame(&[rec])).is_err_and(|e| !e.starts_with(BUG_PREFIX)));
    }
}
