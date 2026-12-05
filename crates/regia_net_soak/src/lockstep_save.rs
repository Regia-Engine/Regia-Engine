// SPDX-License-Identifier: MPL-2.0
//! Lockstep start-from-save over the soak transport (spec 123 § 15 row 3, ADR-10403).
//!
//! A listen host and its seats run on [`crate::impair::ImpairedNet`] in virtual time. The
//! reference never saves. A second host opens the save at tick [`SAVE_TICK`] with new client
//! names and a new server secret. Seats 0 and 1 are humans. Seats 2 and 3 are
//! [`regia_net::lockstep::AiPlacement::HostInputs`]. Both runs place the same per-seat, per-tick
//! inputs, so the world hash after every later tick matches. The world bytes are
//! [`super::lockstep::LockSim::save_state`] (raw bits, the replay full).

use std::collections::BTreeMap;
use std::net::SocketAddr;

use regia_net::lockstep::decode_pending;
use regia_net::lockstep::net::{host_receive, seat_receive, send_host, send_seat};
use regia_net::lockstep::{
    AiPlacement, HostEvent, HostRole, LockstepConfig, LockstepHost, LockstepSaveParts, LockstepSeat,
    SeatEvent, SeatId, StartFromSave, StartOccupant, prepare_lockstep_header, write_lockstep_save,
};
use regia_net::match_save::{
    Identity, MatchSaveReader, MatchSeat, Occupant, SaveKind, SeatRecord, StateCheck,
};
use regia_net::{
    ClientConfig, ClientEvent, NetClient, NetGame, NetServer, PeerId, ServerConfig, ServerEvent,
    TimeoutPolicy,
};

use crate::DEFAULT_SEED;
use crate::impair::{ImpairedNet, ImpairedSocket, SoakRng};
use crate::lockstep::{InputMix, InputSource, LockGame, LockInput, LockSim};
use crate::profiles::Profile;

/// Tick a lockstep soak save is taken at.
pub const SAVE_TICK: u64 = 40;

const DELAY: u16 = 4;
const SEATS: u16 = 4;
/// Saved header delay. The next session's countdown uses [`DELAY`], not this value.
const SAVED_DELAY: u16 = 9;
const OLD_IDENTITY: [u8; 16] = [0x01; 16];

/// What one real-transport run measured.
#[derive(Debug, Clone)]
pub struct SaveRun {
    /// World hash after each built frame, keyed by that frame's tick.
    pub hashes: BTreeMap<u64, u64>,
    /// Seat 1's hash after each frame it stepped.
    pub seat1_hashes: BTreeMap<u64, u64>,
    /// World bytes after frame [`SAVE_TICK`] (a reference run).
    pub world_at_n: Option<Vec<u8>>,
    /// Hash of that world.
    pub hash_at_n: Option<u64>,
    /// The server's peer id for seat 1.
    pub peer_seat1: Option<u32>,
    /// Display name of seat 1's client.
    pub seat1_name: String,
    /// `match_save_state_mismatch` when the host lost the start vote.
    pub fault: Option<String>,
    /// Seats the start sent the record to again.
    pub reloaded: Vec<u16>,
    /// Frames the host built.
    pub frames: u64,
    /// `net.lockstep` `start_vote_state` at the end.
    pub start_vote_state: String,
    /// Last countdown tick a seat reported. This is `T +` the session delay, not the saved delay.
    pub countdown_through: Option<u64>,
}

/// A reference run and the run that opened its save.
#[derive(Debug, Clone)]
pub struct PairProof {
    /// The run that never saved.
    pub reference: SaveRun,
    /// The run that opened the save.
    pub resume: SaveRun,
    /// Ticks compared after the save (`N + 1` through `N + extra`).
    pub extra: u64,
    /// Pending frames stored in the file.
    pub pending_frames: usize,
    /// Identity recorded in the save's seat table.
    pub old_identity: [u8; 16],
    /// Identity of the human who sits down on the new host.
    pub new_identity: [u8; 16],
    /// Delay written in the save header.
    pub saved_delay: u16,
}

/// A host whose loaded world lost the start vote.
#[derive(Debug, Clone)]
pub struct MismatchProof {
    /// The host's start fault.
    pub fault: Option<String>,
    /// Frames built after the failed start. This is zero.
    pub frames: u64,
    /// `start_vote_state` at the end.
    pub vote_state: String,
}

struct ResumePlan {
    world: Vec<u8>,
    hash: u64,
    save_id: [u8; 32],
    humans: Vec<u16>,
    /// Remote seat that votes a bad world hash once.
    corrupt: Option<u16>,
    /// Host vote, when it is not the save's hash.
    host_vote: Option<u64>,
}

struct Plan {
    profile: String,
    sample: bool,
    last: u64,
    cap_ms: u64,
    port: u16,
    secret_stream: u64,
    name_prefix: &'static str,
    resume: Option<ResumePlan>,
}

struct SeatNode {
    seat: SeatId,
    client: NetClient<LockGame, ImpairedSocket>,
    core: LockstepSeat<LockGame>,
    sim: LockSim,
    loaded: bool,
    /// World hash to vote once the host has stored a corrupt seat's bad hash.
    pending_vote: Option<u64>,
    countdown_sent: bool,
    hashes: BTreeMap<u64, u64>,
}

fn pinned() -> LockstepConfig {
    LockstepConfig {
        initial_delay_ticks: DELAY,
        min_delay_ticks: DELAY,
        max_delay_ticks: DELAY,
        hash_every: 0,
        self_check: false,
        late_grace_ms: 0,
        frame_log_ticks: 4_096,
        timeout: TimeoutPolicy {
            timeout_ms: 3_600_000,
            interrupt_ms: 60_000,
            start_grace_ms: 600_000,
        },
        ..LockstepConfig::default()
    }
    .sanitized()
}

fn script_table(ticks: u64) -> Vec<Vec<LockInput>> {
    (0..SEATS)
        .map(|seat| {
            let mut src = InputSource::new(DEFAULT_SEED, seat, InputMix::ORDERS);
            (0..ticks).map(|_| src.next_input()).collect()
        })
        .collect()
}

fn script_at(table: &[Vec<LockInput>], seat: u16, tick: u64) -> LockInput {
    table
        .get(usize::from(seat))
        .and_then(|row| row.get(tick as usize))
        .cloned()
        .unwrap_or_else(|| panic!("no script input for seat {seat} tick {tick}"))
}

fn sample_input(hash: u64, seat: u16, tick: u64) -> LockInput {
    let mixed = hash
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(tick)
        .wrapping_add(u64::from(seat) << 17);
    LockInput {
        throttle: (mixed % 127) as i8,
        strafe: ((mixed >> 8) % 127) as i8,
        aim: mixed as u16,
        buttons: u16::from(mixed.is_multiple_of(2)),
        ..LockInput::default()
    }
}

fn choose(table: &[Vec<LockInput>], sample: bool, hash: u64, seat: u16, tick: u64) -> LockInput {
    if sample && seat >= 2 && tick > SAVE_TICK {
        sample_input(hash, seat, tick)
    } else {
        script_at(table, seat, tick)
    }
}

fn world_of(sim: &LockSim) -> Vec<u8> {
    let mut out = Vec::new();
    sim.save_state(&mut out);
    out
}

fn new_identity(seat: u16) -> [u8; 16] {
    [0xA0 + seat as u8; 16]
}

fn occupants(humans: &[u16]) -> Vec<StartOccupant> {
    (0..SEATS)
        .map(|seat| {
            let human = seat == 0 || humans.contains(&seat);
            StartOccupant {
                seat,
                ai: (!human).then_some(AiPlacement::HostInputs),
                name: format!("new-{seat}"),
                identity: new_identity(seat),
                profile: if human { String::new() } else { "script".to_owned() },
            }
        })
        .collect()
}

fn save_file(world: &[u8], hash: u64) -> Result<(Vec<u8>, [u8; 32], usize), String> {
    let header = prepare_lockstep_header(SAVE_TICK, 60, LockGame::GAME_ID, "soak");
    let seats = (0..SEATS)
        .map(|seat| SeatRecord {
            seat: MatchSeat(seat),
            rules_seat: None,
            team: 0,
            roles: Vec::new(),
            occupant: Occupant::Human {
                identity: Identity {
                    kind: "account".to_owned(),
                    id_hash: OLD_IDENTITY,
                },
                name: format!("previous-{seat}"),
            },
            stints: Vec::new(),
            closed: false,
        })
        .collect();
    let parts = LockstepSaveParts {
        header,
        world: world.to_vec(),
        world_hash: hash,
        tick: SAVE_TICK,
        delay: SAVED_DELAY,
        seats,
        pending_frames: vec![(SAVE_TICK + 1, vec![0xAB, 0xCD])],
        corroborated: true,
    };
    let bytes = write_lockstep_save(&parts).map_err(|err| err.to_string())?;
    let reader = MatchSaveReader::read_bytes(&bytes).map_err(|err| err.to_string())?;
    if !matches!(reader.header().kind, SaveKind::Lockstep { delay: SAVED_DELAY }) {
        return Err("the save kind is not lockstep".to_owned());
    }
    if reader.header().tick != SAVE_TICK {
        return Err("the save tick changed".to_owned());
    }
    if reader.header().state_check != StateCheck::WorldHash(hash) {
        return Err("the save state check is not the world hash".to_owned());
    }
    let stored = reader
        .world()
        .ok_or_else(|| "the save has no world".to_owned())?
        .body
        .clone();
    if stored != world {
        return Err("the save world is not the captured bytes".to_owned());
    }
    let pending = reader
        .pending()
        .ok_or_else(|| "the save has no pending section".to_owned())?;
    let frames = decode_pending(&pending.body);
    Ok((stored, reader.save_id().0, frames.len()))
}

fn secret(stream: u64) -> [u8; 32] {
    let mut rng = SoakRng::derive(DEFAULT_SEED, stream);
    let words = [rng.next_u64(), rng.next_u64(), rng.next_u64(), rng.next_u64()];
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = (words[i / 8] >> ((i % 8) * 8)) as u8;
    }
    out
}

fn server_addr() -> SocketAddr {
    SocketAddr::from(([10, 0, 0, 1], 7_778))
}

fn client_addr(index: usize, port: u16) -> SocketAddr {
    SocketAddr::from(([10, 2, (index / 200) as u8, (index % 200) as u8 + 1], port))
}

fn connect(
    net: &ImpairedNet,
    profile: &Profile,
    index: usize,
    port: u16,
    name: &str,
    join: u32,
    duration_ms: u64,
) -> Result<NetClient<LockGame, ImpairedSocket>, String> {
    let ep = net
        .add_endpoint(client_addr(index, port), profile.client_link(index, duration_ms))
        .map_err(|err| err.to_string())?;
    NetClient::connect(
        net.socket(ep),
        server_addr(),
        ClientConfig {
            name: name.to_owned(),
            connect_timeout_ms: 30_000,
            timeout_ms: 120_000,
            interrupt_ms: 60_000,
            start_grace_ms: 30_000,
            ..ClientConfig::default()
        },
        &join,
    )
    .map_err(|err| err.to_string())
}

fn make_node(
    net: &ImpairedNet,
    profile: &Profile,
    seat: u16,
    port: u16,
    name: &str,
    duration_ms: u64,
    loaded: bool,
) -> Result<SeatNode, String> {
    let config = pinned();
    Ok(SeatNode {
        seat: SeatId(seat),
        client: connect(
            net,
            profile,
            usize::from(seat),
            port,
            name,
            u32::from(seat),
            duration_ms,
        )?,
        core: LockstepSeat::new(config, SeatId(seat)),
        sim: LockSim::default(),
        loaded,
        pending_vote: None,
        countdown_sent: false,
        hashes: BTreeMap::new(),
    })
}

fn is_resume_ai(seat: u16, humans: &[u16]) -> bool {
    seat != 0 && !humans.contains(&seat)
}

fn drive(plan: &Plan) -> Result<SaveRun, String> {
    let _span = tracing::info_span!("lockstep_save_transport", profile = %plan.profile).entered();
    let profile = Profile::named(&plan.profile).ok_or_else(|| format!("unknown profile {}", plan.profile))?;
    let table = script_table(plan.last.saturating_add(u64::from(DELAY)).saturating_add(8));
    let config = pinned();
    let net = ImpairedNet::new(DEFAULT_SEED);
    let server_ep = net
        .add_endpoint(server_addr(), profile.server_link(true))
        .map_err(|err| err.to_string())?;
    let mut server = NetServer::<LockGame, _>::with_secret(
        net.socket(server_ep),
        ServerConfig {
            max_peers: 8,
            tick_rate_hz: config.tick_rate_hz,
            ..ServerConfig::default()
        },
        secret(plan.secret_stream),
    );
    let mut host = LockstepHost::<LockGame>::new(config, HostRole::Listen(SeatId(0)));
    let mut sim = LockSim::default();
    let mut hashes = BTreeMap::new();
    let mut world_at_n = None;
    let mut hash_at_n = None;
    let mut peer_of: BTreeMap<SeatId, PeerId> = BTreeMap::new();
    let mut seat_of: BTreeMap<PeerId, SeatId> = BTreeMap::new();
    let mut peer_seat1 = None;
    let mut reloaded = Vec::new();
    let mut frames = 0u64;
    let mut started = false;
    let mut countdown_through = None;
    let mut decoy_joined = plan.resume.is_none();
    let humans: Vec<u16> = plan
        .resume
        .as_ref()
        .map_or_else(|| vec![1, 2, 3], |r| r.humans.clone());
    let seat1_name = format!("{}-1", plan.name_prefix);

    let mut decoy = if plan.resume.is_some() {
        Some(connect(&net, &profile, 9, plan.port, "decoy", 50, plan.cap_ms)?)
    } else {
        None
    };
    let mut nodes = Vec::new();
    // The reference connects seat 1 alone first, so its peer id is 1. The resume connects a
    // decoy first, so its seat 1 is peer 2. Connecting every seat at once lets the handshakes
    // finish in either order.
    if plan.resume.is_none() {
        nodes.push(make_node(
            &net,
            &profile,
            1,
            plan.port,
            &format!("{}-1", plan.name_prefix),
            plan.cap_ms,
            true,
        )?);
        for seat in 0..SEATS {
            host.add_seat(SeatId(seat));
        }
    }
    let mut corrupt_voted = false;
    // Set once the host has stored the corrupt seat's hash, before the tally replaces
    // `start_votes` with the count of hashes that match the save.
    let mut bad_landed = false;

    let mut now = 0u64;
    while now <= plan.cap_ms {
        net.advance_to_ms(now);
        if let Some(client) = decoy.as_mut() {
            client.receive(now);
            while client.poll_event().is_some() {}
            client.flush(now);
        }
        if decoy_joined && nodes.is_empty() && plan.resume.is_some() {
            for &seat in &humans {
                nodes.push(make_node(
                    &net,
                    &profile,
                    seat,
                    plan.port,
                    &format!("{}-{seat}", plan.name_prefix),
                    plan.cap_ms,
                    false,
                )?);
            }
        }
        if plan.resume.is_none() && nodes.len() == 1 && peer_of.contains_key(&SeatId(1)) {
            for seat in 2..SEATS {
                nodes.push(make_node(
                    &net,
                    &profile,
                    seat,
                    plan.port,
                    &format!("{}-{seat}", plan.name_prefix),
                    plan.cap_ms,
                    true,
                )?);
            }
        }
        for node in &mut nodes {
            node.client.receive(now);
            while let Some(event) = node.client.poll_event() {
                if let ClientEvent::Message { channel, message } = event
                    && let Some(Err(err)) = seat_receive(&mut node.core, channel, &message, now)
                {
                    return Err(format!("seat {} refused a host payload: {err}", node.seat.0));
                }
            }
            while let Some(event) = node.core.poll_event() {
                if let SeatEvent::StateReady { .. } = event {
                    let taken = node
                        .core
                        .take_start_record()
                        .ok_or_else(|| format!("seat {} had no start record", node.seat.0))?;
                    let loaded = LockSim::load_state(&taken.world)
                        .map_err(|err| format!("seat {} world: {err}", node.seat.0))?;
                    let hash = loaded.hash();
                    node.sim = loaded;
                    node.loaded = true;
                    let corrupt = plan.resume.as_ref().and_then(|r| r.corrupt);
                    // Keep voting the bad hash until the host reloads this seat. A second
                    // catch-up head clears the seat's vote queue, and voting the real hash
                    // then would replace the bad one before the tally.
                    let still_bad = corrupt == Some(node.seat.0) && !reloaded.contains(&node.seat.0);
                    let vote = if still_bad {
                        corrupt_voted = true;
                        hash ^ 1
                    } else {
                        hash
                    };
                    // A good seat that votes in the same millisecond can arrive first. The host
                    // then opens on the good majority, and the late bad hash is an ordinary
                    // quorum vote, not a start vote (ADR-10403).
                    let hold = corrupt.is_some() && corrupt != Some(node.seat.0) && !bad_landed;
                    if hold {
                        node.pending_vote = Some(vote);
                    } else {
                        node.core.vote_start(vote);
                        node.pending_vote = None;
                    }
                }
            }
            if let Some(hash) = node.pending_vote
                && bad_landed
            {
                node.core.vote_start(hash);
                node.pending_vote = None;
            }
            if node.loaded {
                while let Some(frame) = node.core.next_frame() {
                    if frame.tick != node.sim.tick {
                        return Err(format!(
                            "seat {} frame {} does not continue sim {}",
                            node.seat.0, frame.tick, node.sim.tick
                        ));
                    }
                    node.sim.step(&frame);
                    node.hashes.insert(frame.tick, node.sim.hash());
                }
            }
            if started && node.loaded {
                if let Some(through) = node.core.countdown_through() {
                    countdown_through = Some(through);
                    if !node.countdown_sent {
                        for tick in (SAVE_TICK + 1)..=through {
                            node.core
                                .submit_countdown_input(tick, &script_at(&table, node.seat.0, tick))
                                .map_err(|err| format!("seat {} countdown {tick}: {err}", node.seat.0))?;
                        }
                        node.countdown_sent = true;
                    }
                }
                let capture = node.core.tick();
                let stamp = capture.saturating_add(u64::from(node.core.delay_ticks()));
                let hold_sample = plan.sample && node.seat.0 >= 2 && stamp > SAVE_TICK;
                if !hold_sample && stamp <= plan.last.saturating_add(u64::from(DELAY)) {
                    let _ = node.core.submit_input(&script_at(&table, node.seat.0, stamp));
                }
            }
            send_seat(&mut node.client, &mut node.core, now);
            node.client.flush(now);
        }

        server.receive(now);
        while let Some(event) = server.poll_event() {
            if let ServerEvent::PeerJoined { peer, join, .. } = event {
                if join == 50 {
                    decoy_joined = true;
                } else {
                    let seat = SeatId(join as u16);
                    seat_of.insert(peer, seat);
                    peer_of.insert(seat, peer);
                    if seat.0 == 1 {
                        peer_seat1 = Some(peer.0);
                    }
                }
            }
            if let ServerEvent::Message {
                peer,
                channel,
                message,
            } = event
                && let Some(seat) = seat_of.get(&peer)
            {
                let _ = host_receive(&mut host, *seat, channel, &message, now);
            }
        }

        let humans_ready = humans.iter().all(|seat| peer_of.contains_key(&SeatId(*seat)));
        if !started && humans_ready && decoy_joined {
            if let Some(resume) = &plan.resume {
                let occs = occupants(&resume.humans);
                if occs[0].identity == OLD_IDENTITY {
                    return Err("the new human kept the saved identity".to_owned());
                }
                host.start_from_save(StartFromSave {
                    save_id: resume.save_id,
                    tick: SAVE_TICK,
                    world: resume.world.clone(),
                    state_check: resume.hash,
                    occupants: occs,
                    role_patch: Vec::new(),
                    now_ms: now,
                })
                .map_err(|err| err.to_string())?;
                let loaded = LockSim::load_state(&resume.world).map_err(|err| err.to_string())?;
                if loaded.hash() != resume.hash {
                    return Err("the loaded world hash is not the save check".to_owned());
                }
                sim = loaded;
                host.vote_start(resume.host_vote.unwrap_or(resume.hash));
                let owned = table.clone();
                let sample = plan.sample;
                host.set_ai_inputs(move |seat, tick, world| {
                    let hash = LockSim::load_state(world).map(|s| s.hash()).unwrap_or(0);
                    choose(&owned, sample, hash, seat.0, tick)
                });
                host.note_confirmed_state(&resume.world);
                // The countdown is the session delay. Put it on the host now, so a lost seat
                // datagram cannot turn `T + 1 ..= T + delay` into gap ticks.
                let through = SAVE_TICK + u64::from(DELAY);
                for seat in 0..SEATS {
                    if is_resume_ai(seat, &resume.humans) {
                        continue;
                    }
                    for tick in (SAVE_TICK + 1)..=through {
                        host.submit_countdown_input(SeatId(seat), tick, &script_at(&table, seat, tick))
                            .map_err(|err| format!("host countdown seat {seat} tick {tick}: {err}"))?;
                    }
                }
            } else {
                host.start(now);
            }
            started = true;
        }

        if plan.resume.as_ref().and_then(|r| r.corrupt).is_some()
            && corrupt_voted
            && !bad_landed
            && host.status(now).start_votes >= 2
        {
            bad_landed = true;
        }

        if started && host.start_fault().is_none() {
            let tick = host.tick();
            if tick <= plan.last {
                let hash_now = sim.hash();
                for seat in 0..SEATS {
                    let ai = plan
                        .resume
                        .as_ref()
                        .is_some_and(|r| is_resume_ai(seat, &r.humans));
                    if ai {
                        continue;
                    }
                    let _ = host.submit_tick_input(
                        SeatId(seat),
                        tick,
                        &choose(&table, plan.sample, hash_now, seat, tick),
                    );
                }
            }
        }

        while host.start_fault().is_none()
            && let Some(frame) = host.poll_frame(now)
        {
            if frame.tick != sim.tick {
                return Err(format!(
                    "host frame {} does not continue sim {}",
                    frame.tick, sim.tick
                ));
            }
            frames += 1;
            sim.step(&frame);
            let hash = sim.hash();
            hashes.insert(frame.tick, hash);
            if plan.resume.is_none() && frame.tick == SAVE_TICK {
                let bytes = world_of(&sim);
                let loaded = LockSim::load_state(&bytes).map_err(|err| err.to_string())?;
                if loaded.hash() != hash {
                    return Err("save_state did not round-trip the world hash".to_owned());
                }
                world_at_n = Some(bytes);
                hash_at_n = Some(hash);
            }
            if plan.resume.is_some() {
                host.note_confirmed_state(&world_of(&sim));
            }
        }
        while let Some(event) = host.poll_event() {
            if let HostEvent::StartReload { seat, tick } = event {
                if tick != SAVE_TICK {
                    return Err(format!("reload of seat {} at tick {tick}", seat.0));
                }
                reloaded.push(seat.0);
            }
        }
        if started {
            send_host(&mut server, &mut host, |seat| peer_of.get(&seat).copied(), now);
        }
        server.flush(now);

        let host_done = hashes.contains_key(&plan.last);
        let seat_done = nodes
            .iter()
            .find(|node| node.seat.0 == 1)
            .is_some_and(|node| node.hashes.contains_key(&plan.last));
        if host.start_fault().is_some() || (host_done && seat_done) {
            break;
        }
        now += 1;
    }

    if host.start_fault().is_none() && !hashes.contains_key(&plan.last) {
        return Err(format!(
            "stopped at {frames} frames after {now} ms, short of tick {}",
            plan.last
        ));
    }
    let status = host.status(now.min(plan.cap_ms));
    let seat1_hashes = nodes
        .iter()
        .find(|node| node.seat.0 == 1)
        .map(|node| node.hashes.clone())
        .unwrap_or_default();
    Ok(SaveRun {
        hashes,
        seat1_hashes,
        world_at_n,
        hash_at_n,
        peer_seat1,
        seat1_name,
        fault: host.start_fault().map(str::to_owned),
        reloaded,
        frames,
        start_vote_state: status.start_vote_state,
        countdown_through,
    })
}

fn reference_plan(profile: &str, sample: bool, last: u64, cap_ms: u64) -> Plan {
    Plan {
        profile: profile.to_owned(),
        sample,
        last,
        cap_ms,
        port: 41_000,
        secret_stream: 3,
        name_prefix: "ref",
        resume: None,
    }
}

fn pair(
    profile: &str,
    sample: bool,
    extra: u64,
    cap_ms: u64,
    humans: Vec<u16>,
    corrupt: Option<u16>,
    host_vote_bad: bool,
) -> Result<PairProof, String> {
    let last = SAVE_TICK + extra;
    let reference = drive(&reference_plan(profile, sample, last, cap_ms))?;
    let world = reference
        .world_at_n
        .clone()
        .ok_or_else(|| "the reference never stepped the save tick".to_owned())?;
    let hash = reference
        .hash_at_n
        .ok_or_else(|| "the reference has no save hash".to_owned())?;
    let (world, save_id, pending_frames) = save_file(&world, hash)?;
    let host_vote = host_vote_bad.then_some(hash ^ 1);
    let resume = drive(&Plan {
        profile: profile.to_owned(),
        sample,
        last,
        cap_ms,
        port: 42_000,
        secret_stream: 11,
        name_prefix: "new",
        resume: Some(ResumePlan {
            world,
            hash,
            save_id,
            humans,
            corrupt,
            host_vote,
        }),
    })?;
    Ok(PairProof {
        reference,
        resume,
        extra,
        pending_frames,
        old_identity: OLD_IDENTITY,
        new_identity: new_identity(0),
        saved_delay: SAVED_DELAY,
    })
}

/// Reference and resume on `profile` for `extra` ticks after the save. Seats 2 and 3 keep the
/// order script.
pub fn script_pair(profile: &str, extra: u64) -> Result<PairProof, String> {
    let cap = if profile == "bad-wifi" { 90_000 } else { 55_000 };
    pair(profile, false, extra, cap, vec![1], None, false)
}

/// Same as [`script_pair`], with the sample input on seats 2 and 3 from the tick after the save.
pub fn sample_pair(profile: &str, extra: u64) -> Result<PairProof, String> {
    pair(profile, true, extra, 55_000, vec![1], None, false)
}

/// Seat 1 votes a bad hash once, is reloaded, and the match still runs.
pub fn corrupt_seat_pair(profile: &str, extra: u64) -> Result<PairProof, String> {
    pair(profile, false, extra, 30_000, vec![1, 3], Some(1), false)
}

/// The host votes a bad hash and the seats vote the save. The start ends.
pub fn host_mismatch(profile: &str) -> Result<MismatchProof, String> {
    let proof = pair(profile, false, 1, 20_000, vec![1, 3], None, true)?;
    Ok(MismatchProof {
        fault: proof.resume.fault,
        frames: proof.resume.frames,
        vote_state: proof.resume.start_vote_state,
    })
}
