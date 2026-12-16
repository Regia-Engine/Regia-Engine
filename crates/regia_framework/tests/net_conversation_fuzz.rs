// SPDX-License-Identifier: MPL-2.0
//! Seeded mutation fuzzing of the two wire messages of net conversations (ADR-3243, the ADR-1917
//! style: bounded and reproducible): `NetConversationMessage` (server to peer) and
//! `ConversationPick` (peer to server). Decoding mutated bytes must never panic, lengths stay within
//! their caps, and whatever decodes re-encodes to bytes that decode to the same message. A decoded
//! pick, however hostile, is then fed to a live server over `LoopbackHub`, which must refuse it with
//! a counted reason and keep running.
//!
//! `regia_test_utils::fuzz` covers file formats; like `regia_net`'s message fuzz files this keeps a
//! small copy of the same idea (SplitMix64, byte mutators). Time is a step counter; nothing sleeps.

use regia_ecs::prelude::*;
use regia_framework::conversation::net::{
    ChoicePolicy, ConversationPick, EndReason, MAX_CHOICE_OPTIONS, MAX_ID_BYTES, MAX_KEY_BYTES,
    NetConversationClient, NetConversationMessage, NetConversationStart, NetConversations, PickRefusal,
    Resolution, TieRule, WireBegin, WireChoice, WireEnd, WireLine, WireOption, WireRefused, WireResolved,
    WireTally, install_net_conversations, net_conversation_client, net_conversation_server,
};
use regia_framework::conversation::{
    ChoiceOption, ConversationAsset, ConversationLibrary, ConversationLine, DurationSource, Speaker, Step,
    VoiceSpec,
};
use regia_net::bits::{BitReader, BitWriter};
use regia_net::codec::{CodecContext, ReplicateCodec};
use regia_net::model::{NetMode, PeerId};
use regia_net::runtime::NetEntities;
use regia_net::testing::LoopbackHub;

const ITERATIONS: usize = 4_000;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// One random corruption: bit flips, overwrites, truncation, extension, swap or a hostile word.
fn mutate(input: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut out = input.to_vec();
    for _ in 0..1 + rng.below(4) {
        match rng.below(6) {
            0 if !out.is_empty() => {
                let i = rng.below(out.len());
                out[i] ^= 1 << rng.below(8);
            }
            1 if !out.is_empty() => {
                let i = rng.below(out.len());
                out[i] = rng.next() as u8;
            }
            2 => out.truncate(rng.below(out.len() + 1)),
            3 => {
                let extra = rng.below(32);
                out.extend((0..extra).map(|_| rng.next() as u8));
            }
            4 if out.len() > 1 => {
                let a = rng.below(out.len());
                let b = rng.below(out.len());
                out.swap(a, b);
            }
            _ if out.len() >= 4 => {
                let i = rng.below(out.len() - 3);
                let word = [u32::MAX, 0, 0x7FFF_FFFF, 0x8000_0000][rng.below(4)];
                out[i..i + 4].copy_from_slice(&word.to_le_bytes());
            }
            _ => out.push(rng.next() as u8),
        }
    }
    out
}

fn encode<M: ReplicateCodec>(m: &M) -> Vec<u8> {
    let entities = NetEntities::default();
    let cx = CodecContext::new(&entities);
    let mut w = BitWriter::new();
    m.encode(&mut w, &cx);
    w.finish()
}

fn decode<M: ReplicateCodec>(bytes: &[u8]) -> Option<M> {
    let entities = NetEntities::default();
    let cx = CodecContext::new(&entities);
    let mut r = BitReader::new(bytes);
    M::decode(&mut r, &cx).ok()
}

fn seeds() -> Vec<NetConversationMessage> {
    vec![
        NetConversationMessage::Begin(WireBegin {
            run: 1,
            conversation: "gate".into(),
            policy: ChoicePolicy::Vote,
            tie: TieRule::Initiator,
            initiator: Some(PeerId(3)),
        }),
        NetConversationMessage::Line(WireLine {
            run: 1,
            seq: 4,
            line: "l1".into(),
            speaker: "guard".into(),
            start_tick: 99_999,
            planned_us: 2_500_000,
        }),
        NetConversationMessage::Choice(WireChoice {
            run: 1,
            choice: 2,
            prompt: Some("k-prompt".into()),
            options: (0..4)
                .map(|i| WireOption {
                    text: format!("o-{i}"),
                    enabled: i != 2,
                })
                .collect(),
            start_tick: 50,
            deadline_tick: Some(650),
            can_choose: true,
        }),
        NetConversationMessage::Tally(WireTally {
            run: 1,
            choice: 2,
            votes: vec![3, 0, 1, 7],
            voters: 11,
            eligible: 12,
        }),
        NetConversationMessage::Resolved(WireResolved {
            run: 1,
            choice: 2,
            option: 3,
            how: Resolution::Picked { by: PeerId(9) },
            tie_broken: true,
        }),
        NetConversationMessage::Refused(WireRefused {
            run: 1,
            choice: 2,
            reason: PickRefusal::OptionOutOfRange,
        }),
        NetConversationMessage::End(WireEnd {
            run: 1,
            reason: EndReason::Stopped,
        }),
    ]
}

fn check_caps(m: &NetConversationMessage) {
    match m {
        NetConversationMessage::Begin(b) => assert!(b.conversation.len() <= MAX_ID_BYTES),
        NetConversationMessage::Line(l) => {
            assert!(l.line.len() <= MAX_ID_BYTES && l.speaker.len() <= MAX_ID_BYTES)
        }
        NetConversationMessage::Choice(c) => {
            assert!(c.options.len() <= MAX_CHOICE_OPTIONS);
            assert!(c.options.iter().all(|o| o.text.len() <= MAX_KEY_BYTES));
            assert!(c.prompt.as_ref().is_none_or(|p| p.len() <= MAX_KEY_BYTES));
        }
        NetConversationMessage::Tally(t) => assert!(t.votes.len() <= MAX_CHOICE_OPTIONS),
        _ => {}
    }
}

#[test]
fn mutated_conversation_messages_never_panic_and_round_trip() {
    let mut rng = Rng(0x5EED_C0DE);
    let seeds: Vec<Vec<u8>> = seeds().iter().map(encode).collect();
    for s in &seeds {
        let m: NetConversationMessage = decode(s).expect("seed decodes");
        assert_eq!(encode(&m), *s, "seed round trips");
    }
    let mut decoded = 0usize;
    for i in 0..ITERATIONS {
        let input = mutate(&seeds[i % seeds.len()], &mut rng);
        let Some(m) = decode::<NetConversationMessage>(&input) else {
            continue;
        };
        decoded += 1;
        check_caps(&m);
        let again = encode(&m);
        let back: NetConversationMessage = decode(&again).expect("a re-encoded message decodes");
        assert_eq!(back, m);
        assert_eq!(encode(&back), again);
    }
    assert!(
        decoded > ITERATIONS / 20,
        "the mutator keeps some inputs valid ({decoded})"
    );
}

#[test]
fn oversized_lengths_are_refused_before_allocating() {
    // A Choice that claims 2^40 options and a Begin with a 2^40-byte id.
    for tag in [0u64, 2] {
        let mut w = BitWriter::new();
        w.write_varint(tag);
        w.write_varint(1);
        if tag == 2 {
            w.write_varint(1);
            w.write_bool(false);
        }
        w.write_varint(1 << 40);
        assert!(decode::<NetConversationMessage>(&w.finish()).is_none());
    }
}

fn line(id: &str) -> ConversationLine {
    ConversationLine {
        id: id.into(),
        speaker: "guard".into(),
        text: format!("k-{id}"),
        note: String::new(),
        emotion: None,
        tags: Vec::new(),
        voice: VoiceSpec::None,
        duration: DurationSource::Fixed(500),
        cues: Vec::new(),
        priority: None,
        keep_breaks: false,
    }
}

fn setup(world: &mut World) {
    install_net_conversations(world);
    let mut lib = ConversationLibrary::default();
    lib.speakers.speakers.insert("guard".into(), Speaker::default());
    lib.conversations.insert(
        "ask".into(),
        ConversationAsset {
            format_version: 1,
            id: "ask".into(),
            notes: String::new(),
            lines: vec![line("q"), line("a")],
            steps: vec![
                Step::Line("q".into()),
                Step::Choice {
                    prompt: None,
                    options: vec![
                        ChoiceOption {
                            text: "o1".into(),
                            cond: None,
                            goto: "a".into(),
                        },
                        ChoiceOption {
                            text: "o2".into(),
                            cond: Some("never".into()),
                            goto: "a".into(),
                        },
                    ],
                },
                Step::Label("a".into()),
                Step::Line("a".into()),
                Step::End,
            ],
        },
    );
    world.insert_resource(lib);
}

#[test]
fn mutated_picks_are_refused_and_counted_by_a_live_server() {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 5, setup);
    hub.server
        .gameplay
        .add_systems((net_conversation_server, net_conversation_client).chain());
    let i = hub.add_client();
    hub.clients[i]
        .gameplay
        .add_systems((net_conversation_server, net_conversation_client).chain());
    hub.run(2);
    let lib = hub.server.world.resource::<ConversationLibrary>().clone();
    let mut req = NetConversationStart::new("ask");
    req.rules.policy = ChoicePolicy::FirstPick;
    req.rules.show_disabled = true;
    let run = hub
        .server
        .world
        .resource_mut::<NetConversations>()
        .start(&lib, req)
        .expect("starts");
    for _ in 0..200 {
        if hub.clients[i]
            .world
            .resource::<NetConversationClient>()
            .run(run)
            .is_some_and(|r| r.choice.is_some())
        {
            break;
        }
        hub.step();
    }
    let seed = encode(&ConversationPick {
        run: run.0,
        choice: 1,
        option: 1,
    });
    let mut rng = Rng(0xF0F0_1234);
    let mut sent = 0u64;
    for _ in 0..400 {
        let input = mutate(&seed, &mut rng);
        let Some(pick) = decode::<ConversationPick>(&input) else {
            continue;
        };
        assert_eq!(decode::<ConversationPick>(&encode(&pick)), Some(pick));
        // Only hostile picks: the one valid pick (run, choice 1, option 0) would end the choice.
        if pick.run == run.0 && pick.choice == 1 && pick.option == 0 {
            continue;
        }
        hub.clients[i]
            .world
            .resource_mut::<NetConversationClient>()
            .send_raw_pick(pick);
        sent += 1;
        // Stay inside the pick rate limit (10 per 60 ticks).
        hub.run(7);
    }
    hub.run(5);
    let stats = hub.server.world.resource::<NetConversations>().stats().clone();
    let refused: u64 = stats.refused.values().sum();
    assert!(sent > 50);
    assert_eq!(
        refused, sent,
        "every hostile pick is refused and counted: {:?}",
        stats.refused
    );
    assert_eq!(stats.picks_accepted, 0);
    assert!(
        hub.clients[i]
            .world
            .resource::<NetConversationClient>()
            .run(run)
            .is_some_and(|r| r.choice.is_some()),
        "the choice is still open"
    );
}
