// SPDX-License-Identifier: MPL-2.0
//! Conversations over the network (ADR-3243, spec 56 § 14): the server runs the conversation,
//! clients present it at the server's ticks. Runs a dedicated or listen server and clients over
//! `LoopbackHub` at fixed steps (no sockets, no wall clock) and checks what each peer showed, what
//! the server decided and what it refused.

use std::sync::{Arc, Mutex};

use regia_app::caption::{CaptionStart, CaptionTime};
use regia_ecs::ecs::message::Messages;
use regia_ecs::prelude::*;
use regia_framework::conversation::net::{
    Audience, ChoicePolicy, ChoiceRules, ConversationPick, NetConversationClient, NetConversationStart,
    NetConversations, NetRunId, NetVoiceSeekOutcome, PickRefusal, PresentedLine, TieRule,
    install_net_conversations, net_conversation_client, net_conversation_present, net_conversation_server,
};
use regia_framework::conversation::{
    ChoiceOption, ConversationAsset, ConversationLibrary, ConversationLine, ConversationVoice,
    DurationSource, FrameVoicePlayer, Speaker, Step, VoicePlayer, VoiceSeekResult, VoiceSpec, VoiceStart,
};
use regia_net::model::{NetMode, PeerId};
use regia_net::runtime::{ensure_resources, protocol_hash, server_remove_peer};
use regia_net::testing::{LoopbackHub, NetProcess};
use regia_ui::captions::CaptionClock;

/// Each line lasts 1 s: 60 ticks at the default 60 Hz.
const LINE_MS: u32 = 1000;
const TICK_US: u64 = 16_667;
const LINE_TICKS: u64 = 60;
const LEAD: u64 = regia_framework::conversation::net::DEFAULT_LEAD_TICKS as u64;

fn line(id: &str) -> ConversationLine {
    ConversationLine {
        id: id.into(),
        speaker: "guard".into(),
        text: format!("k-{id}"),
        note: String::new(),
        emotion: None,
        tags: Vec::new(),
        voice: VoiceSpec::None,
        duration: DurationSource::Fixed(LINE_MS),
        cues: Vec::new(),
        priority: None,
        keep_breaks: false,
    }
}

fn option(text: &str, cond: Option<&str>, goto: &str) -> ChoiceOption {
    ChoiceOption {
        text: text.into(),
        cond: cond.map(Into::into),
        goto: goto.into(),
    }
}

fn label(s: &str) -> Step {
    Step::Label(s.into())
}

fn say(s: &str) -> Step {
    Step::Line(s.into())
}

fn library() -> ConversationLibrary {
    let mut lib = ConversationLibrary::default();
    lib.speakers.speakers.insert("guard".into(), Speaker::default());
    let gate = ConversationAsset {
        format_version: 1,
        id: "gate".into(),
        notes: String::new(),
        lines: ["l1", "l2", "y1", "n1", "s1"].iter().map(|l| line(l)).collect(),
        steps: vec![
            say("l1"),
            say("l2"),
            Step::Choice {
                prompt: Some("k-prompt".into()),
                options: vec![
                    option("o-yes", None, "yes"),
                    option("o-no", None, "no"),
                    option("o-secret", Some("has_key"), "secret"),
                ],
            },
            label("yes"),
            say("y1"),
            Step::End,
            label("no"),
            say("n1"),
            Step::End,
            label("secret"),
            say("s1"),
            Step::End,
        ],
    };
    let branch = ConversationAsset {
        format_version: 1,
        id: "branch".into(),
        notes: String::new(),
        lines: ["o1", "c1"].iter().map(|l| line(l)).collect(),
        steps: vec![
            Step::Event("door_check".into()),
            Step::If {
                cond: "door_open".into(),
                then: "open".into(),
                else_: "shut".into(),
            },
            label("open"),
            say("o1"),
            Step::End,
            label("shut"),
            say("c1"),
            Step::End,
        ],
    };
    let mut v1 = line("v1");
    v1.voice = VoiceSpec::Explicit(
        [("en".to_string(), "vo/v1.ogg".to_string())]
            .into_iter()
            .collect(),
    );
    v1.duration = DurationSource::Clip;
    let voiced = ConversationAsset {
        format_version: 1,
        id: "voiced".into(),
        notes: String::new(),
        lines: vec![v1],
        steps: vec![say("v1"), Step::End],
    };
    lib.clips.insert("vo/v1.ogg".into(), Some(VOICE_US));
    lib.conversations.insert("gate".into(), gate);
    lib.conversations.insert("branch".into(), branch);
    lib.conversations.insert("voiced".into(), voiced);
    lib
}

/// The voiced line's clip length.
const VOICE_US: u64 = 2_000_000;

/// One started clip: its path and the length it was told.
type Played = (String, Option<u64>);

/// One started clip with its seek offset: `(path, remaining_us, offset_us)`.
type PlayedOffset = (String, Option<u64>, u64);

/// Records every clip started (including seek offsets) through the seek capability contract.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<PlayedOffset>>>);

impl VoicePlayer for Recorder {
    fn play(&mut self, clip: &str, duration_us: Option<u64>) -> Option<VoiceStart> {
        match self.play_from(clip, duration_us, 0) {
            VoiceSeekResult::Started(start) => Some(start),
            _ => None,
        }
    }
    fn supports_seek(&self) -> bool {
        true
    }
    fn play_from(&mut self, clip: &str, duration_us: Option<u64>, offset_us: u64) -> VoiceSeekResult {
        if offset_us > 0 && duration_us.is_some_and(|dur| offset_us >= dur) {
            return VoiceSeekResult::PastEnd;
        }
        let remaining = duration_us.map(|dur| dur.saturating_sub(offset_us));
        let Ok(mut played) = self.0.lock() else {
            return VoiceSeekResult::Failed;
        };
        played.push((clip.to_string(), remaining, offset_us));
        VoiceSeekResult::Started(VoiceStart {
            handle: played.len() as u64,
            start_us: 0,
            duration_us: remaining,
        })
    }
    fn playing(&self, _handle: u64) -> bool {
        true
    }
    fn stop(&mut self, _handle: u64, _fade_ms: u32) {}
}

impl Recorder {
    fn played(&self) -> Vec<Played> {
        self.0
            .lock()
            .map(|p| p.iter().map(|(c, d, _)| (c.clone(), *d)).collect())
            .unwrap_or_default()
    }

    fn played_with_offsets(&self) -> Vec<PlayedOffset> {
        self.0.lock().map(|p| p.clone()).unwrap_or_default()
    }
}

/// Custom override player that does NOT support seeking (uses default `supports_seek() == false`).
#[derive(Clone, Default)]
struct NonSeekingRecorder(Arc<Mutex<Vec<Played>>>);

impl VoicePlayer for NonSeekingRecorder {
    fn play(&mut self, clip: &str, duration_us: Option<u64>) -> Option<VoiceStart> {
        let mut played = self.0.lock().ok()?;
        played.push((clip.to_string(), duration_us));
        Some(VoiceStart {
            handle: played.len() as u64,
            start_us: 0,
            duration_us,
        })
    }
    fn playing(&self, _handle: u64) -> bool {
        true
    }
    fn stop(&mut self, _handle: u64, _fade_ms: u32) {}
}

impl NonSeekingRecorder {
    fn played(&self) -> Vec<Played> {
        self.0.lock().map(|p| p.clone()).unwrap_or_default()
    }
}

fn setup(world: &mut World) {
    install_net_conversations(world);
    world.insert_resource(library());
    world.insert_resource(CaptionClock(10_000_000));
}

fn schedule(p: &mut NetProcess) {
    p.gameplay.add_systems(
        (
            net_conversation_server,
            net_conversation_client,
            net_conversation_present,
        )
            .chain(),
    );
}

fn hub_in(mode: NetMode, clients: usize) -> LoopbackHub {
    let mut hub = LoopbackHub::new(mode, 11, setup);
    schedule(&mut hub.server);
    for _ in 0..clients {
        join(&mut hub);
    }
    hub
}

fn hub(clients: usize) -> LoopbackHub {
    hub_in(NetMode::DedicatedServer, clients)
}

fn join(hub: &mut LoopbackHub) -> usize {
    let i = hub.add_client();
    schedule(&mut hub.clients[i]);
    i
}

fn start(hub: &mut LoopbackHub, req: NetConversationStart) -> NetRunId {
    let lib = hub.server.world.resource::<ConversationLibrary>().clone();
    hub.server
        .world
        .resource_mut::<NetConversations>()
        .start(&lib, req)
        .expect("starts")
}

fn client(p: &NetProcess) -> &NetConversationClient {
    p.world.resource::<NetConversationClient>()
}

fn client_mut(p: &mut NetProcess) -> Mut<'_, NetConversationClient> {
    p.world.resource_mut::<NetConversationClient>()
}

fn history(p: &NetProcess) -> Vec<PresentedLine> {
    client(p).history().cloned().collect()
}

fn lines(p: &NetProcess) -> Vec<String> {
    history(p).into_iter().map(|l| l.line).collect()
}

fn server(hub: &LoopbackHub) -> &NetConversations {
    hub.server.world.resource::<NetConversations>()
}

fn refused(hub: &LoopbackHub, reason: PickRefusal) -> u64 {
    server(hub)
        .stats()
        .refused
        .get(reason.code())
        .copied()
        .unwrap_or(0)
}

/// Steps until every client of `which` shows the run's choice (at most `limit` steps).
fn until_choice(hub: &mut LoopbackHub, run: NetRunId, which: &[usize], limit: usize) {
    for _ in 0..limit {
        if which.iter().all(|&i| {
            client(&hub.clients[i])
                .run(run)
                .is_some_and(|r| r.choice.as_ref().is_some_and(|c| c.offered))
        }) {
            return;
        }
        hub.step();
    }
    panic!("no choice within {limit} steps");
}

fn run_done(hub: &LoopbackHub, run: NetRunId) -> bool {
    server(hub).runs().iter().all(|r| r.run != run.0)
}

fn until_done(hub: &mut LoopbackHub, run: NetRunId, limit: usize) {
    for _ in 0..limit {
        if run_done(hub, run) {
            // One more step delivers the End.
            hub.run(3);
            return;
        }
        hub.step();
    }
    panic!("run not done within {limit} steps");
}

fn last_resolved(p: &NetProcess, hub_run: NetRunId) -> Option<(u32, u32, &'static str)> {
    client(p).run(hub_run).and_then(|r| r.last_resolved)
}

#[test]
fn two_clients_see_the_same_lines_at_the_same_ticks() {
    let mut hub = hub(2);
    hub.run(2);
    let mut req = NetConversationStart::new("gate");
    req.rules = ChoiceRules::new(ChoicePolicy::FirstPick);
    let run = start(&mut hub, req);
    until_choice(&mut hub, run, &[0, 1], 400);
    client_mut(&mut hub.clients[0]).pick(run, 0).expect("pick");
    until_done(&mut hub, run, 400);

    let a = history(&hub.clients[0]);
    let b = history(&hub.clients[1]);
    assert_eq!(lines(&hub.clients[0]), ["gate#l1", "gate#l2", "gate#y1"]);
    assert_eq!(a, b, "both clients show the same lines at the same ticks");
    for l in &a {
        assert_eq!(
            l.presented_tick, l.start_tick,
            "the lead covers the link: no late start"
        );
        assert_eq!(l.offset_us, 0);
    }
    // Consecutive lines start one line length apart; the line after the choice a lead after the pick.
    assert_eq!(a[1].start_tick - a[0].start_tick, LINE_TICKS);
    assert!(a[2].start_tick > a[1].start_tick + LINE_TICKS);
    let stats = server(&hub).stats().clone();
    assert_eq!(stats.lines, 3);
    assert_eq!(stats.picks_accepted, 1);
    assert_eq!(stats.runs_ended, 1);
    for c in &hub.clients {
        assert!(client(c).runs().is_empty(), "the End reached every client");
        assert_eq!(client(c).stats().lines_presented, 3);
    }
}

#[test]
fn captions_use_the_server_length_and_start_at_the_line_tick() {
    let mut hub = hub(1);
    hub.run(2);
    let run = start(&mut hub, NetConversationStart::new("branch"));
    until_done(&mut hub, run, 200);
    let starts: Vec<CaptionStart> = hub.clients[0]
        .world
        .resource::<Messages<CaptionStart>>()
        .iter_current_update_messages()
        .cloned()
        .collect();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].planned_us, u64::from(LINE_MS) * 1000);
    assert_eq!(starts[0].start, CaptionTime::AtMicros(10_000_000));
}

#[test]
fn a_late_joiner_starts_mid_line_at_the_right_offset() {
    let mut hub = hub(1);
    hub.run(2);
    let run = start(&mut hub, NetConversationStart::new("gate"));
    // Into the first line by 20 ticks.
    hub.run(LEAD as usize + 20);
    let late = join(&mut hub);
    hub.run(3);
    let first = history(&hub.clients[0]);
    let joined = history(&hub.clients[late]);
    assert_eq!(joined.len(), 1, "the late joiner shows the current line");
    let l = &joined[0];
    assert_eq!(l.line, "gate#l1");
    assert_eq!(
        l.start_tick, first[0].start_tick,
        "the same line tick as the first client"
    );
    assert!(l.presented_tick > l.start_tick);
    assert_eq!(l.offset_us, (l.presented_tick - l.start_tick) * TICK_US);
    assert!(l.offset_us >= 15 * TICK_US && l.offset_us < u64::from(LINE_MS) * 1000);
    // Its caption started that far in the past on its caption clock.
    let starts: Vec<CaptionStart> = hub.clients[late]
        .world
        .resource::<Messages<CaptionStart>>()
        .iter_current_update_messages()
        .cloned()
        .collect();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].start, CaptionTime::AtMicros(10_000_000 - l.offset_us));
    assert_eq!(client(&hub.clients[late]).stats().lines_late, 1);
    assert_eq!(
        server(&hub).stats().catch_ups,
        1,
        "only the late joiner caught up"
    );
    // From then on it follows the others.
    until_choice(&mut hub, run, &[0, late], 300);
    assert_eq!(lines(&hub.clients[late]), ["gate#l1", "gate#l2"]);
    assert_eq!(history(&hub.clients[late])[1], history(&hub.clients[0])[1]);
}

#[test]
fn the_initiator_picks_and_another_players_pick_is_refused() {
    let mut hub = hub(2);
    hub.run(2);
    let mut req = NetConversationStart::new("gate");
    req.initiator = Some(hub.clients[0].peer);
    let run = start(&mut hub, req);
    until_choice(&mut hub, run, &[0, 1], 400);
    let other = client(&hub.clients[1])
        .run(run)
        .and_then(|r| r.choice.clone())
        .expect("choice");
    assert!(!other.can_choose, "only the initiator is told it may pick");
    assert_eq!(
        client_mut(&mut hub.clients[1]).pick(run, 1).map_err(|e| e.code()),
        Err("pick_not_allowed"),
        "the local check refuses"
    );
    // Sent anyway, the server refuses it, counts it and says why.
    client_mut(&mut hub.clients[1]).send_raw_pick(ConversationPick {
        run: run.0,
        choice: other.choice,
        option: 1,
    });
    hub.run(4);
    assert_eq!(refused(&hub, PickRefusal::NotAllowed), 1);
    assert_eq!(
        client(&hub.clients[1]).last_refusal().map(|r| r.reason),
        Some(PickRefusal::NotAllowed)
    );
    assert!(
        client(&hub.clients[1])
            .run(run)
            .is_some_and(|r| r.choice.is_some()),
        "still open"
    );
    client_mut(&mut hub.clients[0])
        .pick(run, 1)
        .expect("initiator picks");
    until_done(&mut hub, run, 400);
    assert_eq!(lines(&hub.clients[1]), ["gate#l1", "gate#l2", "gate#n1"]);
    assert_eq!(lines(&hub.clients[0]), lines(&hub.clients[1]));
}

fn vote_hub(clients: usize, rules: ChoiceRules, initiator: Option<usize>) -> (LoopbackHub, NetRunId, u32) {
    let mut hub = hub(clients);
    hub.run(2);
    let mut req = NetConversationStart::new("gate");
    req.rules = rules;
    req.initiator = initiator.map(|i| hub.clients[i].peer);
    let run = start(&mut hub, req);
    let all: Vec<usize> = (0..clients).collect();
    until_choice(&mut hub, run, &all, 400);
    let choice = client(&hub.clients[0])
        .run(run)
        .and_then(|r| r.choice.as_ref())
        .map(|c| c.choice)
        .expect("choice");
    (hub, run, choice)
}

#[test]
fn a_vote_resolves_by_majority_before_the_timeout() {
    let (mut hub, run, choice) = vote_hub(3, ChoiceRules::vote(600, TieRule::LowestIndex), None);
    client_mut(&mut hub.clients[0]).pick(run, 1).expect("vote");
    hub.run(3);
    let tally = client(&hub.clients[2])
        .run(run)
        .and_then(|r| r.choice.clone())
        .expect("open");
    assert_eq!(tally.votes, [0, 1]);
    assert_eq!((tally.voters, tally.eligible), (1, 3));
    client_mut(&mut hub.clients[1]).pick(run, 1).expect("vote");
    hub.run(3);
    for c in &hub.clients {
        assert_eq!(last_resolved(c, run), Some((choice, 1, "majority")));
    }
    assert_eq!(server(&hub).stats().timeouts, 0);
    until_done(&mut hub, run, 300);
    assert_eq!(lines(&hub.clients[2]), ["gate#l1", "gate#l2", "gate#n1"]);
}

#[test]
fn a_vote_times_out_and_the_tie_rule_decides() {
    // Lowest index: one vote each for 0 and 1, the third player silent.
    let (mut hub, run, choice) = vote_hub(3, ChoiceRules::vote(30, TieRule::LowestIndex), None);
    client_mut(&mut hub.clients[0]).pick(run, 1).expect("vote");
    client_mut(&mut hub.clients[1]).pick(run, 0).expect("vote");
    hub.run(5);
    assert!(
        last_resolved(&hub.clients[2], run).is_none(),
        "no majority, not everyone voted"
    );
    hub.run(40);
    assert_eq!(last_resolved(&hub.clients[2], run), Some((choice, 0, "timeout")));
    let stats = server(&hub).stats().clone();
    assert_eq!((stats.timeouts, stats.ties_broken), (1, 1));

    // The initiator's vote breaks the same tie the other way.
    let (mut hub, run, choice) = vote_hub(3, ChoiceRules::vote(30, TieRule::Initiator), Some(0));
    client_mut(&mut hub.clients[0]).pick(run, 1).expect("vote");
    client_mut(&mut hub.clients[1]).pick(run, 0).expect("vote");
    hub.run(45);
    assert_eq!(last_resolved(&hub.clients[1], run), Some((choice, 1, "timeout")));

    // Nobody votes: the timeout takes the tie rule over every enabled option.
    let (mut hub, run, choice) = vote_hub(2, ChoiceRules::vote(30, TieRule::LowestIndex), None);
    hub.run(45);
    assert_eq!(last_resolved(&hub.clients[0], run), Some((choice, 0, "timeout")));
}

#[test]
fn everyone_voting_ends_the_vote_with_the_most_votes() {
    let (mut hub, run, choice) = vote_hub(2, ChoiceRules::vote(600, TieRule::LowestIndex), None);
    client_mut(&mut hub.clients[0]).pick(run, 1).expect("vote");
    client_mut(&mut hub.clients[1]).pick(run, 0).expect("vote");
    hub.run(4);
    assert_eq!(
        last_resolved(&hub.clients[0], run),
        Some((choice, 0, "all_voted"))
    );
    // A changed vote is counted once.
    let (mut hub, run, _) = vote_hub(3, ChoiceRules::vote(600, TieRule::LowestIndex), None);
    client_mut(&mut hub.clients[0]).pick(run, 0).expect("vote");
    hub.run(3);
    client_mut(&mut hub.clients[0]).pick(run, 1).expect("vote again");
    hub.run(3);
    let tally = client(&hub.clients[1])
        .run(run)
        .and_then(|r| r.choice.clone())
        .expect("open");
    assert_eq!(tally.votes, [0, 1]);
    assert_eq!(server(&hub).stats().votes_changed, 1);
}

#[test]
fn forged_and_disabled_options_are_refused_and_counted() {
    let mut rules = ChoiceRules::new(ChoicePolicy::FirstPick);
    rules.show_disabled = true;
    let (mut hub, run, choice) = vote_hub(1, rules, None);
    let open = client(&hub.clients[0])
        .run(run)
        .and_then(|r| r.choice.clone())
        .expect("open");
    assert_eq!(
        open.options,
        [
            ("o-yes".to_string(), true),
            ("o-no".to_string(), true),
            ("o-secret".to_string(), false)
        ],
        "the option whose condition is false is offered disabled"
    );
    for (option, choice_seq, run_id) in [
        (99, choice, run.0),
        (2, choice, run.0),
        (0, choice + 5, run.0),
        (0, choice, 77),
    ] {
        client_mut(&mut hub.clients[0]).send_raw_pick(ConversationPick {
            run: run_id,
            choice: choice_seq,
            option,
        });
        hub.run(3);
    }
    assert_eq!(refused(&hub, PickRefusal::OptionOutOfRange), 1);
    assert_eq!(refused(&hub, PickRefusal::OptionDisabled), 1);
    assert_eq!(refused(&hub, PickRefusal::NoChoice), 1);
    assert_eq!(refused(&hub, PickRefusal::UnknownRun), 1);
    assert_eq!(client(&hub.clients[0]).stats().refusals, 4);
    assert!(
        client(&hub.clients[0])
            .run(run)
            .is_some_and(|r| r.choice.is_some()),
        "still open"
    );
    client_mut(&mut hub.clients[0]).pick(run, 0).expect("pick");
    hub.run(3);
    // A pick for the decided choice is stale.
    client_mut(&mut hub.clients[0]).send_raw_pick(ConversationPick {
        run: run.0,
        choice,
        option: 1,
    });
    hub.run(3);
    assert_eq!(refused(&hub, PickRefusal::StaleChoice), 1);
    until_done(&mut hub, run, 300);
    assert_eq!(lines(&hub.clients[0]), ["gate#l1", "gate#l2", "gate#y1"]);
}

#[test]
fn a_server_condition_branches_the_same_for_every_client() {
    for (open, expect) in [(true, "branch#o1"), (false, "branch#c1")] {
        let mut hub = hub(2);
        hub.run(2);
        hub.server
            .world
            .resource_mut::<NetConversations>()
            .flags
            .set("door_open", open);
        // The clients' own flags say the opposite; they never decide a branch.
        for c in &mut hub.clients {
            c.world
                .resource_mut::<NetConversations>()
                .flags
                .set("door_open", !open);
        }
        let run = start(&mut hub, NetConversationStart::new("branch"));
        until_done(&mut hub, run, 200);
        for c in &hub.clients {
            assert_eq!(lines(c), [expect]);
        }
        let events: Vec<String> = hub
            .server
            .world
            .resource::<Messages<regia_framework::conversation::net::NetConversationEvent>>()
            .iter_current_update_messages()
            .map(|e| e.name.clone())
            .collect();
        assert_eq!(events, ["door_check"], "events run on the server");
        for c in &hub.clients {
            let client_events = c
                .world
                .resource::<Messages<regia_framework::conversation::net::NetConversationEvent>>()
                .iter_current_update_messages()
                .count();
            assert_eq!(client_events, 0, "and nowhere else");
        }
    }
}

#[test]
fn a_client_disconnecting_during_a_vote_does_not_stall_it() {
    let (mut hub, run, choice) = vote_hub(3, ChoiceRules::vote(6000, TieRule::LowestIndex), None);
    client_mut(&mut hub.clients[0]).pick(run, 1).expect("vote");
    hub.run(3);
    assert!(last_resolved(&hub.clients[0], run).is_none());
    // The two silent voters leave: the one vote left is everyone's.
    for i in [1, 2] {
        let peer = hub.clients[i].peer;
        server_remove_peer(&mut hub.server.world, peer);
        hub.clients[i].connected = false;
    }
    hub.run(3);
    assert_eq!(last_resolved(&hub.clients[0], run), Some((choice, 1, "majority")));
    assert_eq!(
        server(&hub).stats().timeouts,
        0,
        "well before the 6000-tick timeout"
    );
    // Everyone gone: a later choice of a new run resolves without anyone.
    server_remove_peer(&mut hub.server.world, hub.clients[0].peer);
    hub.clients[0].connected = false;
    let mut req = NetConversationStart::new("gate");
    req.rules = ChoiceRules::vote(6000, TieRule::LowestIndex);
    let run2 = start(&mut hub, req);
    for _ in 0..600 {
        if run_done(&hub, run2) {
            break;
        }
        hub.step();
    }
    assert!(run_done(&hub, run2), "an empty audience never stalls a run");
}

#[test]
fn the_initiator_leaving_lets_the_others_pick() {
    let mut hub = hub(2);
    hub.run(2);
    let mut req = NetConversationStart::new("gate");
    req.initiator = Some(hub.clients[0].peer);
    let run = start(&mut hub, req);
    until_choice(&mut hub, run, &[1], 400);
    assert!(
        !client(&hub.clients[1])
            .run(run)
            .and_then(|r| r.choice.as_ref())
            .is_some_and(|c| c.can_choose)
    );
    server_remove_peer(&mut hub.server.world, hub.clients[0].peer);
    hub.clients[0].connected = false;
    hub.run(3);
    assert!(
        client(&hub.clients[1])
            .run(run)
            .and_then(|r| r.choice.as_ref())
            .is_some_and(|c| c.can_choose)
    );
    assert_eq!(server(&hub).stats().initiator_fallbacks, 1);
    client_mut(&mut hub.clients[1]).pick(run, 0).expect("now it may");
    until_done(&mut hub, run, 300);
    assert_eq!(lines(&hub.clients[1]), ["gate#l1", "gate#l2", "gate#y1"]);
}

#[test]
fn a_radius_audience_follows_positions() {
    use regia_core::math::Vec3;
    let mut hub = hub(2);
    hub.run(2);
    let (near, far) = (hub.clients[0].peer, hub.clients[1].peer);
    {
        let mut conv = hub.server.world.resource_mut::<NetConversations>();
        conv.set_peer_position(near, Vec3::new(1.0, 0.0, 0.0));
        conv.set_peer_position(far, Vec3::new(50.0, 0.0, 0.0));
    }
    let mut req = NetConversationStart::new("gate");
    req.audience = Audience::Radius {
        center: Vec3::ZERO,
        radius: 10.0,
    };
    let run = start(&mut hub, req);
    hub.run(LEAD as usize + 10);
    assert_eq!(lines(&hub.clients[0]), ["gate#l1"]);
    assert!(lines(&hub.clients[1]).is_empty(), "out of range sees nothing");
    // The far player walks in mid-line: it catches up at the right offset.
    hub.server
        .world
        .resource_mut::<NetConversations>()
        .set_peer_position(far, Vec3::new(5.0, 0.0, 0.0));
    hub.run(3);
    let caught = history(&hub.clients[1]);
    assert_eq!(caught.len(), 1);
    assert!(caught[0].offset_us > 0);
    // Just past the radius but inside 1.1x: stays (hysteresis). Then out: the run ends for it.
    hub.server
        .world
        .resource_mut::<NetConversations>()
        .set_peer_position(near, Vec3::new(10.5, 0.0, 0.0));
    hub.run(3);
    assert!(client(&hub.clients[0]).run(run).is_some());
    hub.server
        .world
        .resource_mut::<NetConversations>()
        .set_peer_position(near, Vec3::new(30.0, 0.0, 0.0));
    hub.run(3);
    assert!(client(&hub.clients[0]).run(run).is_none());
    assert_eq!(server(&hub).stats().left_audience, 1);
    assert_eq!(server(&hub).members(run), Some(vec![far]));
}

#[test]
fn a_peer_list_audience_shows_only_those_peers() {
    let mut hub = hub(2);
    hub.run(2);
    let mut req = NetConversationStart::new("branch");
    req.audience = Audience::Peers(vec![hub.clients[1].peer]);
    let run = start(&mut hub, req);
    until_done(&mut hub, run, 200);
    assert!(lines(&hub.clients[0]).is_empty());
    assert_eq!(lines(&hub.clients[1]), ["branch#c1"]);
}

#[test]
fn a_listen_server_host_presents_and_picks_as_a_player() {
    let mut hub = hub_in(NetMode::ListenServer, 1);
    hub.run(2);
    let run = start(&mut hub, NetConversationStart::new("gate"));
    // The initiator defaults to the host.
    for _ in 0..400 {
        if client(&hub.server)
            .run(run)
            .is_some_and(|r| r.choice.as_ref().is_some_and(|c| c.can_choose && c.offered))
        {
            break;
        }
        hub.step();
    }
    assert!(
        server(&hub)
            .members(run)
            .is_some_and(|m| m.contains(&PeerId::SERVER))
    );
    client_mut(&mut hub.server).pick(run, 1).expect("host picks");
    until_done(&mut hub, run, 400);
    assert_eq!(lines(&hub.server), ["gate#l1", "gate#l2", "gate#n1"]);
    assert_eq!(lines(&hub.clients[0]), lines(&hub.server));
    let host = history(&hub.server);
    let remote = history(&hub.clients[0]);
    for (h, r) in host.iter().zip(&remote) {
        assert_eq!(h.start_tick, r.start_tick);
    }
    assert!(client(&hub.clients[0]).run(run).is_none());
}

#[test]
fn the_plugin_off_leaves_the_protocol_hash_unchanged() {
    let mut base = World::new();
    ensure_resources(&mut base);
    let mut without = World::new();
    ensure_resources(&mut without);
    // The conversation resources alone register no net message.
    without.insert_resource(library());
    without.init_resource::<regia_framework::conversation::ConversationRunner>();
    assert_eq!(protocol_hash(&base), protocol_hash(&without));
    let mut with = World::new();
    ensure_resources(&mut with);
    install_net_conversations(&mut with);
    assert_ne!(
        protocol_hash(&base),
        protocol_hash(&with),
        "the plugin's messages are protocol"
    );
    let mut again = World::new();
    ensure_resources(&mut again);
    install_net_conversations(&mut again);
    assert_eq!(
        protocol_hash(&with),
        protocol_hash(&again),
        "and the same on every process"
    );
}

#[test]
fn a_late_joiner_hears_the_rest_of_the_voice_clip() {
    let mut hub = hub(1);
    let early = Recorder::default();
    hub.clients[0]
        .world
        .insert_resource(ConversationVoice(Some(Box::new(early.clone()))));
    hub.run(2);
    let run = start(&mut hub, NetConversationStart::new("voiced"));
    hub.run(LEAD as usize + 30);
    let late = join(&mut hub);
    let rec = Recorder::default();
    hub.clients[late]
        .world
        .insert_resource(ConversationVoice(Some(Box::new(rec.clone()))));
    hub.run(3);
    assert_eq!(early.played(), [("vo/v1.ogg".to_string(), Some(VOICE_US))]);
    let joined = history(&hub.clients[late]);
    assert_eq!(joined.len(), 1);
    let offset = joined[0].offset_us;
    assert!(offset > 0);
    assert_eq!(rec.played(), [("vo/v1.ogg".to_string(), Some(VOICE_US - offset))]);
    // The server timed the line by its clip: 2 s.
    let line = &server(&hub).runs()[0].line;
    let end = line.as_ref().and_then(|l| l["end_tick"].as_u64()).expect("line");
    let begin = line
        .as_ref()
        .and_then(|l| l["start_tick"].as_u64())
        .expect("line");
    assert_eq!(end - begin, VOICE_US.div_ceil(TICK_US));
    until_done(&mut hub, run, 300);
}

#[test]
fn a_relevance_audience_without_relevance_shows_every_peer() {
    let mut hub = hub(2);
    hub.run(2);
    let anchor = hub.server.world.spawn_empty().id();
    let mut req = NetConversationStart::new("branch");
    req.audience = Audience::Relevant { anchor };
    let run = start(&mut hub, req);
    until_done(&mut hub, run, 200);
    for c in &hub.clients {
        assert_eq!(lines(c), ["branch#c1"]);
    }
}

#[test]
fn a_pick_before_the_choice_starts_is_refused() {
    let mut hub = hub(1);
    hub.run(2);
    let mut req = NetConversationStart::new("gate");
    req.rules = ChoiceRules::new(ChoicePolicy::FirstPick);
    let run = start(&mut hub, req);
    // The choice has arrived but its start tick (a lead later) has not come.
    for _ in 0..400 {
        if client(&hub.clients[0])
            .run(run)
            .is_some_and(|r| r.choice.is_some())
        {
            break;
        }
        hub.step();
    }
    let open = client(&hub.clients[0])
        .run(run)
        .and_then(|r| r.choice.clone())
        .expect("received");
    assert!(!open.offered);
    assert!(client(&hub.clients[0]).est_tick() < open.start_tick);
    assert_eq!(
        client_mut(&mut hub.clients[0]).pick(run, 0).map_err(|e| e.code()),
        Err("pick_too_early")
    );
    client_mut(&mut hub.clients[0]).send_raw_pick(ConversationPick {
        run: run.0,
        choice: open.choice,
        option: 0,
    });
    hub.run(2);
    assert_eq!(refused(&hub, PickRefusal::TooEarly), 1);
    until_choice(&mut hub, run, &[0], 50);
    client_mut(&mut hub.clients[0])
        .pick(run, 0)
        .expect("now it has started");
    until_done(&mut hub, run, 300);
    assert_eq!(lines(&hub.clients[0]), ["gate#l1", "gate#l2", "gate#y1"]);
}

#[test]
fn a_pick_after_the_last_run_ends_is_still_answered() {
    let mut hub = hub_in(NetMode::ListenServer, 1);
    hub.run(2);
    let run = start(&mut hub, NetConversationStart::new("branch"));
    until_done(&mut hub, run, 200);
    assert!(server(&hub).runs().is_empty(), "no run is left on the server");
    let late = ConversationPick {
        run: run.0,
        choice: 1,
        option: 0,
    };
    client_mut(&mut hub.clients[0]).send_raw_pick(late);
    client_mut(&mut hub.server).send_raw_pick(late);
    hub.run(4);
    assert_eq!(refused(&hub, PickRefusal::UnknownRun), 2);
    for (who, p) in [("host", &hub.server), ("client", &hub.clients[0])] {
        assert_eq!(
            client(p).last_refusal().map(|r| r.reason),
            Some(PickRefusal::UnknownRun),
            "{who} is told why"
        );
        assert_eq!(client(p).stats().refusals, 1, "{who}");
    }
}

#[test]
fn a_server_stall_does_not_skip_the_next_line() {
    let mut hub = hub(1);
    hub.run(2);
    let run = start(&mut hub, NetConversationStart::new("gate"));
    hub.run(LEAD as usize + 10);
    assert_eq!(lines(&hub.clients[0]), ["gate#l1"]);
    // The server stalls: the client counts fixed steps the server never ran, far past the next line.
    for _ in 0..2 * LINE_TICKS {
        hub.clients[0].tick();
    }
    until_choice(&mut hub, run, &[0], 300);
    assert_eq!(lines(&hub.clients[0]), ["gate#l1", "gate#l2"]);
    let second = &history(&hub.clients[0])[1];
    assert_eq!(
        (second.presented_tick, second.offset_us),
        (second.start_tick, 0),
        "shown at its start tick on the corrected clock"
    );
    assert_eq!(client(&hub.clients[0]).stats().lines_missed, 0);
}

/// KIF-2334: a custom ConversationVoice override that does not support seeking must not silently
/// restart a late joiner's clip from offset 0, and must report a precise unsupported outcome while
/// still playing offset-0 lines normally.
#[test]
fn kib_media_voice_lifecycle_non_seeking_override_does_not_restart_late_clip() {
    let mut hub = hub(1);
    let early = NonSeekingRecorder::default();
    hub.clients[0]
        .world
        .insert_resource(ConversationVoice(Some(Box::new(early.clone()))));
    hub.run(2);
    let run = start(&mut hub, NetConversationStart::new("voiced"));
    hub.run(LEAD as usize + 30);

    // On-time client (offset 0) still plays normally even on a non-seeking override.
    assert_eq!(early.played(), [("vo/v1.ogg".to_string(), Some(VOICE_US))]);
    let early_seek = client(&hub.clients[0]).last_voice_seek().expect("recorded seek");
    assert_eq!(early_seek.offset_us, 0);
    assert_eq!(early_seek.outcome, NetVoiceSeekOutcome::Started);
    assert_eq!(client(&hub.clients[0]).voice_seek_unsupported(), 0);

    let late = join(&mut hub);
    let non_seeking = NonSeekingRecorder::default();
    hub.clients[late]
        .world
        .insert_resource(ConversationVoice(Some(Box::new(non_seeking.clone()))));
    hub.run(3);

    let joined = history(&hub.clients[late]);
    assert_eq!(joined.len(), 1);
    let offset = joined[0].offset_us;
    assert!(offset > 0, "late joiner has non-zero offset");
    assert!(
        non_seeking.played().is_empty(),
        "a non-seeking override must not restart the clip from offset 0: {:?}",
        non_seeking.played()
    );
    let late_client = client(&hub.clients[late]);
    assert_eq!(late_client.voice_seek_unsupported(), 1);
    let seek = late_client.last_voice_seek().expect("recorded unsupported seek");
    assert_eq!(seek.clip, "vo/v1.ogg");
    assert_eq!(seek.offset_us, offset);
    assert_eq!(seek.outcome, NetVoiceSeekOutcome::Unsupported);
    until_done(&mut hub, run, 300);
}

/// KIF-2334: a seek-capable ConversationVoice override receives the exact late-join offset and
/// remaining duration, and skips playback cleanly with `PastEnd` when the offset meets or exceeds
/// the clip length (without restarting).
#[test]
fn kib_media_voice_lifecycle_seeking_override_seeks_offset_and_clips_past_end() {
    let mut hub = hub(1);
    let early = Recorder::default();
    hub.clients[0]
        .world
        .insert_resource(ConversationVoice(Some(Box::new(early.clone()))));
    hub.run(2);
    let run = start(&mut hub, NetConversationStart::new("voiced"));
    hub.run(LEAD as usize + 30);

    // Late joiner 1: seek-capable override with matching 2 s clip seeks to exact non-zero offset.
    let late_seek = join(&mut hub);
    let rec = Recorder::default();
    hub.clients[late_seek]
        .world
        .insert_resource(ConversationVoice(Some(Box::new(rec.clone()))));

    // Late joiner 2: local clip is shorter (200 ms) than the late offset (~500 ms) => PastEnd.
    let late_past_end = join(&mut hub);
    let past_rec = Recorder::default();
    hub.clients[late_past_end]
        .world
        .resource_mut::<ConversationLibrary>()
        .clips
        .insert("vo/v1.ogg".into(), Some(200_000));
    hub.clients[late_past_end]
        .world
        .insert_resource(ConversationVoice(Some(Box::new(past_rec.clone()))));

    hub.run(3);

    let offset_1 = history(&hub.clients[late_seek])[0].offset_us;
    assert!(offset_1 > 0);
    assert_eq!(
        rec.played_with_offsets(),
        [("vo/v1.ogg".to_string(), Some(VOICE_US - offset_1), offset_1)],
        "seek-capable override receives exact offset and remaining duration"
    );
    assert_eq!(
        client(&hub.clients[late_seek])
            .last_voice_seek()
            .map(|r| (r.offset_us, r.outcome)),
        Some((offset_1, NetVoiceSeekOutcome::Started))
    );

    let offset_2 = history(&hub.clients[late_past_end])[0].offset_us;
    assert!(offset_2 >= 200_000);
    assert!(
        past_rec.played_with_offsets().is_empty(),
        "offset past local clip end must not start or restart the clip"
    );
    let past_client = client(&hub.clients[late_past_end]);
    assert_eq!(past_client.voice_seek_past_end(), 1);
    assert_eq!(
        past_client.last_voice_seek().map(|r| (r.offset_us, r.outcome)),
        Some((offset_2, NetVoiceSeekOutcome::PastEnd))
    );

    // FrameVoicePlayer capability contract directly: offset 0, mid-clip seek, and past-end clip.
    let mut fp = FrameVoicePlayer::new(48_000);
    assert!(fp.supports_seek());
    let VoiceSeekResult::Started(s0) = fp.play_from("vo/a.ogg", Some(1_000_000), 250_000) else {
        panic!("expected mid-clip start");
    };
    assert_eq!(s0.duration_us, Some(750_000));
    assert_eq!(fp.offsets, vec![(s0.handle, 250_000)]);
    assert!(fp.playing(s0.handle));
    fp.frames += 36_000; // 750 ms at 48 kHz
    assert!(!fp.playing(s0.handle), "seeked voice ends after remaining length");
    assert_eq!(
        fp.play_from("vo/b.ogg", Some(500_000), 500_000),
        VoiceSeekResult::PastEnd
    );
    assert_eq!(
        fp.play_from("vo/c.ogg", Some(500_000), 750_000),
        VoiceSeekResult::PastEnd
    );
    assert_eq!(fp.played.len(), 1, "PastEnd never starts a handle");

    until_done(&mut hub, run, 300);
}
