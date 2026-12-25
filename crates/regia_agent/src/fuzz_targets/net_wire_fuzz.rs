// SPDX-License-Identifier: MPL-2.0
//! Fuzz targets for the `regia_net` decoders a remote peer reaches that no other target fed: the
//! lockstep wire (spec 120 § 7) and the small hello, ticket and binding records (ADR-16183).
//!
//! `net.lockstep_session` is stateful and structure-aware. Its input is a recorded lockstep match: every
//! payload a relay host and three seats exchanged, one record per payload, in the order they were sent.
//! The loader builds fresh endpoints and delivers each record to its receiver, so a byte mutation lands in
//! one payload of a running match (frames after a join, a catch-up, an order, a vote, a probe row, a
//! roster, an RTT share) instead of in the header of a first datagram that a fresh endpoint refuses.
//! It checks the seat contract every game relies on: each seat hands out frames with strictly increasing
//! ticks, and each frame lists its seats in strictly ascending order.
//!
//! Script layout (little endian): `u16` record count (at most [`MAX_RECORDS`]), then the records. A record is
//! `route u8, dt u16, len u16, payload`. Route bits 0-1 are the seat (taken modulo three), bit 2 sends the
//! payload to the host (clear: to the seat), bit 3 sends it on the stream lane (clear: the datagram lane).
//! The record arrives `min(dt, MAX_STEP_MS)` ms after the one before. A record cut short ends the script.
//!
//! The byte targets decode one record and encode it again (`round_trip`): a joined browser's first message
//! ([`regia_net::web::WebHello`]), a join ticket, a resumption hello, an owner binding payload, a travel join
//! record, a link feedback record and an external-replication ack.

use std::fmt::Display;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use regia_net::NetGame;
use regia_net::ServerKey;
use regia_net::crypto::ResumeHello;
use regia_net::external_replication::ExternalAck;
use regia_net::feedback::LinkFeedback;
use regia_net::lobby::hub::{BindingClaims, decode_binding_payload, encode_binding_payload};
use regia_net::lockstep::{
    HostRole, Lane, LockstepConfig, LockstepFrame, LockstepHost, LockstepSeat, MigrationRoster, RosterSeat,
    SeatEvent, SeatId,
};
use regia_net::server_host::JoinTicket;
use regia_net::session::travel::{JoinRecord, JoinRecordKind};
use regia_net::web::WebHello;
use regia_net::wire::{WireReader, WireWriter};

use super::{BUG_PREFIX, FuzzInput, FuzzTarget};

fn e<E: Display>(err: E) -> String {
    err.to_string()
}

const fn bytes(
    name: &'static str,
    round_trip: bool,
    fixture: fn() -> Vec<u8>,
    load: fn(&[u8]) -> Result<Vec<u8>, String>,
) -> FuzzTarget {
    FuzzTarget {
        name,
        format: None,
        format_version: regia_net::REGIA_NET_WIRE_VERSION,
        round_trip,
        input: FuzzInput::Bytes { fixture, load },
    }
}

/// The registered targets.
pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![
        bytes(
            "net.lockstep_session",
            false,
            lockstep_session_fixture,
            lockstep_session_load,
        ),
        bytes("net.web_hello", true, web_hello_fixture, web_hello_load),
        bytes("net.join_ticket", true, join_ticket_fixture, join_ticket_load),
        bytes("net.resume_hello", true, resume_hello_fixture, resume_hello_load),
        bytes("net.hub_binding", true, hub_binding_fixture, hub_binding_load),
        bytes("net.join_record", true, join_record_fixture, join_record_load),
        bytes(
            "net.link_feedback",
            true,
            link_feedback_fixture,
            link_feedback_load,
        ),
        bytes("net.external_ack", true, external_ack_fixture, external_ack_load),
    ]
}

// ---- net.lockstep_session ----

/// The game the session runs: byte-string inputs, so mutated inputs reach the input codec and the
/// per-seat delta of the frame body.
struct FuzzGame;

impl NetGame for FuzzGame {
    type Message = Vec<u8>;
    type Input = Vec<u8>;
    type JoinData = ();
    const GAME_ID: &'static str = "fuzz.lockstep_session";
    const PROTOCOL_VERSION: u32 = 1;
}

/// Most records a script holds.
pub(super) const MAX_RECORDS: usize = 1024;
/// Longest gap between two records: a script cannot make the host build a frame for every tick of a
/// minute of silence in one call.
const MAX_STEP_MS: u64 = 2_000;
/// Frames a host builds, and a seat hands out, per record at most. The rest wait for the next record.
const MAX_FRAMES_PER_RECORD: usize = 256;
/// Seats of the recorded match; seat 2 joins late through a catch-up.
const SEATS: usize = 3;
/// When the late seat joins (ms of match time).
const JOIN_MS: u64 = 340;
/// How many ticks before the host's newest frame the late seat's catch-up state is taken.
const CATCHUP_BACK_TICKS: u64 = 6;
/// When the host shares a measured pair RTT (ms of match time).
const RTT_MS: u64 = 510;
/// From this tick on seat 1 reports another hash: votes split and the host probes for the first diverged tick.
const DIVERGE_TICK: u64 = 85;
/// The match's length when recorded (ms).
const RECORD_MS: u64 = 2_400;
/// The recording's frame step (ms).
const STEP_MS: u64 = 17;

const ROUTE_SEAT: u8 = 0x03;
const ROUTE_TO_HOST: u8 = 0x04;
const ROUTE_STREAM: u8 = 0x08;

fn route(seat: usize, to_host: bool, lane: Lane) -> u8 {
    let mut route = (seat as u8) & ROUTE_SEAT;
    if to_host {
        route |= ROUTE_TO_HOST;
    }
    if lane == Lane::Stream {
        route |= ROUTE_STREAM;
    }
    route
}

fn roster() -> MigrationRoster {
    MigrationRoster {
        match_id: 0x5EED_0001,
        secret: [7; 32],
        port: 40_100,
        host_seat: None,
        seats: (0..SEATS as u16)
            .map(|s| RosterSeat {
                seat: SeatId(s),
                key: ServerKey([s as u8 + 1; 32]),
                ip: Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, s as u8 + 1))),
                generation: 0,
            })
            .collect(),
    }
}

/// The hash a seat reports after stepping `tick`; seat 1 diverges from [`DIVERGE_TICK`] on.
fn seat_hash(seat: usize, tick: u64) -> u64 {
    let base = tick.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    if seat == 1 && tick >= DIVERGE_TICK {
        base ^ 1
    } else {
        base
    }
}

/// The match's endpoints and the per-seat contract state, shared by the recording and the replay.
struct Session {
    config: LockstepConfig,
    host: LockstepHost<FuzzGame>,
    seats: Vec<LockstepSeat<FuzzGame>>,
    /// Newest tick each seat handed out.
    seat_last: Vec<Option<u64>>,
    /// Newest tick the host built.
    host_last: Option<u64>,
    joined: bool,
    rtt_shared: bool,
    stepped: Vec<u32>,
}

impl Session {
    fn new() -> Self {
        let config = LockstepConfig::default();
        let mut host = LockstepHost::<FuzzGame>::new(config.clone(), HostRole::Relay);
        let seats = vec![
            LockstepSeat::new(config.clone(), SeatId(0)),
            LockstepSeat::new(config.clone(), SeatId(1)),
        ];
        host.add_seat(SeatId(0));
        host.add_seat(SeatId(1));
        host.start(0);
        host.share_roster(roster());
        Self {
            config,
            host,
            seats,
            seat_last: vec![None; SEATS],
            host_last: None,
            joined: false,
            rtt_shared: false,
            stepped: vec![0; SEATS],
        }
    }

    /// The match's own schedule: the late join and the RTT share happen at fixed match times.
    fn schedule(&mut self, now: u64) {
        if !self.joined && now >= JOIN_MS {
            self.joined = true;
            self.host.add_seat(SeatId(2));
            // The state is from a few ticks back, so the catch-up streams the frames since
            // (`STREAM_FRAMES`) after the state chunks.
            if let Some(tick) = self.host_last {
                let state_tick = tick.saturating_sub(CATCHUP_BACK_TICKS);
                let _ = self
                    .host
                    .catch_up(SeatId(2), state_tick, b"fuzz world state", now);
            }
            self.seats
                .push(LockstepSeat::catching_up(self.config.clone(), SeatId(2)));
        }
        if !self.rtt_shared && now >= RTT_MS {
            self.rtt_shared = true;
            self.host.note_pair_rtt(SeatId(0), SeatId(1), 40);
            self.host.note_pair_rtt(SeatId(1), SeatId(2), 55);
        }
    }

    /// Builds the host's due frames, at most [`MAX_FRAMES_PER_RECORD`].
    fn poll_host(&mut self, now: u64) -> Result<(), String> {
        for _ in 0..MAX_FRAMES_PER_RECORD {
            let Some(frame) = self.host.poll_frame(now) else {
                break;
            };
            if self.host_last.is_some_and(|last| frame.tick <= last) {
                return Err(format!(
                    "{BUG_PREFIX}host built tick {} after tick {:?}",
                    frame.tick, self.host_last
                ));
            }
            check_frame_seats(&frame, "host")?;
            self.host_last = Some(frame.tick);
        }
        Ok(())
    }

    /// Hands out each seat's ready frames, checks the seat contract, and reports a hash for each.
    fn step_seats(&mut self) -> Result<(), String> {
        for (index, seat) in self.seats.iter_mut().enumerate() {
            let _ = seat.take_state();
            let _ = seat.take_engine_sections();
            for _ in 0..MAX_FRAMES_PER_RECORD {
                let Some(frame) = seat.next_frame() else {
                    break;
                };
                if self.seat_last[index].is_some_and(|last| frame.tick <= last) {
                    return Err(format!(
                        "{BUG_PREFIX}seat {index} handed out tick {} after tick {:?}",
                        frame.tick, self.seat_last[index]
                    ));
                }
                check_frame_seats(&frame, "seat")?;
                self.seat_last[index] = Some(frame.tick);
                self.stepped[index] = self.stepped[index].saturating_add(1);
                seat.report_hash(frame.tick, seat_hash(index, frame.tick));
            }
            // A self-check is answered with the same hash a replay would give, so a split vote
            // stays split and the host goes on to probe the seats (`PROBE_ROWS`, then
            // `SUBSYSTEM_ROWS`).
            while let Some(event) = seat.poll_event() {
                if let SeatEvent::SelfCheck { tick, .. } = event {
                    seat.revote(tick, seat_hash(index, tick));
                }
            }
        }
        Ok(())
    }
}

/// A frame lists each seat once, in ascending order (`LockstepFrame::inputs`).
fn check_frame_seats(frame: &LockstepFrame<Vec<u8>>, who: &str) -> Result<(), String> {
    if frame.inputs.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
        return Err(format!(
            "{BUG_PREFIX}{who} frame for tick {} lists its seats out of order",
            frame.tick
        ));
    }
    Ok(())
}

struct Record {
    route: u8,
    dt: u16,
    payload: Vec<u8>,
}

fn write_script(records: &[Record]) -> Vec<u8> {
    let mut w = WireWriter::new();
    w.u16(records.len().min(MAX_RECORDS) as u16);
    for record in records.iter().take(MAX_RECORDS) {
        w.u8(record.route);
        w.u16(record.dt);
        if w.bytes_u16(&record.payload, u16::MAX as usize).is_err() {
            w.u16(0);
        }
    }
    w.finish()
}

/// Records an honest match: two seats from the start, a third joining by catch-up, a shared roster, an RTT
/// share, and a seat that diverges so votes split and the host probes.
fn lockstep_session_fixture() -> Vec<u8> {
    let mut session = Session::new();
    let mut records = Vec::new();
    let mut last = 0u64;
    let mut push = |records: &mut Vec<Record>, route: u8, now: u64, payload: Vec<u8>| {
        let dt = u16::try_from(now - last).unwrap_or(u16::MAX);
        last = now;
        records.push(Record { route, dt, payload });
    };
    for now in (0..=RECORD_MS).step_by(STEP_MS as usize) {
        session.schedule(now);
        for index in 0..session.seats.len() {
            let input = vec![index as u8; 2 + (now / STEP_MS % 5) as usize];
            let _ = session.seats[index].submit_input(&input);
            for out in session.seats[index].outgoing(now) {
                let _ = session
                    .host
                    .receive(SeatId(index as u16), out.lane, &out.bytes, now);
                push(&mut records, route(index, true, out.lane), now, out.bytes);
            }
        }
        let _ = session.poll_host(now);
        for (to, out) in session.host.outgoing(now) {
            let index = usize::from(to.0);
            if let Some(seat) = session.seats.get_mut(index) {
                let _ = seat.receive(out.lane, &out.bytes, now);
                push(&mut records, route(index, false, out.lane), now, out.bytes);
            }
        }
        let _ = session.step_seats();
        if records.len() >= MAX_RECORDS {
            break;
        }
    }
    write_script(&records)
}

/// Replays a script against fresh endpoints; the output is each seat's stepped-frame count.
fn lockstep_session_load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut r = WireReader::new(bytes);
    let count = usize::from(r.u16().map_err(e)?);
    if count > MAX_RECORDS {
        return Err(format!("{count} records, at most {MAX_RECORDS}"));
    }
    let mut session = Session::new();
    let mut now = 0u64;
    for _ in 0..count {
        let Ok(route) = r.u8() else { break };
        let Ok(dt) = r.u16() else { break };
        let Ok(payload) = r.bytes_u16(u16::MAX as usize) else {
            break;
        };
        now += u64::from(dt).min(MAX_STEP_MS);
        session.schedule(now);
        let index = usize::from(route & ROUTE_SEAT) % SEATS;
        let lane = if route & ROUTE_STREAM != 0 {
            Lane::Stream
        } else {
            Lane::Datagram
        };
        if route & ROUTE_TO_HOST != 0 {
            let _ = session.host.receive(SeatId(index as u16), lane, payload, now);
        } else if let Some(seat) = session.seats.get_mut(index) {
            let _ = seat.receive(lane, payload, now);
        }
        session.poll_host(now)?;
        // Both sides' own sends run (resends, acks, votes), and are dropped: the script is the network.
        let _ = session.host.outgoing(now);
        for seat in &mut session.seats {
            let _ = seat.outgoing(now);
        }
        session.step_seats()?;
    }
    let mut w = WireWriter::new();
    for stepped in &session.stepped {
        w.u32(*stepped);
    }
    Ok(w.finish())
}

// ---- byte records ----

fn web_hello_fixture() -> Vec<u8> {
    WebHello {
        content_hash: [0xA5; 32],
        grant: (0..96).map(|i| i as u8).collect(),
    }
    .encode()
    .unwrap_or_default()
}

fn web_hello_load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let hello = WebHello::decode(bytes).map_err(e)?;
    hello
        .encode()
        .ok_or_else(|| format!("{BUG_PREFIX}a decoded hello does not encode"))
}

fn join_ticket_fixture() -> Vec<u8> {
    JoinTicket {
        addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 27_015),
        server_key: Some(ServerKey([0x3C; 32])),
    }
    .encode()
}

fn join_ticket_load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    Ok(JoinTicket::decode(bytes).map_err(e)?.encode())
}

fn resume_hello_fixture() -> Vec<u8> {
    let mut w = WireWriter::new();
    let hello = ResumeHello {
        flight: 3,
        name: "player".into(),
        role: regia_net::PeerRole::Player,
        build: "build-1".into(),
        join_data: vec![1, 2, 3, 4],
    };
    match hello.encode(&mut w) {
        Ok(()) => w.finish(),
        Err(_) => Vec::new(),
    }
}

fn resume_hello_load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let hello = ResumeHello::decode(bytes).map_err(e)?;
    let mut w = WireWriter::new();
    hello
        .encode(&mut w)
        .map_err(|err| format!("{BUG_PREFIX}a decoded resume hello does not encode: {err}"))?;
    Ok(w.finish())
}

fn hub_binding_fixture() -> Vec<u8> {
    encode_binding_payload(&BindingClaims {
        version: 1,
        server_key: ServerKey([0x42; 32]),
        expiry_ms: 1_800_000_000_000,
        serial: 9,
    })
    .map(|b| b.to_vec())
    .unwrap_or_default()
}

fn hub_binding_load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let claims = decode_binding_payload(bytes).map_err(e)?;
    encode_binding_payload(&claims)
        .map(|b| b.to_vec())
        .map_err(|err| format!("{BUG_PREFIX}decoded binding claims do not encode: {err}"))
}

fn join_record_fixture() -> Vec<u8> {
    JoinRecord {
        net_id: regia_net::NetId(0x0102_0304),
        kind: JoinRecordKind::GameState,
    }
    .encode()
}

fn join_record_load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    JoinRecord::decode(bytes)
        .map(|record| record.encode())
        .ok_or_else(|| "not a join record".to_owned())
}

fn link_feedback_fixture() -> Vec<u8> {
    let mut w = WireWriter::new();
    let mut r = WireReader::new(&FEEDBACK_FIXTURE);
    if let Ok(feedback) = LinkFeedback::decode(&mut r) {
        feedback.encode(&mut w);
    }
    w.finish()
}

/// One honest feedback record: tick 600, newest contiguous tick 598, margins 3 and 1 ticks, 40 samples,
/// one late input, 2.5 % loss and a two-tick input buffer.
const FEEDBACK_FIXTURE: [u8; 46] = {
    let mut b = [0u8; 46];
    // server_tick
    b[0] = 0x58;
    b[1] = 0x02;
    // newest_contiguous_tick
    b[8] = 0x56;
    b[9] = 0x02;
    // margin_p50, margin_p5
    b[16] = 3;
    b[18] = 1;
    // margin_p5_tick
    b[20] = 0x50;
    b[21] = 0x02;
    // margin_samples
    b[28] = 40;
    // inputs_late
    b[30] = 1;
    // inputs_missing, inputs_too_far_ahead: zero
    // upstream_loss (basis points)
    b[42] = 0xFA;
    // input_buffer_ticks
    b[44] = 2;
    b
};

fn link_feedback_load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut r = WireReader::new(bytes);
    let feedback = LinkFeedback::decode(&mut r).map_err(e)?;
    r.finish().map_err(e)?;
    let mut w = WireWriter::new();
    feedback.encode(&mut w);
    Ok(w.finish())
}

fn external_ack_fixture() -> Vec<u8> {
    let mut bytes = [0u8; ExternalAck::BYTES];
    bytes[0] = 17;
    bytes[4] = 21;
    bytes[8] = 0b1011;
    bytes.to_vec()
}

fn external_ack_load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    ExternalAck::from_bytes(bytes)
        .map(|ack| ack.to_bytes().to_vec())
        .ok_or_else(|| "not a 16-byte external ack".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The recorded match reaches the late join, the split vote and every seat's frames, so the
    /// mutations start from a script that drives every lockstep decoder.
    #[test]
    fn recorded_session_replays_every_seat() {
        let script = lockstep_session_fixture();
        let out = lockstep_session_load(&script).expect("the honest script replays");
        let stepped: Vec<u32> = out
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        assert_eq!(stepped.len(), SEATS);
        assert!(stepped[0] > 60 && stepped[1] > 60, "{stepped:?}");
        assert!(
            stepped[2] > 0,
            "the late seat steps frames after its catch-up: {stepped:?}"
        );
    }

    /// The recording carries every payload kind the host and the seats accept from each other
    /// (spec 120 § 7), each on the lane its receiver takes it from, so a mutation can land in
    /// every lockstep decoder. The pause control record (`0x16`) is not played in this match; the
    /// `net.pause_frames` target feeds its decoder.
    #[test]
    fn recording_carries_every_lockstep_kind() {
        // The first payload byte (`regia_net::lockstep::wire` and `migration` kind constants).
        const TO_HOST_DATAGRAM: [u8; 1] = [0x02];
        const TO_HOST_STREAM: [u8; 3] = [0x20, 0x21, 0x22];
        const TO_SEAT_DATAGRAM: [u8; 1] = [0x01];
        const TO_SEAT_STREAM: [u8; 6] = [0x10, 0x11, 0x12, 0x13, 0x14, 0x15];
        let script = lockstep_session_fixture();
        let mut r = WireReader::new(&script);
        let count = r.u16().expect("count");
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..count {
            let route = r.u8().expect("route");
            let _dt = r.u16().expect("dt");
            let payload = r.bytes_u16(u16::MAX as usize).expect("payload");
            if let Some(kind) = payload.first() {
                seen.insert((route & ROUTE_TO_HOST != 0, route & ROUTE_STREAM != 0, *kind));
            }
        }
        let want = [
            (true, false, &TO_HOST_DATAGRAM[..]),
            (true, true, &TO_HOST_STREAM[..]),
            (false, false, &TO_SEAT_DATAGRAM[..]),
            (false, true, &TO_SEAT_STREAM[..]),
        ];
        let missing: Vec<_> = want
            .iter()
            .flat_map(|(host, stream, kinds)| kinds.iter().map(move |k| (*host, *stream, *k)))
            .filter(|key| !seen.contains(key))
            .collect();
        assert!(
            missing.is_empty(),
            "kinds (to host, stream, kind) the recording never sends: {missing:x?}; it sends {seen:x?}"
        );
    }

    /// A cut record ends the script; a count past [`MAX_RECORDS`] and an empty script are refused.
    #[test]
    fn cut_script_ends_cleanly() {
        let mut script = lockstep_session_fixture();
        script.truncate(script.len() / 2);
        assert!(lockstep_session_load(&script).is_ok());
        assert!(lockstep_session_load(&[0xFF, 0xFF]).is_err());
        assert!(lockstep_session_load(&[]).is_err());
    }

    #[test]
    fn byte_fixtures_round_trip() {
        for target in targets() {
            let FuzzInput::Bytes { fixture, load } = target.input else {
                continue;
            };
            let fixture = fixture();
            let out = load(&fixture).unwrap_or_else(|err| panic!("{}: {err}", target.name));
            if target.round_trip {
                assert_eq!(out, fixture, "{}", target.name);
            }
        }
    }
}
