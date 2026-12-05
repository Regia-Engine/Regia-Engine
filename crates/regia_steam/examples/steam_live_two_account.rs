// SPDX-License-Identifier: MPL-2.0
//! Live two-account Steam check (KI-NT-048, KI-NT-049, KI-NT-050, KI-NT-052; ADR-10123).
//!
//! Two machines, two signed-in Steam accounts, Valve's public test app 480. One process runs as
//! `host`, the other as `guest`:
//!
//! ```text
//! steam_live_two_account host  <log>              # prints `LIVE_LOBBY <id>`
//! steam_live_two_account guest <log> <lobby id>
//! ```
//!
//! The host creates a public lobby through regia's lobby backend, waits for the guest, then sets
//! the lobby's game server (`LobbyBackend::set_server`, which also fills `SetLobbyGameServer`)
//! and clears it (`LobbyBackend::clear_server`, KI-NT-050). The guest reads both states back on
//! its own client. Then the guest issues Steam auth tickets for the host; the host checks them
//! through `LiveSteamTickets` (`BeginAuthSession` + `ValidateAuthTicketResponse`), the guest
//! cancels one (the live `AuthTicketCancelled` mapping, KI-NT-048) and finally "restarts": it
//! issues a new ticket and cancels the old one, and the host begins the new one, so the restart
//! path's cancel matching runs against real Steam answers.
//!
//! Every Steam callback either side receives is logged (`process_callbacks`), with Steam ids as
//! account tags (FNV-1a), never raw. Nothing here reads, prints or stores credentials. Each `check`
//! line is `ok=1` or `ok=0`; the last line is `RESULT PASS` or `RESULT FAIL <failed checks>`.
//! The process exits 0 only on PASS, 1 on FAIL and 2 when Steam is not ready or the arguments are
//! wrong.
//!
//! Built only with the `steamworks` feature (see the crate README); the run needs a running,
//! signed-in Steam client and `steam_appid.txt` (480) in the working directory.

use std::fs::File;
use std::io::Write as _;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use regia_net::lobby::{LobbyBackend, LobbyEvent, LobbyId, LobbyServer, LobbySpec, LobbyVisibility};
use regia_net::ticket::{JoinTicketCheck, TicketVerdict};
use regia_steam::real_run::account_tag;
use regia_steam::{AppId, LiveSteamTickets, RealBackend, SteamBackend, SteamId, encode_steam_auth_ticket};

/// Valve's Spacewar test app.
const APP: u32 = 480;
/// The documentation address (RFC 5737 TEST-NET-2) the host advertises; nothing listens there.
const FAKE_SERVER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 7), 27015);
/// How long one phase may wait for the other side.
const PHASE_TIMEOUT: Duration = Duration::from_secs(90);
/// How long the host listens for late answers after the restart.
const SETTLE: Duration = Duration::from_secs(12);
/// Lobby data key the host writes its phase into.
const PHASE: &str = "live.phase";
/// Member data key the guest acknowledges a phase with.
const ACK: &str = "live.ack";
/// Member data key carrying the guest's current ticket frame (hex).
const TICKET: &str = "live.ticket";

struct Log {
    role: &'static str,
    start: Instant,
    file: File,
    failed: Vec<String>,
}

impl Log {
    /// Writes one line to stdout and the log file, every individual Steam id in it as its tag.
    fn line(&mut self, text: &str) {
        let line = format!(
            "t={:07} role={} {}",
            self.start.elapsed().as_millis(),
            self.role,
            redact_steam_ids(text)
        );
        println!("{line}");
        let _ = writeln!(self.file, "{line}");
        let _ = self.file.flush();
    }

    fn check(&mut self, name: &str, ok: bool, detail: &str) {
        self.line(&format!("check {name} ok={} {detail}", u8::from(ok)));
        if !ok {
            self.failed.push(name.to_owned());
        }
    }
}

fn tag(id: u64) -> String {
    account_tag(SteamId(id))
}

/// Upper 32 bits of an individual account's SteamID64 in the public universe (universe 1,
/// account type 1, instance 1). Lobby ids carry another type and are left alone.
const INDIVIDUAL_ID_HIGH: u64 = 0x0110_0001;

/// Replaces every decimal individual-account SteamID64 in `text` by its account tag, so that
/// `Debug` text of any callback or lobby event never puts a raw Steam id in a log. Digit runs of
/// another length or kind (lobby ids, times, ports, addresses) stay as they are.
fn redact_steam_ids(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(|c: char| c.is_ascii_digit()) {
        out.push_str(&rest[..start]);
        let run = &rest[start..];
        let len = run.find(|c: char| !c.is_ascii_digit()).unwrap_or(run.len());
        let digits = &run[..len];
        match digits.parse::<u64>() {
            Ok(id) if len == 17 && id >> 32 == INDIVIDUAL_ID_HIGH => out.push_str(&tag(id)),
            _ => out.push_str(digits),
        }
        rest = &run[len..];
    }
    out.push_str(rest);
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

/// One callback as a log line, Steam ids as tags.
fn describe(cb: &steamworks::CallbackResult) -> String {
    use steamworks::CallbackResult as C;
    match cb {
        C::AuthSessionTicketResponse(r) => format!(
            "AuthSessionTicketResponse ticket={:?} result={:?}",
            r.ticket, r.result
        ),
        C::ValidateAuthTicketResponse(r) => format!(
            "ValidateAuthTicketResponse from={} owner={} response={:?}",
            tag(r.steam_id.raw()),
            tag(r.owner_steam_id.raw()),
            r.response
        ),
        C::LobbyCreated(r) => format!("LobbyCreated result={} lobby={}", r.result, r.lobby.raw()),
        C::LobbyEnter(r) => format!(
            "LobbyEnter lobby={} blocked={} response={:?}",
            r.lobby.raw(),
            r.blocked,
            r.chat_room_enter_response
        ),
        C::LobbyDataUpdate(r) => format!(
            "LobbyDataUpdate lobby={} member={} success={}",
            r.lobby.raw(),
            if r.member.raw() == r.lobby.raw() {
                "lobby".to_owned()
            } else {
                tag(r.member.raw())
            },
            r.success
        ),
        C::LobbyChatUpdate(r) => format!(
            "LobbyChatUpdate lobby={} changed={} by={} state={:?}",
            r.lobby.raw(),
            tag(r.user_changed.raw()),
            tag(r.making_change.raw()),
            r.member_state_change
        ),
        C::LobbyChatMsg(r) => format!("LobbyChatMsg lobby={} from={}", r.lobby.raw(), tag(r.user.raw())),
        C::GameOverlayActivated(r) => format!("GameOverlayActivated active={}", r.active),
        C::PersonaStateChange(r) => format!(
            "PersonaStateChange who={} flags={:?}",
            tag(r.steam_id.raw()),
            r.flags
        ),
        C::SteamServersConnected(_) => "SteamServersConnected".to_owned(),
        C::SteamServersDisconnected(r) => format!("SteamServersDisconnected reason={:?}", r.reason),
        C::SteamServerConnectFailure(r) => format!("SteamServerConnectFailure reason={:?}", r.reason),
        other => format!("{other:?}").chars().take(160).collect(),
    }
}

struct Side {
    client: steamworks::Client,
    lobbies: Arc<dyn LobbyBackend>,
    me: u64,
    log: Log,
    /// `ValidateAuthTicketResponse`s not consumed yet: (Steam id, response).
    answers: Vec<(u64, String)>,
    /// `GetAuthSessionTicketResponse`s seen: (ticket handle, result).
    ticket_ready: Vec<(steamworks::AuthTicket, String)>,
}

impl Side {
    /// One round: every Steam callback logged, then regia's lobby events logged and returned.
    fn pump(&mut self) -> Vec<LobbyEvent> {
        let mut lines = Vec::new();
        let answers = &mut self.answers;
        let ready = &mut self.ticket_ready;
        self.client.process_callbacks(|cb| {
            if let steamworks::CallbackResult::ValidateAuthTicketResponse(r) = &cb {
                answers.push((r.steam_id.raw(), format!("{:?}", r.response)));
            }
            if let steamworks::CallbackResult::AuthSessionTicketResponse(r) = &cb {
                ready.push((r.ticket, format!("{:?}", r.result)));
            }
            lines.push(describe(&cb));
        });
        for line in lines {
            self.log.line(&format!("callback {line}"));
        }
        let events = self.lobbies.poll();
        for event in &events {
            // `Log::line` redacts the Steam ids in the event's debug text (both accounts).
            self.log.line(&format!("lobby_event {event:?}"));
        }
        events
    }

    /// Pumps until `done` answers `Some`, or the phase times out.
    fn wait<T>(
        &mut self,
        what: &str,
        mut done: impl FnMut(&mut Self, &[LobbyEvent]) -> Option<T>,
    ) -> Option<T> {
        let start = Instant::now();
        while start.elapsed() < PHASE_TIMEOUT {
            let events = self.pump();
            if let Some(value) = done(self, &events) {
                return Some(value);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.log.line(&format!("timeout waiting={what}"));
        self.log.failed.push(format!("timeout_{what}"));
        None
    }

    /// Pumps for `time`, logging everything.
    fn settle(&mut self, time: Duration) {
        let start = Instant::now();
        while start.elapsed() < time {
            self.pump();
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn sl(lobby: LobbyId) -> steamworks::LobbyId {
        steamworks::LobbyId::from_raw(lobby.0)
    }

    fn lobby_data(&self, lobby: LobbyId, key: &str) -> String {
        self.client
            .matchmaking()
            .lobby_data(Self::sl(lobby), key)
            .unwrap_or_default()
    }

    fn member_data(&self, lobby: LobbyId, member: u64, key: &str) -> String {
        self.client
            .matchmaking()
            .get_lobby_member_data(Self::sl(lobby), steamworks::SteamId::from_raw(member), key)
            .unwrap_or_default()
    }

    fn set_member(&mut self, lobby: LobbyId, key: &str, value: &str) {
        self.client
            .matchmaking()
            .set_lobby_member_data(Self::sl(lobby), key, value);
        self.log
            .line(&format!("member_data_set key={key} len={}", value.len()));
    }

    fn set_phase(&mut self, lobby: LobbyId, phase: &str) {
        let ok = self
            .client
            .matchmaking()
            .set_lobby_data(Self::sl(lobby), PHASE, phase);
        self.log.line(&format!("phase_set phase={phase} accepted={ok}"));
    }

    /// The lobby's `SetLobbyGameServer` field as this client reads it.
    fn game_server(&self, lobby: LobbyId) -> String {
        match self.client.matchmaking().get_lobby_game_server(Self::sl(lobby)) {
            None => "none".to_owned(),
            Some((addr, id)) => format!("{addr} id={}", id.map_or("none".to_owned(), |id| tag(id.raw()))),
        }
    }

    /// The server regia's lobby backend reports for `lobby`.
    fn regia_server(&self, lobby: LobbyId) -> String {
        match self.lobbies.lobby(lobby).and_then(|info| info.server) {
            None => "none".to_owned(),
            Some(server) => server.to_key(),
        }
    }
}

fn status(side: &mut Side, app: u32) {
    let user = side.client.user();
    let utils = side.client.utils();
    let apps = side.client.apps();
    let line = format!(
        "status account={} logged_on={} app={} overlay_enabled={} steam_deck={} ui_language={} owns_app={}",
        tag(side.me),
        user.logged_on(),
        utils.app_id().0,
        utils.is_overlay_enabled(),
        utils.is_steam_running_on_steam_deck(),
        utils.ui_language(),
        apps.is_subscribed_app(steamworks::AppId(app))
    );
    side.log.line(&line);
    side.log.check("logged_on", user.logged_on(), "");
    side.log.check(
        "app_id",
        utils.app_id().0 == app,
        &format!("app={}", utils.app_id().0),
    );
}

/// The host side. `cancel_first`: in the restart phase, wait until the old ticket's cancel has
/// arrived before beginning the new ticket (the other order a restart can take; see the restart
/// phase below and ADR-10155).
fn host(side: &mut Side, cancel_first: bool) {
    let spec = LobbySpec {
        visibility: LobbyVisibility::Public,
        max_members: 2,
        data: [("live.harness".to_owned(), "steam_live_two_account".to_owned())]
            .into_iter()
            .collect(),
        joinable: true,
    };
    let request = match side.lobbies.create(&spec) {
        Ok(r) => r,
        Err(e) => {
            side.log.check("lobby_create", false, &format!("error={e:?}"));
            return;
        }
    };
    let Some(lobby) = side.wait("created", |_, events| {
        events.iter().find_map(|e| match e {
            LobbyEvent::Created { request: r, result } if *r == request => Some(result.clone()),
            _ => None,
        })
    }) else {
        return;
    };
    let lobby = match lobby {
        Ok(lobby) => lobby,
        Err(e) => {
            side.log.check("lobby_create", false, &format!("error={e:?}"));
            return;
        }
    };
    side.log.check("lobby_create", true, "");
    println!("LIVE_LOBBY {}", lobby.0);
    side.log.line(&format!("lobby id={}", lobby.0));
    side.set_phase(lobby, "wait_join");

    // The guest joins and acknowledges.
    let Some(guest) = side.wait("guest_join", |s, _| {
        s.client
            .matchmaking()
            .lobby_members(Side::sl(lobby))
            .iter()
            .map(|m| m.raw())
            .find(|&m| m != s.me && s.member_data(lobby, m, ACK) == "joined")
    }) else {
        return;
    };
    side.log.line(&format!("guest account={}", tag(guest)));
    side.log.check("two_accounts", guest != side.me, "");

    // KI-NT-050: set the server, the guest reads it, clear it, the guest reads it again.
    let set = side
        .lobbies
        .set_server(lobby, LobbyServer::Address(SocketAddr::V4(FAKE_SERVER)));
    side.log
        .check("set_server_call", set.is_ok(), &format!("result={set:?}"));
    side.pump();
    let gs = side.game_server(lobby);
    let rs = side.lobby_data(lobby, "regia.server");
    side.log
        .line(&format!("host_view_after_set game_server={gs} regia.server={rs}"));
    side.log.check(
        "host_set_game_server",
        gs.starts_with(&FAKE_SERVER.to_string()),
        &gs,
    );
    side.set_phase(lobby, "server_set");
    if side
        .wait("guest_server_seen", |s, _| {
            (s.member_data(lobby, guest, ACK) == "server_seen").then_some(())
        })
        .is_none()
    {
        return;
    }
    let cleared = side.lobbies.clear_server(lobby);
    side.log.check(
        "clear_server_call",
        cleared.is_ok(),
        &format!("result={cleared:?}"),
    );
    side.pump();
    let gs = side.game_server(lobby);
    let rs = side.lobby_data(lobby, "regia.server");
    side.log.line(&format!(
        "host_view_after_clear game_server={gs} regia.server={rs:?}"
    ));
    side.log.check("host_cleared_regia_server", rs.is_empty(), "");
    side.set_phase(lobby, "server_cleared");
    if side
        .wait("guest_cleared_seen", |s, _| {
            (s.member_data(lobby, guest, ACK) == "cleared_seen").then_some(())
        })
        .is_none()
    {
        return;
    }

    // KI-NT-048: tickets through LiveSteamTickets. A tracker made first and dropped after the
    // one in use is what a server restarted in-process does; with one `steamworks` registration
    // per tracker that drop silenced the tracker in use (ADR-10123), so every refusal check
    // below would fail.
    let earlier = LiveSteamTickets::new(side.client.clone());
    let tickets = LiveSteamTickets::new(side.client.clone());
    drop(earlier);
    side.log.line("trackers made=2 dropped=earlier");
    // Asks the guest for ticket `label` and waits until it is published.
    let fetch = |side: &mut Side, label: &str| -> Option<Vec<u8>> {
        side.set_phase(lobby, &format!("want_{label}"));
        side.wait(&format!("ticket_{label}"), |s, _| {
            let text = s.member_data(lobby, guest, TICKET);
            let (got, hexed) = text.split_once(':')?;
            (got == label).then(|| unhex(hexed)).flatten()
        })
    };
    // Begins the session for a fetched ticket: a pending verdict is the only right answer.
    let start = |side: &mut Side, label: &str, frame: Vec<u8>| -> Vec<u8> {
        let verdict = JoinTicketCheck::verdict(&tickets, &frame);
        side.log.line(&format!(
            "begin label={label} frame_len={} verdict={verdict:?}",
            frame.len()
        ));
        side.log.check(
            &format!("begin_{label}_pending"),
            verdict == TicketVerdict::Pending,
            "",
        );
        frame
    };
    let begin = |side: &mut Side, label: &str| -> Option<Vec<u8>> {
        let frame = fetch(side, label)?;
        Some(start(side, label, frame))
    };
    // Waits for the next ValidateAuthTicketResponse from the guest; refusals are read after it.
    let answer = |side: &mut Side, label: &str| -> Option<String> {
        let found = side.wait(&format!("answer_{label}"), |s, _| {
            let at = s.answers.iter().position(|(from, _)| *from == guest)?;
            Some(s.answers.remove(at).1)
        });
        side.log.line(&format!(
            "answer label={label} response={}",
            found.as_deref().unwrap_or("none")
        ));
        found
    };

    // t1: begin, Ok answer, no refusal.
    let Some(t1) = begin(side, "t1") else { return };
    let a1 = answer(side, "t1");
    side.log.check(
        "t1_answer_ok",
        a1.as_deref() == Some("Ok(())"),
        &format!("{a1:?}"),
    );
    let refused = JoinTicketCheck::take_refusals(&tickets);
    side.log.check(
        "t1_not_refused",
        refused.is_empty(),
        &format!("refusals={}", refused.len()),
    );
    // The guest cancels t1: the live callback is AuthTicketCancelled, mapped to a refusal of t1.
    side.set_phase(lobby, "cancel_t1");
    let a1c = answer(side, "t1_cancel");
    side.log.check(
        "t1_cancel_is_auth_ticket_cancelled",
        a1c.as_deref() == Some("Err(AuthTicketCancelled)"),
        &format!("{a1c:?}"),
    );
    let refused = JoinTicketCheck::take_refusals(&tickets);
    side.log.check(
        "t1_cancel_refuses_t1",
        refused.len() == 1 && refused[0] == t1,
        &format!("refusals={}", refused.len()),
    );
    JoinTicketCheck::end_ticket(&tickets, &t1);

    // t2: a fresh session that is answered Ok.
    let Some(t2) = begin(side, "t2") else { return };
    let a2 = answer(side, "t2");
    side.log.check(
        "t2_answer_ok",
        a2.as_deref() == Some("Ok(())"),
        &format!("{a2:?}"),
    );
    // Restart: the guest issues t3 and cancels t2 (what a client restart does), then the host
    // begins t3 while t2's session is still open (DuplicateRequest path). The guest takes
    // `want_t3` as the restart signal.
    //
    // In the default order the host begins t3 as soon as it is published, about 0.5 s before the
    // guest cancels t2, so the host ends t2's session itself (DuplicateRequest) and Steam has no
    // session left to send t2's cancel to. With `--cancel-first` the
    // host waits for t2's AuthTicketCancelled first, keeps the refusal untaken, and only then
    // begins t3: Steam may then accept t3 with no DuplicateRequest, and the refused t2 must still
    // be reported exactly once (ADR-10155).
    let Some(frame) = fetch(side, "t3") else { return };
    if cancel_first {
        let a2c = answer(side, "t2_cancel");
        side.log.check(
            "cf_t2_cancel_is_auth_ticket_cancelled",
            a2c.as_deref() == Some("Err(AuthTicketCancelled)"),
            &format!("{a2c:?}"),
        );
    }
    let t3 = start(side, "t3", frame);
    side.settle(SETTLE);
    let late: Vec<String> = side.answers.drain(..).map(|(_, r)| r).collect();
    side.log.line(&format!("restart_answers {late:?}"));
    side.log.check(
        "t3_answer_ok",
        late.iter().any(|r| r == "Ok(())"),
        &format!("{late:?}"),
    );
    let refused = JoinTicketCheck::take_refusals(&tickets);
    let stale_only = refused.iter().all(|r| *r == t2);
    side.log.check(
        "restart_refuses_only_t2",
        !refused.is_empty() && stale_only,
        &format!(
            "refusals={} stale_t2={}",
            refused.len(),
            refused.iter().filter(|r| **r == t2).count()
        ),
    );
    let again = JoinTicketCheck::take_refusals(&tickets);
    side.log.check(
        "t3_not_refused_after_settle",
        again.is_empty(),
        &format!("refusals={}", again.len()),
    );
    JoinTicketCheck::end_ticket(&tickets, &t3);
    side.set_phase(lobby, "done");
    side.wait("guest_done", |s, events| {
        let left = events.iter().any(|e| matches!(e, LobbyEvent::MemberLeft { .. }));
        (left || s.member_data(lobby, guest, ACK) == "done").then_some(())
    });
    side.settle(Duration::from_secs(2));
    side.lobbies.leave(lobby);
    side.pump();
}

fn guest(side: &mut Side, lobby: LobbyId) {
    let request = match side.lobbies.join(lobby) {
        Ok(r) => r,
        Err(e) => {
            side.log.check("lobby_join", false, &format!("error={e:?}"));
            return;
        }
    };
    let Some(result) = side.wait("entered", |_, events| {
        events.iter().find_map(|e| match e {
            LobbyEvent::Entered { request: r, result } if *r == request => Some(result.clone()),
            _ => None,
        })
    }) else {
        return;
    };
    side.log
        .check("lobby_join", result.is_ok(), &format!("result={result:?}"));
    if result.is_err() {
        return;
    }
    let owner = side.client.matchmaking().lobby_owner(Side::sl(lobby)).raw();
    side.log.line(&format!("host account={}", tag(owner)));
    side.log.check("two_accounts", owner != side.me, "");
    side.log.check(
        "harness_data_seen",
        side.lobby_data(lobby, "live.harness") == "steam_live_two_account",
        "",
    );
    side.set_member(lobby, ACK, "joined");

    let phase =
        |s: &mut Side, want: &str| s.wait(want, |s, _| (s.lobby_data(lobby, PHASE) == want).then_some(()));
    let mut saw_server_set = false;
    let Some(()) = side.wait("server_set", |s, events| {
        saw_server_set |= events.iter().any(|e| matches!(e, LobbyEvent::ServerSet { .. }));
        (s.lobby_data(lobby, PHASE) == "server_set").then_some(())
    }) else {
        return;
    };
    // The data update may land a round after the phase key.
    side.settle(Duration::from_secs(2));
    let gs = side.game_server(lobby);
    let rs = side.regia_server(lobby);
    side.log.line(&format!(
        "guest_view_after_set game_server={gs} regia_server={rs}"
    ));
    side.log.check(
        "guest_sees_game_server",
        gs.starts_with(&FAKE_SERVER.to_string()),
        &gs,
    );
    side.log
        .check("guest_sees_regia_server", rs == format!("udp:{FAKE_SERVER}"), &rs);
    side.log
        .line(&format!("guest_server_set_event seen={saw_server_set}"));
    side.set_member(lobby, ACK, "server_seen");

    if phase(side, "server_cleared").is_none() {
        return;
    }
    side.settle(Duration::from_secs(2));
    let gs = side.game_server(lobby);
    let rs = side.regia_server(lobby);
    side.log.line(&format!(
        "guest_view_after_clear game_server={gs} regia_server={rs}"
    ));
    // Steam has no call that removes the field: the cleared field must not name the old server.
    side.log.check(
        "guest_game_server_cleared",
        !gs.contains(&FAKE_SERVER.ip().to_string()),
        &gs,
    );
    side.log.check("guest_regia_server_cleared", rs == "none", &rs);
    side.set_member(lobby, ACK, "cleared_seen");

    // Tickets for the host's identity.
    let issue = |s: &mut Side, label: &str| -> steamworks::AuthTicket {
        let (handle, bytes) = s
            .client
            .user()
            .authentication_session_ticket_with_steam_id(steamworks::SteamId::from_raw(owner));
        s.log.line(&format!(
            "issued label={label} handle={handle:?} bytes={}",
            bytes.len()
        ));
        // The ticket is good once Steam answers GetAuthSessionTicketResponse for it.
        let ready = s.wait(&format!("ticket_ready_{label}"), |s, _| {
            s.ticket_ready
                .iter()
                .find(|(h, _)| *h == handle)
                .map(|(_, r)| r.clone())
        });
        s.log.check(
            &format!("ticket_{label}_ready"),
            ready.as_deref() == Some("Ok(())"),
            &format!("{ready:?}"),
        );
        let frame = encode_steam_auth_ticket(s.me, &bytes);
        s.set_member(lobby, TICKET, &format!("{label}:{}", hex(&frame)));
        handle
    };
    if phase(side, "want_t1").is_none() {
        return;
    }
    let t1 = issue(side, "t1");
    if phase(side, "cancel_t1").is_none() {
        return;
    }
    side.client.user().cancel_authentication_ticket(t1);
    side.log.line("cancelled label=t1");
    if phase(side, "want_t2").is_none() {
        return;
    }
    let t2 = issue(side, "t2");
    if phase(side, "want_t3").is_none() {
        return;
    }
    // A restart: the new ticket first, then the old one is cancelled (the old process exits).
    let t3 = issue(side, "t3");
    side.settle(Duration::from_millis(500));
    side.client.user().cancel_authentication_ticket(t2);
    side.log.line("cancelled label=t2");
    if phase(side, "done").is_none() {
        return;
    }
    side.client.user().cancel_authentication_ticket(t3);
    side.log.line("cancelled label=t3");
    side.set_member(lobby, ACK, "done");
    side.settle(Duration::from_secs(1));
    side.lobbies.leave(lobby);
    side.pump();
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let usage = "usage: steam_live_two_account host <log> [--cancel-first] | guest <log> <lobby id>";
    let cancel_first = matches!(args.as_slice(), [r, _, flag] if r == "host" && flag == "--cancel-first");
    let (role, log_path, lobby) = match args.as_slice() {
        [r, log] if r == "host" => ("host", PathBuf::from(log), None),
        [r, log, _] if r == "host" && cancel_first => ("host", PathBuf::from(log), None),
        [r, log, id] if r == "guest" => match id.parse::<u64>() {
            Ok(id) => ("guest", PathBuf::from(log), Some(LobbyId(id))),
            Err(_) => {
                eprintln!("{usage}");
                return ExitCode::from(2);
            }
        },
        _ => {
            eprintln!("{usage}");
            return ExitCode::from(2);
        }
    };
    let file = match File::create(&log_path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("cannot write {}: {e}", log_path.display());
            return ExitCode::from(2);
        }
    };
    let mut log = Log {
        role,
        start: Instant::now(),
        file,
        failed: Vec::new(),
    };
    log.line(&format!(
        "harness steam_live_two_account app={APP} os={}",
        std::env::consts::OS
    ));
    let backend = RealBackend::offline();
    match backend.initialize(Some(AppId(APP))) {
        Ok(state) => log.line(&format!("init state={state:?}")),
        Err(e) => {
            log.line(&format!("RESULT NOT_RUN steam_not_ready ({e})"));
            return ExitCode::from(2);
        }
    }
    let client = backend
        .raw_client()
        .and_then(|any| any.downcast::<steamworks::Client>().ok());
    let (Some(client), Some(lobbies), Some(me)) = (client, backend.lobbies(), backend.steam_id()) else {
        log.line("RESULT NOT_RUN steam_not_ready (no client, lobbies or Steam id)");
        return ExitCode::from(2);
    };
    let mut side = Side {
        client: *client,
        lobbies,
        me: me.0,
        log,
        answers: Vec::new(),
        ticket_ready: Vec::new(),
    };
    status(&mut side, APP);
    match lobby {
        None => host(&mut side, cancel_first),
        Some(lobby) => guest(&mut side, lobby),
    }
    status(&mut side, APP);
    if side.log.failed.is_empty() {
        side.log.line("RESULT PASS");
        ExitCode::SUCCESS
    } else {
        let failed = side.log.failed.join(",");
        side.log.line(&format!("RESULT FAIL {failed}"));
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::{redact_steam_ids, tag};

    /// Account 1 and account 2 in the public universe: made-up ids of the individual kind.
    const A: u64 = 76_561_197_960_265_729;
    const B: u64 = 76_561_197_960_265_730;
    /// A lobby id (account type 8, chat): not an account, kept as is.
    const LOBBY: u64 = 109_775_245_159_600_000;

    #[test]
    fn both_accounts_ids_in_lobby_event_debug_become_tags() {
        // The live run's host log printed the guest's raw id this way before the redaction moved
        // into `Log::line` (the old scrub knew only its own id).
        let text = format!("MemberJoined {{ lobby: LobbyId({LOBBY}), member: MemberId({B}) }} by={A}");
        let out = redact_steam_ids(&text);
        assert_eq!(
            out,
            format!(
                "MemberJoined {{ lobby: LobbyId({LOBBY}), member: MemberId({}) }} by={}",
                tag(B),
                tag(A)
            )
        );
        assert!(!out.contains(&A.to_string()) && !out.contains(&B.to_string()));
    }

    #[test]
    fn a_callback_debug_with_a_steam_id_field_is_redacted() {
        let text = format!(
            "UserStatsReceived(UserStatsReceived {{ steam_id: SteamId({A}), game_id: GameId(480) }})"
        );
        assert_eq!(
            redact_steam_ids(&text),
            format!(
                "UserStatsReceived(UserStatsReceived {{ steam_id: SteamId({}), game_id: GameId(480) }})",
                tag(A)
            )
        );
    }

    #[test]
    fn other_numbers_are_left_alone() {
        for text in [
            "t=0032335 role=host check t3_answer_ok ok=1".to_owned(),
            "198.51.100.7:27015 udp:198.51.100.7:27015".to_owned(),
            format!("lobby={LOBBY}"),
            // One digit longer or shorter than a SteamID64: not an id.
            format!("{A}0 {}", A / 10),
            String::new(),
            "no digits".to_owned(),
        ] {
            assert_eq!(redact_steam_ids(&text), text);
        }
    }
}
