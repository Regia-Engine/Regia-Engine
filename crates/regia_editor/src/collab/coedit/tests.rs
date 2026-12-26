// SPDX-License-Identifier: MPL-2.0
//! Co-editing stream-core acceptance (spec 127 § 13): the frame codec, the hello admission
//! binding, the request pipeline and the deterministic loopback harness. No sockets, no clock, no
//! sleeps: pump steps are virtual time and bytes move between in-process peers through the real
//! codec.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::net::SocketAddr;

use regia_core::id::Guid;
use serde_json::{Value, json};

use super::client::EditClient;
use super::ecs::EcsEditWorld;
use super::frame::{
    self, ASSET_CHUNK_PAYLOAD, Capability, Document, EditCommand, FRAME_TOO_LARGE, Frame, FrameReader,
    MAX_BODY, MAX_FRAME, MAX_PLAINTEXT, RequestId, SCHEMA_MISMATCH,
};
use super::host::{ChannelId, EditHost};
use super::*;

// ---------------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------------

const HOST_ID: u64 = 1;
const EPOCH: u64 = 7;

pub(super) fn document() -> Document {
    Document {
        project: "proj-a".into(),
        level: "level-main".into(),
    }
}

fn addr(last: u8, port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, last], port))
}

fn guid(n: u128) -> Guid {
    Guid::from_u128(0x5eed_0000_0000_0000_0000_0000_0000_0000 | n)
}

fn rid(n: u128) -> RequestId {
    RequestId::from_u128(n)
}

/// Every frame in a byte stream (panics on a codec error: the host must never emit a bad frame).
fn frames(bytes: &[u8]) -> Vec<Frame> {
    let mut reader = FrameReader::new();
    reader.push(bytes).unwrap();
    let mut out = vec![];
    while let Some(f) = reader.next_frame().unwrap() {
        out.push(f);
    }
    assert_eq!(reader.pending(), 0, "a whole number of frames");
    out
}

/// A small edit world for the protocol tests that do not need the ECS: entities hold a map of
/// `component.path` → value; every apply is one undo entry.
#[derive(Default)]
pub(super) struct MapWorld {
    document: Option<Document>,
    entities: BTreeMap<Guid, BTreeMap<String, Value>>,
    parents: BTreeMap<Guid, Guid>,
    undo: Vec<String>,
    applies: u64,
}

impl EditWorld for MapWorld {
    fn exists(&mut self, guid: Guid) -> bool {
        self.entities.contains_key(&guid)
    }

    fn apply(&mut self, command: &EditCommand, author: &Author) -> Result<(), Refusal> {
        for g in command.touched() {
            if !self.entities.contains_key(&g) {
                return Err(Refusal::new(TARGET_GONE, "gone"));
            }
        }
        match command {
            EditCommand::Subtrees { .. } => {
                return Err(Refusal::new(
                    SCHEMA_MISMATCH,
                    "This map has no serialized scene records.",
                ));
            }
            EditCommand::Spawn { guid, parent, .. } => {
                self.entities.insert(*guid, BTreeMap::new());
                if let Some(p) = parent {
                    self.parents.insert(*guid, *p);
                }
            }
            EditCommand::SetProperty {
                guid,
                component,
                path,
                value,
            } => {
                self.entities
                    .get_mut(guid)
                    .unwrap()
                    .insert(format!("{component}.{path}"), value.clone());
            }
            EditCommand::Delete { guids } => {
                for g in guids {
                    self.entities.remove(g);
                    self.parents.remove(g);
                }
            }
            EditCommand::Reparent { guid, parent } => match parent {
                Some(p) => {
                    self.parents.insert(*guid, *p);
                }
                None => {
                    self.parents.remove(guid);
                }
            },
            EditCommand::AddComponent {
                guid,
                component,
                value,
            } => {
                self.entities
                    .get_mut(guid)
                    .unwrap()
                    .insert(component.clone(), value.clone().unwrap_or(Value::Null));
            }
            EditCommand::RemoveComponent { guid, component } => {
                self.entities.get_mut(guid).unwrap().remove(component);
            }
        }
        self.applies += 1;
        self.undo.push(if author.remote {
            format!("edit — by {}", author.label)
        } else {
            "edit".into()
        });
        Ok(())
    }

    fn snapshot(&mut self) -> Result<Value, Refusal> {
        Ok(json!({ "entities": self.entities, "parents": self.parents }))
    }

    fn restore(&mut self, scene: &Value, document: &Document) -> Result<(), Refusal> {
        self.entities = serde_json::from_value(scene["entities"].clone())
            .map_err(|e| Refusal::new(SCHEMA_MISMATCH, e.to_string()))?;
        self.parents = serde_json::from_value(scene["parents"].clone())
            .map_err(|e| Refusal::new(SCHEMA_MISMATCH, e.to_string()))?;
        self.document = Some(document.clone());
        self.undo.clear();
        Ok(())
    }

    fn digest(&mut self) -> String {
        let text =
            serde_json::to_string(&json!({ "entities": self.entities, "parents": self.parents })).unwrap();
        blake3::hash(text.as_bytes()).to_hex().to_string()
    }
}

/// One participant in the loopback harness.
struct Peer<W> {
    channel: ChannelId,
    client: EditClient,
    world: W,
    /// When set, bytes from the host are dropped (a forced gap).
    deaf: bool,
}

/// The loopback harness: one host, N clients, bytes moved through the codec in odd-sized pieces.
struct Loop<W> {
    host: EditHost,
    host_world: W,
    admissions: AdmissionList,
    peers: Vec<Peer<W>>,
    step: u64,
}

/// Bytes move in pieces of this size, so frames are reassembled across reads.
const PIECE: usize = 1_013;

impl<W: EditWorld> Loop<W> {
    fn new(host_world: W) -> Self {
        Self {
            host: EditHost::new(EPOCH, HOST_ID, document()),
            host_world,
            admissions: AdmissionList::default(),
            peers: vec![],
            step: 0,
        }
    }

    /// Admits participant `id` in presence (accepted from 127.0.0.`id`) and connects its edit
    /// channel.
    fn join(&mut self, id: u64, world: W) -> usize {
        self.host.set_scope(id, vec![Capability::Edit]).unwrap();
        self.join_observer(id, world)
    }

    fn join_observer(&mut self, id: u64, world: W) -> usize {
        let nonce = Guid::from_u128(0xabc0_0000 + u128::from(id));
        let endpoint = addr(id as u8, 40_000);
        self.admissions.0.push((
            nonce,
            AdmissionRow {
                endpoint,
                state: AdmissionState::Accepted,
                participant: id,
            },
        ));
        let channel = self.host.open_channel(addr(id as u8, 50_000));
        self.peers.push(Peer {
            channel,
            client: EditClient::new(nonce, None),
            world,
            deaf: false,
        });
        self.peers.len() - 1
    }

    fn step(&mut self) {
        self.step += 1;
        for peer in &mut self.peers {
            let out = peer.client.take_output();
            for piece in out.chunks(PIECE) {
                self.host.receive(peer.channel, piece);
            }
        }
        self.host.pump(self.step, &self.admissions, &mut self.host_world);
        for peer in &mut self.peers {
            let bytes = self.host.take_output(peer.channel);
            if !peer.deaf {
                for piece in bytes.chunks(PIECE) {
                    peer.client.receive(piece);
                }
            }
            peer.client.pump(self.step, &mut peer.world);
        }
    }

    fn steps(&mut self, n: usize) {
        for _ in 0..n {
            self.step();
        }
    }

    fn host_edit(
        &mut self,
        id: u128,
        method: &str,
        params: Value,
        affected: Vec<Guid>,
    ) -> frame::ResultFrame {
        let request = self.host.local_request(rid(id), method, params, affected);
        self.host.submit_local(request, &mut self.host_world)
    }

    fn converged(&mut self) -> bool {
        let want = self.host_world.digest();
        self.peers
            .iter_mut()
            .all(|p| !p.client.syncing() && p.world.digest() == want)
    }
}

fn spawn_params(g: Guid, name: &str) -> Value {
    json!({ "guid": g, "name": name, "translation": [0.0, 0.0, 0.0] })
}

fn set_params(g: Guid, value: Value) -> Value {
    json!({ "guid": g, "component": "Transform", "path": "translation", "value": value })
}

// ---------------------------------------------------------------------------------------------
// 1. The hello admission binding (§ 4.2)
// ---------------------------------------------------------------------------------------------

/// A hello whose nonce is unknown, pending, rejected, expired or accepted from another endpoint is
/// refused `collab_unknown_participant` as a result frame with a null request id, the channel
/// closes, and no welcome is ever sent. The accepted nonce from its own endpoint is welcomed.
#[test]
fn hello_with_a_wrong_nonce_refuses_collab_unknown_participant() {
    let accepted = Guid::from_u128(0xa1);
    let pending = Guid::from_u128(0xa2);
    let rejected = Guid::from_u128(0xa3);
    let expired = Guid::from_u128(0xa4);
    let unknown = Guid::from_u128(0xa5);
    let row = |last: u8, state, participant| AdmissionRow {
        endpoint: addr(last, 40_000),
        state,
        participant,
    };
    let table = AdmissionList(vec![
        (accepted, row(2, AdmissionState::Accepted, 2)),
        (pending, row(3, AdmissionState::Pending, 3)),
        (rejected, row(4, AdmissionState::Rejected, 4)),
    ]);
    // `expired`: accepted once, then dropped from the presence table by the five-second rule.
    let cases = [
        ("unknown", unknown, addr(2, 50_001)),
        ("pending", pending, addr(3, 50_001)),
        ("rejected", rejected, addr(4, 50_001)),
        ("expired", expired, addr(5, 50_001)),
        ("wrong endpoint", accepted, addr(9, 50_001)),
    ];
    for (what, nonce, peer) in cases {
        let mut host = EditHost::new(EPOCH, HOST_ID, document());
        let mut world = MapWorld::default();
        let channel = host.open_channel(peer);
        let mut client = EditClient::new(nonce, None);
        host.receive(channel, &client.take_output());
        host.pump(1, &table, &mut world);
        let out = host.take_output(channel);
        let sent = frames(&out);
        assert!(
            !sent.iter().any(|f| matches!(f, Frame::Welcome { .. })),
            "{what}: no welcome on the failure path, got {sent:?}"
        );
        assert_eq!(sent.len(), 1, "{what}: exactly the refusal");
        let Frame::Result(result) = &sent[0] else {
            panic!("{what}: a result frame, got {:?}", sent[0]);
        };
        assert_eq!(
            result.request_id, None,
            "{what}: the refusal has a null request id"
        );
        assert_eq!(result.code.as_deref(), Some(UNKNOWN_PARTICIPANT), "{what}");
        assert_eq!(
            host.closed(channel),
            Some(UNKNOWN_PARTICIPANT),
            "{what}: channel closed"
        );
        assert_eq!(host.binding(channel), None, "{what}: nothing bound");
        // A request sent after the refusal is never processed.
        host.receive(channel, &frame::encode_frame(&Frame::Keepalive {}).unwrap());
        host.pump(2, &table, &mut world);
        assert!(
            host.take_output(channel).is_empty(),
            "{what}: a closed channel answers nothing"
        );
        client.receive(&out);
        client.pump(1, &mut world);
        assert_eq!(
            client.closed(),
            Some(UNKNOWN_PARTICIPANT),
            "{what}: the client closes"
        );
        assert_eq!(client.participant(), None, "{what}: the client was never bound");
    }

    // The control: the accepted nonce from its accepted host (another port: presence is UDP).
    let mut host = EditHost::new(EPOCH, HOST_ID, document());
    let mut world = MapWorld::default();
    let channel = host.open_channel(addr(2, 50_001));
    let mut client = EditClient::new(accepted, None);
    host.receive(channel, &client.take_output());
    host.pump(1, &table, &mut world);
    let sent = frames(&host.take_output(channel));
    assert!(
        matches!(
            sent.first(),
            Some(Frame::Welcome {
                participant: 2,
                epoch: EPOCH,
                ..
            })
        ),
        "the accepted binding is welcomed as participant 2: {sent:?}"
    );
    assert_eq!(host.binding(channel), Some(2));
    assert_eq!(host.closed(channel), None);
}

/// Anything but a hello first is refused the same way (no second door around the table).
#[test]
fn a_frame_before_hello_is_refused_with_no_welcome() {
    let mut host = EditHost::new(EPOCH, HOST_ID, document());
    let mut world = MapWorld::default();
    let channel = host.open_channel(addr(2, 50_000));
    let request = host.local_request(rid(1), "editor.spawn", spawn_params(guid(1), "x"), vec![]);
    host.receive(channel, &frame::encode_frame(&Frame::Request(request)).unwrap());
    host.pump(1, &AdmissionList::default(), &mut world);
    let sent = frames(&host.take_output(channel));
    assert!(
        matches!(&sent[..], [Frame::Result(r)] if r.request_id.is_none() && r.code.as_deref() == Some(UNKNOWN_PARTICIPANT))
    );
    assert_eq!(host.closed(channel), Some(UNKNOWN_PARTICIPANT));
    assert_eq!(world.applies, 0, "nothing applied");
}

/// One open channel per binding: a second hello with the same accepted nonce is refused.
#[test]
fn a_second_channel_for_one_binding_is_refused() {
    let mut lp = Loop::new(MapWorld::default());
    lp.join(2, MapWorld::default());
    lp.steps(2);
    assert_eq!(lp.host.edit_channels().into_iter().collect::<Vec<_>>(), vec![2]);
    let nonce = lp.peers[0].client.nonce();
    let second = lp.host.open_channel(addr(2, 50_009));
    let mut client = EditClient::new(nonce, None);
    lp.host.receive(second, &client.take_output());
    lp.host.pump(lp.step + 1, &lp.admissions, &mut lp.host_world);
    let sent = frames(&lp.host.take_output(second));
    assert!(matches!(&sent[..], [Frame::Result(r)] if r.code.as_deref() == Some(UNKNOWN_PARTICIPANT)));
    assert_eq!(lp.host.closed(second), Some(UNKNOWN_PARTICIPANT));
}

// ---------------------------------------------------------------------------------------------
// 2. Requests carry exactly the bound id (§ 6.3 step 1)
// ---------------------------------------------------------------------------------------------

/// A request naming another participant is refused `collab_participant_mismatch` before dedup: the
/// refused id is not recorded (the same id from the bound participant then commits), and a
/// committed id resent under another participant gets the refusal, not the recorded result.
#[test]
fn request_participant_must_match_the_binding() {
    let mut lp = Loop::new(MapWorld::default());
    let a = lp.join(2, MapWorld::default());
    lp.steps(3);
    assert_eq!(lp.peers[a].client.participant(), Some(2));
    assert!(!lp.peers[a].client.syncing());

    let mut forged =
        lp.peers[a]
            .client
            .request(rid(77), "editor.spawn", spawn_params(guid(1), "forged"), vec![]);
    forged.participant = 3;
    lp.peers[a].client.submit_request(forged.clone());
    lp.steps(2);
    let result = lp.peers[a].client.result(&rid(77)).expect("answered").clone();
    assert_eq!(result.code.as_deref(), Some(PARTICIPANT_MISMATCH));
    assert_eq!(lp.host_world.applies, 0, "nothing applied");
    assert_eq!(lp.host.counters.duplicates, 0);

    // The same request id from the bound participant is new to the cache: it commits.
    lp.peers[a]
        .client
        .submit_with_id(rid(77), "editor.spawn", spawn_params(guid(1), "honest"), vec![]);
    lp.steps(2);
    let result = lp.peers[a].client.result(&rid(77)).expect("answered").clone();
    assert_eq!(result.code, None, "{result:?}");
    assert_eq!(lp.host.sequence(), 1);

    // A committed id under another participant still meets the binding check first.
    lp.peers[a].client.submit_request(forged);
    lp.steps(2);
    let result = lp.peers[a].client.result(&rid(77)).expect("answered").clone();
    assert_eq!(result.code.as_deref(), Some(PARTICIPANT_MISMATCH));
    assert_eq!(lp.host.counters.duplicates, 0, "never reached dedup");
    assert_eq!(lp.host_world.applies, 1);
}

// ---------------------------------------------------------------------------------------------
// 3. Convergence over the real editor world
// ---------------------------------------------------------------------------------------------

fn editor_world() -> regia_app::App {
    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    app
}

/// Two participants and the host make a scripted, interleaved set of edits through the editor's
/// own commands; after every step that settles, every world's digest equals the host's. Remote
/// entries on a participant's undo stack carry their author.
#[test]
fn two_loopback_peers_converge() {
    let mut apps: Vec<regia_app::App> = (0..3).map(|_| editor_world()).collect();
    let mut worlds = apps.iter_mut();
    let host_world = EcsEditWorld(worlds.next().unwrap().world_mut());
    let mut lp = Loop::new(host_world);
    let a = lp.join(2, EcsEditWorld(worlds.next().unwrap().world_mut()));
    let b = lp.join(3, EcsEditWorld(worlds.next().unwrap().world_mut()));
    lp.peers[a].client.set_name(3, "Bo");
    lp.steps(3);
    assert!(lp.converged(), "joined worlds start from the host's");

    let (cube, lamp, crate_) = (guid(10), guid(11), guid(12));
    // The script: (who, method, params, affected). `0` is the host.
    let script: Vec<(usize, &str, Value, Vec<Guid>)> = vec![
        (0, "editor.spawn", spawn_params(cube, "Cube"), vec![]),
        (1, "editor.spawn", spawn_params(lamp, "Lamp"), vec![]),
        (
            2,
            "editor.set_property",
            set_params(cube, json!([1.0, 2.0, 3.0])),
            vec![cube],
        ),
        (1, "editor.spawn", spawn_params(crate_, "Crate"), vec![]),
        (
            0,
            "editor.set_property",
            set_params(lamp, json!([0.0, 5.0, 0.0])),
            vec![lamp],
        ),
        (
            2,
            "editor.reparent",
            json!({ "guid": crate_, "parent": cube }),
            vec![crate_, cube],
        ),
        (
            1,
            "editor.set_property",
            set_params(cube, json!([4.0, 2.0, 3.0])),
            vec![cube],
        ),
        (2, "editor.delete", json!({ "guids": [lamp] }), vec![lamp]),
    ];
    let mut digests = vec![];
    for (n, (who, method, params, affected)) in script.into_iter().enumerate() {
        // Release the prior authors' leases before a different author edits the same entities.
        for holder in [HOST_ID, 2, 3] {
            if holder != (who as u64 + 1) {
                lp.host.holds.release_all(holder);
            }
        }
        let id = rid(1_000 + n as u128);
        if who == 0 {
            let result = lp.host_edit(1_000 + n as u128, method, params, affected);
            assert_eq!(result.code, None, "host edit {n}: {result:?}");
        } else {
            let peer = &mut lp.peers[who - 1];
            peer.client.submit_with_id(id.clone(), method, params, affected);
        }
        lp.steps(3);
        if who != 0 {
            let result = lp.peers[who - 1].client.result(&id).expect("answered").clone();
            assert_eq!(result.code, None, "edit {n} ({method}): {result:?}");
        }
        assert!(lp.converged(), "after edit {n} ({method}) the digests differ");
        digests.push(lp.host_world.digest());
    }
    assert_eq!(lp.host.sequence(), 8);
    for peer in &lp.peers {
        assert_eq!(peer.client.sequence(), 8);
        assert_eq!(peer.client.revisions(), lp.host.revisions());
    }
    digests.dedup();
    assert_eq!(digests.len(), 8, "every edit changed the world");

    // Remote entries are labeled with their author on a participant's undo stack.
    let labels = lp.peers[a]
        .world
        .0
        .get_resource::<crate::command::UndoStack>()
        .expect("undo stack")
        .undo_descriptions();
    assert!(
        labels.iter().any(|l| l.contains("— by Bo (participant 3)")),
        "{labels:?}"
    );
    assert!(
        labels.iter().any(|l| l.contains("— by participant 1")),
        "{labels:?}"
    );
    assert!(
        labels.iter().any(|l| !l.contains("— by")),
        "the participant's own commits are not remote: {labels:?}"
    );
    let _ = b;
}

// ---------------------------------------------------------------------------------------------
// 4. The frame codec
// ---------------------------------------------------------------------------------------------

/// Version-1 bytes are pinned: a change to the wire form fails here and needs a version bump.
#[test]
fn version_1_frame_bytes_are_pinned() {
    let keepalive = frame::encode_frame(&Frame::Keepalive {}).unwrap();
    assert_eq!(keepalive, b"\0\0\0\x1a{\"kind\":\"keepalive\",\"v\":1}".to_vec());
    let hello = frame::encode_body(&Frame::Hello {
        epoch: 7,
        after: 41,
        capabilities: vec![Capability::Observe, Capability::Edit],
        nonce: Guid::from_u128(0xab),
    })
    .unwrap();
    assert_eq!(
        String::from_utf8(hello).unwrap(),
        r#"{"after":41,"capabilities":["observe","edit"],"epoch":7,"kind":"hello","nonce":"00000000-0000-0000-0000-0000000000ab","v":1}"#
    );
    let request = Frame::Request(frame::RequestFrame {
        epoch: 7,
        request_id: rid(0xb3c1),
        participant: 3,
        document: document(),
        base: frame::Base {
            level: 41,
            entities: BTreeMap::from([(Guid::from_u128(1), 12)]),
        },
        affected: vec![Guid::from_u128(1)],
        method: "editor.reparent".into(),
        params: json!({}),
    });
    let body = String::from_utf8(frame::encode_body(&request).unwrap()).unwrap();
    assert_eq!(
        body,
        r#"{"affected":["00000000-0000-0000-0000-000000000001"],"base":{"entities":{"00000000-0000-0000-0000-000000000001":12},"level":41},"document":{"level":"level-main","project":"proj-a"},"epoch":7,"kind":"request","method":"editor.reparent","params":{},"participant":3,"request_id":"0000000000000000000000000000b3c1","v":1}"#
    );
    assert_eq!(frame::decode_body(body.as_bytes()).unwrap(), request);
}

/// Every frame kind round-trips through the codec.
#[test]
fn every_frame_kind_round_trips() {
    let commit = frame::CommitFrame {
        epoch: 7,
        seq: 412,
        author: 3,
        request_id: rid(1),
        document: frame::CommitDocument { level: "l".into() },
        command: EditCommand::Reparent {
            guid: guid(1),
            parent: None,
        },
        affected: vec![guid(1)],
        revisions: BTreeMap::from([(guid(1), 13)]),
        level_revision: 42,
        undo_of: None,
    };
    let all = vec![
        Frame::Hello {
            epoch: 0,
            after: 0,
            capabilities: vec![Capability::Observe],
            nonce: guid(9),
        },
        Frame::Welcome {
            epoch: 7,
            participant: 2,
            seq: 3,
            scope: vec![Capability::Observe, Capability::Edit],
            lease_digest: "00".into(),
            document: document(),
        },
        Frame::Result(frame::ResultFrame {
            request_id: None,
            code: Some(UNKNOWN_PARTICIPANT.into()),
            seq: None,
            message: "m".into(),
            data: Value::Null,
        }),
        Frame::Request(frame::RequestFrame {
            epoch: 7,
            request_id: rid(2),
            participant: 2,
            document: document(),
            base: frame::Base::default(),
            affected: vec![guid(1)],
            method: "editor.delete".into(),
            params: json!({ "guids": [guid(1)] }),
        }),
        Frame::Commit(commit.clone()),
        Frame::Lease {
            action: frame::LeaseAction::Grant,
            holder: 2,
            entity: Some(guid(1)),
            path: None,
            ttl_steps: Some(300),
            gesture: false,
        },
        Frame::Scope {
            participant: 2,
            capabilities: vec![Capability::AssetsRead],
        },
        Frame::ResyncRequest { after: 9 },
        Frame::ResyncReplay {
            epoch: 7,
            commits: vec![commit],
            last: true,
        },
        Frame::Snapshot {
            epoch: 7,
            seq: 1,
            part: 0,
            parts: 1,
            data: "{}".into(),
        },
        Frame::AssetManifest {
            counter: 1,
            rows: vec![frame::ManifestRow {
                path: "a.png".into(),
                hash: "00".into(),
                size: 1,
                meta_hash: None,
            }],
        },
        Frame::AssetChunk {
            path: "a.png".into(),
            offset: 0,
            total: 1,
            hash: "00".into(),
            bytes_b64: "AA==".into(),
        },
        Frame::AssetAck {
            path: "a.png".into(),
            offset: 0,
            manifest_counter: 1,
        },
        Frame::Keepalive {},
    ];
    let mut kinds = vec![];
    for f in all {
        let bytes = frame::encode_frame(&f).unwrap();
        assert_eq!(frames(&bytes), vec![f.clone()], "{}", f.kind());
        kinds.push(f.kind());
    }
    kinds.dedup();
    assert_eq!(kinds.len(), 14, "the § 4.2 table has fourteen kinds");
}

/// Unknown fields are refused at every level of a frame (the envelope, a nested struct, a
/// command), as are an unknown kind, a missing or wrong `v`, and a malformed request id. On a
/// channel the refusal closes it.
#[test]
fn unknown_frame_field_is_refused() {
    let good = r#"{"kind":"keepalive","v":1}"#;
    assert!(frame::decode_body(good.as_bytes()).is_ok());
    let bad = [
        r#"{"kind":"keepalive","v":1,"extra":0}"#,
        r#"{"kind":"resync_request","after":1,"v":1,"x":null}"#,
        r#"{"kind":"commit","v":1,"epoch":1,"seq":1,"author":1,"request_id":"00000000000000000000000000000001","document":{"level":"l","extra":1},"command":{"type":"delete","guids":[]},"affected":[],"revisions":{},"level_revision":0,"undo_of":null}"#,
        r#"{"kind":"commit","v":1,"epoch":1,"seq":1,"author":1,"request_id":"00000000000000000000000000000001","document":{"level":"l"},"command":{"type":"delete","guids":[],"extra":1},"affected":[],"revisions":{},"level_revision":0,"undo_of":null}"#,
        r#"{"kind":"teleport","v":1}"#,
        r#"{"kind":"keepalive"}"#,
        r#"{"kind":"keepalive","v":2}"#,
        r#"{"kind":"resync_request","after":1,"v":1,"kind2":"x"}"#,
        r#"{"kind":"hello","v":1,"epoch":0,"after":0,"capabilities":["root"],"nonce":"00000000-0000-0000-0000-0000000000ab"}"#,
        r#"{"kind":"commit","v":1,"epoch":1,"seq":1,"author":1,"request_id":"ABC","document":{"level":"l"},"command":{"type":"delete","guids":[]},"affected":[],"revisions":{},"level_revision":0,"undo_of":null}"#,
        r#"[1,2]"#,
    ];
    for text in bad {
        let error = frame::decode_body(text.as_bytes()).expect_err(text);
        assert_eq!(error.code, SCHEMA_MISMATCH, "{text}");
    }

    // On a bound channel: the host closes it and applies nothing more.
    let mut lp = Loop::new(MapWorld::default());
    lp.join(2, MapWorld::default());
    lp.steps(2);
    let channel = lp.peers[0].channel;
    let body = br#"{"kind":"keepalive","v":1,"extra":0}"#;
    let mut wire = (body.len() as u32).to_be_bytes().to_vec();
    wire.extend_from_slice(body);
    lp.host.receive(channel, &wire);
    lp.host.pump(lp.step + 1, &lp.admissions, &mut lp.host_world);
    assert_eq!(lp.host.closed(channel), Some(SCHEMA_MISMATCH));
    assert!(
        lp.host.edit_channels().is_empty(),
        "the participant collapses to observer"
    );
    assert_eq!(lp.host.scope(2), vec![Capability::Observe]);
}

/// A length prefix over the budget closes the channel `collab_frame_too_large` before any body
/// byte is buffered; the largest legal prefix is accepted; a stream that ends inside a frame is
/// the same refusal; the encoder never produces an oversized frame.
#[test]
fn frame_over_max_is_refused() {
    let mut reader = FrameReader::new();
    reader.push(&(MAX_BODY as u32).to_be_bytes()).unwrap();
    assert_eq!(
        reader.next_frame().unwrap(),
        None,
        "the largest body length waits for its bytes"
    );
    let mut reader = FrameReader::new();
    let error = reader.push(&((MAX_BODY + 1) as u32).to_be_bytes()).unwrap_err();
    assert_eq!(error.code, FRAME_TOO_LARGE);
    let mut reader = FrameReader::new();
    assert_eq!(
        reader.push(&u32::MAX.to_be_bytes()).unwrap_err().code,
        FRAME_TOO_LARGE
    );

    // Partial length and partial body at end of stream.
    let mut reader = FrameReader::new();
    reader.push(&[0, 0]).unwrap();
    assert_eq!(reader.finish().unwrap_err().code, FRAME_TOO_LARGE);
    let whole = frame::encode_frame(&Frame::Keepalive {}).unwrap();
    let mut reader = FrameReader::new();
    reader.push(&whole[..whole.len() - 1]).unwrap();
    assert_eq!(reader.next_frame().unwrap(), None);
    assert_eq!(reader.finish().unwrap_err().code, FRAME_TOO_LARGE);

    // The encoder refuses a body over the plaintext budget.
    let huge = Frame::Snapshot {
        epoch: 1,
        seq: 1,
        part: 0,
        parts: 1,
        data: "x".repeat(MAX_PLAINTEXT),
    };
    assert_eq!(frame::encode_frame(&huge).unwrap_err().code, FRAME_TOO_LARGE);

    // On the host: the channel closes and nothing after the prefix is read.
    let mut lp = Loop::new(MapWorld::default());
    lp.join(2, MapWorld::default());
    lp.steps(2);
    let channel = lp.peers[0].channel;
    lp.host.receive(channel, &((MAX_BODY + 1) as u32).to_be_bytes());
    assert_eq!(lp.host.closed(channel), Some(FRAME_TOO_LARGE));
    lp.host
        .receive(channel, &frame::encode_frame(&Frame::Keepalive {}).unwrap());
    lp.host.pump(lp.step + 1, &lp.admissions, &mut lp.host_world);
    assert!(lp.host.take_output(channel).is_empty());
}

/// § 4.1's budget: a 512 KiB asset chunk, base64-wrapped (699,052 characters), fits one frame
/// with about 341 KiB of the cap left for the envelope, record overhead included.
#[test]
fn a_full_asset_chunk_fits_the_frame_budget() {
    let b64 = ASSET_CHUNK_PAYLOAD.div_ceil(3) * 4;
    assert_eq!(b64, 699_052);
    let chunk = Frame::AssetChunk {
        path: "textures/rock_albedo.png".into(),
        offset: 0,
        total: 4 * ASSET_CHUNK_PAYLOAD as u64,
        hash: "0".repeat(64),
        bytes_b64: "A".repeat(b64),
    };
    let wire = frame::encode_frame(&chunk).unwrap();
    assert!(wire.len() + frame::RECORD_OVERHEAD <= MAX_FRAME);
    let headroom = MAX_FRAME - frame::LENGTH_PREFIX - frame::RECORD_OVERHEAD - b64;
    assert_eq!(headroom, 349_496, "≈ 341 KiB for the envelope");
    assert_eq!(frames(&wire), vec![chunk]);
}

/// No panic and no unbounded allocation on truncated or mutated input (the § 13 fuzz target's
/// properties, on a fixed corpus).
#[test]
fn truncated_and_mutated_frames_never_panic() {
    let commit = frame::encode_body(&Frame::Commit(frame::CommitFrame {
        epoch: 7,
        seq: 1,
        author: 2,
        request_id: rid(5),
        document: frame::CommitDocument { level: "l".into() },
        command: EditCommand::SetProperty {
            guid: guid(1),
            component: "Transform".into(),
            path: "translation".into(),
            value: json!([1.0, 2.0, 3.0]),
        },
        affected: vec![guid(1)],
        revisions: BTreeMap::from([(guid(1), 1)]),
        level_revision: 0,
        undo_of: None,
    }))
    .unwrap();
    for cut in 0..commit.len() {
        assert!(frame::decode_body(&commit[..cut]).is_err());
    }
    let mut state: u32 = 0x1234_5678;
    for _ in 0..4_000 {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let mut bytes = commit.clone();
        let at = state as usize % bytes.len();
        bytes[at] = (state >> 8) as u8;
        let _ = frame::decode_body(&bytes);
        let mut reader = FrameReader::new();
        let mut wire = ((state >> 4) % 4_000).to_be_bytes().to_vec();
        wire.extend_from_slice(&bytes);
        if reader.push(&wire).is_ok() {
            let _ = reader.next_frame();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Pipeline rules (§ 6.2, § 6.3)
// ---------------------------------------------------------------------------------------------

fn joined() -> Loop<MapWorld> {
    let mut lp = Loop::new(MapWorld::default());
    lp.join(2, MapWorld::default());
    lp.steps(3);
    lp
}

fn result(lp: &Loop<MapWorld>, id: u128) -> frame::ResultFrame {
    lp.peers[0].client.result(&rid(id)).expect("answered").clone()
}

/// A duplicate `(participant, request_id)` applies once and returns the recorded result twice.
#[test]
fn a_duplicate_request_applies_once() {
    let mut lp = joined();
    let request = lp.peers[0]
        .client
        .request(rid(1), "editor.spawn", spawn_params(guid(1), "a"), vec![]);
    lp.peers[0].client.submit_request(request.clone());
    lp.steps(2);
    let first = result(&lp, 1);
    lp.peers[0].client.submit_request(request);
    lp.steps(2);
    let second = result(&lp, 1);
    assert_eq!(first, second, "the recorded result, twice");
    assert_eq!(first.code, None);
    assert_eq!(lp.host_world.applies, 1, "applied once");
    assert_eq!(lp.host.sequence(), 1);
    assert_eq!(lp.host.counters.duplicates, 1);
    assert!(lp.converged());
}

/// 257 affected GUIDs is `collab_too_many_targets`; another level is `collab_cross_document`; a
/// stale epoch is `collab_stale_epoch`; a missing target is `collab_target_gone`; a stale base is
/// `collab_stale_revision` with the current revisions; an `affected` that omits a touched entity
/// is a schema refusal. Nothing applies on any of them.
#[test]
fn refusals_apply_nothing_and_carry_recovery_data() {
    let mut lp = joined();
    let cube = guid(1);
    lp.peers[0]
        .client
        .submit_with_id(rid(1), "editor.spawn", spawn_params(cube, "cube"), vec![]);
    lp.steps(2);
    assert_eq!(result(&lp, 1).code, None);
    let applies = lp.host_world.applies;

    let many: Vec<Guid> = (0..257).map(|n| guid(1_000 + n)).collect();
    lp.peers[0].client.submit_with_id(
        rid(2),
        "editor.set_property",
        set_params(cube, json!([0, 0, 0])),
        many,
    );
    let mut other = lp.peers[0].client.request(
        rid(3),
        "editor.set_property",
        set_params(cube, json!([0, 0, 0])),
        vec![cube],
    );
    other.document.level = "level-other".into();
    lp.peers[0].client.submit_request(other);
    let mut stale_epoch = lp.peers[0].client.request(
        rid(4),
        "editor.set_property",
        set_params(cube, json!([0, 0, 0])),
        vec![cube],
    );
    stale_epoch.epoch = EPOCH - 1;
    lp.peers[0].client.submit_request(stale_epoch);
    lp.peers[0].client.submit_with_id(
        rid(5),
        "editor.set_property",
        set_params(guid(99), json!([0, 0, 0])),
        vec![guid(99)],
    );
    let mut stale = lp.peers[0].client.request(
        rid(6),
        "editor.set_property",
        set_params(cube, json!([0, 0, 0])),
        vec![cube],
    );
    stale.base.entities.insert(cube, 0);
    lp.peers[0].client.submit_request(stale);
    lp.peers[0].client.submit_with_id(
        rid(7),
        "editor.set_property",
        set_params(cube, json!([0, 0, 0])),
        vec![],
    );
    lp.peers[0]
        .client
        .submit_with_id(rid(8), "editor.duplicate", json!({ "guids": [cube] }), vec![cube]);
    lp.steps(2);

    assert_eq!(result(&lp, 2).code.as_deref(), Some(TOO_MANY_TARGETS));
    assert_eq!(result(&lp, 3).code.as_deref(), Some(CROSS_DOCUMENT));
    let epoch = result(&lp, 4);
    assert_eq!(epoch.code.as_deref(), Some(STALE_EPOCH));
    assert_eq!(epoch.data["epoch"], json!(EPOCH));
    assert_eq!(result(&lp, 5).code.as_deref(), Some(TARGET_GONE));
    let stale = result(&lp, 6);
    assert_eq!(stale.code.as_deref(), Some(STALE_REVISION));
    assert_eq!(
        stale.data["entities"][cube.to_string()],
        json!(1),
        "the current revision"
    );
    assert_eq!(result(&lp, 7).code.as_deref(), Some(SCHEMA_MISMATCH));
    assert_eq!(result(&lp, 8).code.as_deref(), Some(SCHEMA_MISMATCH));
    assert_eq!(lp.host_world.applies, applies, "no refusal applied anything");
    assert_eq!(lp.host.sequence(), 1);
    assert!(lp.converged());
}

/// § 6.2's 4,096-entry request-id cache: the 4,097th unique request evicts the oldest entry, and a
/// retry of that oldest request is re-evaluated under the revision rules (refused stale) instead
/// of answered from the cache; a retry of a request still cached is answered from it.
#[test]
fn the_request_id_cache_is_bounded_and_evicted_retries_meet_the_revision_rules() {
    let mut lp = joined();
    let cube = guid(1);
    lp.peers[0]
        .client
        .submit_with_id(rid(0), "editor.spawn", spawn_params(cube, "cube"), vec![]);
    lp.steps(2);
    let mut first = None;
    let mut last = None;
    for n in 1..=DEDUP_ENTRIES as u128 {
        let mut request = lp.peers[0].client.request(
            rid(n),
            "editor.set_property",
            set_params(cube, json!([n as f64, 0, 0])),
            vec![cube],
        );
        // Edit n lands on revision n (the spawn made it 1), whatever has arrived here yet.
        request.base.entities.insert(cube, n as u64);
        if n == 1 {
            first = Some(request.clone());
        }
        last = Some(request.clone());
        lp.peers[0].client.submit_request(request);
        lp.step();
    }
    lp.steps(2);
    let applies = lp.host_world.applies;
    // 4,097 unique ids so far (the spawn plus 4,096 edits): the spawn's id was evicted, every
    // edit's is cached. A retry of the newest is a cache hit.
    lp.peers[0].client.submit_request(last.unwrap());
    lp.steps(2);
    assert_eq!(lp.host.counters.duplicates, 1);
    // A retry of the first edit is also cached...
    lp.peers[0].client.submit_request(first.clone().unwrap());
    lp.steps(2);
    assert_eq!(lp.host.counters.duplicates, 2);
    // ...until one more unique request evicts the least recently used: the spawn's slot is gone,
    // so the next-oldest unused id is edit 2.
    let mut fresh = lp.peers[0].client.request(
        rid(90_000),
        "editor.set_property",
        set_params(cube, json!([9, 9, 9])),
        vec![cube],
    );
    fresh.base.entities.insert(cube, DEDUP_ENTRIES as u64 + 1);
    lp.peers[0].client.submit_request(fresh);
    lp.steps(2);
    let mut second = lp.peers[0].client.request(
        rid(2),
        "editor.set_property",
        set_params(cube, json!([2, 0, 0])),
        vec![cube],
    );
    second.base.entities.insert(cube, 2);
    lp.peers[0].client.submit_request(second);
    lp.steps(2);
    let retry = result(&lp, 2);
    assert_eq!(
        retry.code.as_deref(),
        Some(STALE_REVISION),
        "evicted: re-evaluated, not replayed"
    );
    assert_eq!(lp.host.counters.duplicates, 2);
    assert_eq!(
        lp.host_world.applies,
        applies + 1,
        "only the new unique request applied"
    );
}

// ---------------------------------------------------------------------------------------------
// Gaps and resync (§ 6.6)
// ---------------------------------------------------------------------------------------------

/// A forced gap pauses application (syncing) and replays from the buffer; local edits made while
/// syncing wait and go out after.
#[test]
fn a_forced_gap_replays_from_the_buffer() {
    let mut lp = joined();
    let cube = guid(1);
    lp.host_edit(1, "editor.spawn", spawn_params(cube, "cube"), vec![]);
    lp.host.holds.release_all(HOST_ID);
    lp.steps(2);
    assert!(lp.converged());
    lp.peers[0].deaf = true;
    for n in 0..5 {
        lp.host_edit(
            10 + n,
            "editor.set_property",
            set_params(cube, json!([n, 0, 0])),
            vec![cube],
        );
        lp.step();
    }
    lp.peers[0].deaf = false;
    assert_eq!(
        lp.peers[0].client.sequence(),
        1,
        "the dropped commits never arrived"
    );
    lp.host_edit(
        20,
        "editor.set_property",
        set_params(cube, json!([7, 7, 7])),
        vec![cube],
    );
    lp.step();
    assert!(lp.peers[0].client.syncing(), "a gap pauses application");
    assert_eq!(lp.peers[0].client.sequence(), 1);
    // An edit made while syncing waits.
    let queued = lp.peers[0].client.request(
        rid(30),
        "editor.set_property",
        set_params(cube, json!([8, 8, 8])),
        vec![cube],
    );
    lp.peers[0].client.submit_request(queued);
    lp.steps(4);
    assert_eq!(lp.host.counters.replays, 1);
    assert_eq!(lp.host.counters.snapshots, 1, "only the join's snapshot");
    assert!(!lp.peers[0].client.syncing());
    assert!(lp.converged());
    // The queued edit was built on stale revisions: refused with the current ones.
    assert_eq!(result(&lp, 30).code.as_deref(), Some(STALE_REVISION));
}

/// A gap older than the replay buffer (more than 4,096 commits missed) rebuilds from a snapshot and
/// clears the participant's undo stack; the 4,096th-from-head commit is still replayable.
#[test]
fn a_gap_older_than_the_buffer_rebuilds_from_a_snapshot_and_clears_undo() {
    for (missed, snapshot) in [(REPLAY_COMMITS - 1, false), (REPLAY_COMMITS + 1, true)] {
        let mut lp = joined();
        let cube = guid(1);
        lp.host_edit(1, "editor.spawn", spawn_params(cube, "cube"), vec![]);
        lp.steps(2);
        assert!(!lp.peers[0].world.undo.is_empty());
        lp.peers[0].deaf = true;
        for n in 0..missed as u128 {
            let r = lp.host_edit(
                100 + n,
                "editor.set_property",
                set_params(cube, json!([n as f64, 0, 0])),
                vec![cube],
            );
            assert_eq!(r.code, None);
        }
        lp.step();
        lp.peers[0].deaf = false;
        lp.host_edit(
            99,
            "editor.set_property",
            set_params(cube, json!([1, 1, 1])),
            vec![cube],
        );
        lp.steps(4);
        assert!(lp.converged(), "missed {missed}");
        assert_eq!(
            lp.host.counters.snapshots,
            if snapshot { 2 } else { 1 },
            "missed {missed}"
        );
        assert_eq!(lp.host.counters.replays, u64::from(!snapshot), "missed {missed}");
        if snapshot {
            assert!(lp.peers[0].world.undo.is_empty(), "a snapshot clears undo");
        } else {
            assert!(lp.peers[0].world.undo.len() > missed, "replay keeps the stack");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Channel rules (§ 3, § 4.3)
// ---------------------------------------------------------------------------------------------

/// Keepalives go out after 5 s of nothing sent; 15 s of silence closes a channel and the
/// participant collapses to observer. Pump steps only.
#[test]
fn keepalive_and_silence_are_pump_stepped() {
    let mut lp = joined();
    lp.steps(SILENCE_STEPS as usize * 2);
    assert_eq!(
        lp.host.edit_channels().len(),
        1,
        "keepalives keep both sides alive"
    );
    assert!(lp.peers[0].client.closed().is_none());
    // The participant's process stops pumping: the host hears nothing for 15 s.
    let channel = lp.peers[0].channel;
    let start = lp.step;
    for s in 1..=SILENCE_STEPS {
        lp.host.pump(start + s, &lp.admissions, &mut lp.host_world);
        let _ = lp.host.take_output(channel);
    }
    assert_eq!(lp.host.closed(channel), Some(TIMEOUT));
    assert!(lp.host.edit_channels().is_empty());
    assert_eq!(lp.host.scope(2), vec![Capability::Observe], "observer collapse");
}

/// A participant that stops reading is closed `collab_slow_consumer` once its 8 MiB send buffer
/// fills, never by silently dropping frames.
#[test]
fn a_full_send_buffer_closes_slow_consumer() {
    let mut lp = joined();
    let cube = guid(1);
    lp.host_edit(1, "editor.spawn", spawn_params(cube, "cube"), vec![]);
    lp.host.holds.release_all(HOST_ID);
    lp.steps(2);
    let channel = lp.peers[0].channel;
    let big = "x".repeat(400_000);
    for n in 0..30 {
        lp.host_edit(
            10 + n,
            "editor.set_property",
            set_params(cube, json!(big)),
            vec![cube],
        );
        if lp.host.closed(channel).is_some() {
            break;
        }
    }
    assert_eq!(lp.host.closed(channel), Some(SLOW_CONSUMER));
    assert!(lp.host.take_output(channel).len() <= SEND_BUFFER);
}

/// Host loss ends the session everywhere; committed work stays in every world.
#[test]
fn host_end_closes_channels_and_keeps_converged_worlds() {
    let mut lp = joined();
    lp.host_edit(1, "editor.spawn", spawn_params(guid(1), "cube"), vec![]);
    lp.steps(2);
    let digest = lp.host_world.digest();
    lp.host.end();
    lp.step();
    assert_eq!(lp.host.closed(lp.peers[0].channel), Some(HOST_LEFT));
    assert_eq!(lp.peers[0].world.digest(), digest);
    assert!(lp.host.ended());
}

/// Admission rows: the edit-channel endpoint check compares hosts, not ports (presence is UDP).
#[test]
fn same_endpoint_compares_hosts() {
    assert!(same_endpoint(addr(2, 1), addr(2, 2)));
    assert!(!same_endpoint(addr(2, 1), addr(3, 1)));
    let mapped: SocketAddr = "[::ffff:127.0.0.2]:9".parse().unwrap();
    assert!(same_endpoint(mapped, addr(2, 1)));
}

// ---------------------------------------------------------------------------------------------
// Agent surface and gestures
// ---------------------------------------------------------------------------------------------

/// `editor.collab_participants` gains `edit_channel`, `epoch`, `sequence`, `syncing` and
/// `observers` (§ 3, § 12): null/zero without an edit channel, the core's values with one.
#[test]
fn collab_participants_reports_the_edit_channel() {
    let mut world = regia_ecs::prelude::World::new();
    let off = super::super::agent::status(&world);
    assert_eq!(off["edit_channel"], Value::Null);
    assert_eq!(off["epoch"], Value::Null);
    assert_eq!(off["sequence"], json!(0));
    assert_eq!(off["syncing"], json!(false));
    assert_eq!(off["state"], json!("off"), "the presence fields stay");

    let mut lp = joined();
    lp.host_edit(1, "editor.spawn", spawn_params(guid(1), "cube"), vec![]);
    lp.steps(2);
    let Loop { host, mut peers, .. } = lp;
    let address = addr(1, 48_101);
    let session = CoeditSession::Host { host, address };
    let status = session.status(&[2, 3]);
    assert_eq!(status["edit_channel"], json!("127.0.0.1:48101"));
    assert_eq!(status["epoch"], json!(EPOCH));
    assert_eq!(status["sequence"], json!(1));
    assert_eq!(
        status["observers"],
        json!([3]),
        "3 is accepted without an edit channel"
    );
    world.insert_resource(session);
    let on = super::super::agent::status(&world);
    assert_eq!(on["sequence"], json!(1));
    assert_eq!(on["edit_channel"], json!("127.0.0.1:48101"));

    let peer = peers.remove(0);
    let client = CoeditSession::Client {
        client: peer.client,
        address,
    };
    let status = client.status(&[]);
    assert_eq!(status["epoch"], json!(EPOCH));
    assert_eq!(status["sequence"], json!(1));
    assert_eq!(status["syncing"], json!(false));
}

/// A drag of 120 intermediate values replicates once, at gesture end, with the last value (§ 6.4);
/// a cancelled gesture replicates nothing; a write outside a gesture is its own edit.
#[test]
fn a_gesture_replicates_once_at_its_end() {
    let mut lp = joined();
    let cube = guid(1);
    lp.host_edit(1, "editor.spawn", spawn_params(cube, "cube"), vec![]);
    lp.host.holds.release_all(HOST_ID);
    lp.steps(2);
    let mut gesture = gesture::GestureCoalescer::new();
    gesture.begin();
    for n in 0..120 {
        assert!(
            gesture
                .write(cube, "Transform", "translation", json!([n, 0, 0]))
                .is_none()
        );
    }
    let edits = gesture.end();
    assert_eq!(edits.len(), 1);
    let requests_before = lp.host.counters.requests;
    for edit in edits {
        lp.peers[0].client.submit(edit.method, edit.params, edit.affected);
    }
    lp.steps(3);
    assert_eq!(
        lp.host.counters.requests,
        requests_before + 1,
        "one request for the whole drag"
    );
    assert_eq!(
        lp.host_world.entities[&cube]["Transform.translation"],
        json!([119, 0, 0]),
        "the coalesced value"
    );
    assert!(lp.converged());

    gesture.begin();
    gesture.write(cube, "Transform", "translation", json!([5, 5, 5]));
    gesture.cancel();
    assert!(gesture.end().is_empty());
    assert!(
        gesture
            .write(cube, "Transform", "translation", json!([1, 1, 1]))
            .is_some()
    );
}

// ---------------------------------------------------------------------------------------------
// The TCP transport (§ 4.1)
// ---------------------------------------------------------------------------------------------

/// Over real loopback TCP: an accepted join is welcomed, gets the host's snapshot and commits an
/// edit that converges; a wrong nonce gets the refusal and a closed connection; host end closes the
/// participant. Waits are bounded readiness waits (ADR-10111's rule), never sleeps or time asserts.
#[test]
fn the_edit_channel_runs_over_loopback_tcp() {
    use super::link::{ClientLink, HostLink};
    use std::time::Duration;
    const WAIT: Duration = Duration::from_secs(5);

    let mut host_link = HostLink::bind(addr(1, 0)).expect("bind the edit channel");
    let address = host_link.address().expect("address");
    let accepted = Guid::from_u128(0xc0ffee);
    let admissions = AdmissionList(vec![(
        accepted,
        AdmissionRow {
            endpoint: addr(1, 40_000),
            state: AdmissionState::Accepted,
            participant: 2,
        },
    )]);
    let mut host = EditHost::new(EPOCH, HOST_ID, document());
    let mut host_world = MapWorld::default();
    let mut link = ClientLink::connect(address).expect("connect");
    let mut client = EditClient::new(accepted, None);
    let mut world = MapWorld::default();
    let mut step = 0;
    let mut round = |host: &mut EditHost,
                     host_world: &mut MapWorld,
                     client: &mut EditClient,
                     world: &mut MapWorld,
                     link: &mut ClientLink,
                     host_link: &mut HostLink| {
        step += 1;
        link.pump(client, step, world);
        host_link.wait_readable(WAIT);
        host_link.pump(host, step, &admissions, host_world);
        link.wait_readable(WAIT);
        link.pump(client, step, world);
    };
    for _ in 0..20 {
        if client.participant().is_some() && !client.syncing() {
            break;
        }
        round(
            &mut host,
            &mut host_world,
            &mut client,
            &mut world,
            &mut link,
            &mut host_link,
        );
    }
    assert_eq!(client.participant(), Some(2), "welcomed over TCP");
    assert_eq!(
        client.document(),
        &document(),
        "the session's document came with welcome"
    );
    assert_eq!(
        client.scope(),
        &[Capability::Observe],
        "admitted peers default to observe"
    );
    assert!(!client.syncing());
    assert_eq!(host_link.connections(), 1);

    host.set_scope(2, vec![Capability::Edit]).expect("grant edit");
    round(
        &mut host,
        &mut host_world,
        &mut client,
        &mut world,
        &mut link,
        &mut host_link,
    );
    assert!(client.scope().contains(&Capability::Edit));

    client.submit_with_id(rid(1), "editor.spawn", spawn_params(guid(1), "cube"), vec![]);
    for _ in 0..20 {
        if client.sequence() == 1 {
            break;
        }
        round(
            &mut host,
            &mut host_world,
            &mut client,
            &mut world,
            &mut link,
            &mut host_link,
        );
    }
    assert_eq!(client.sequence(), 1);
    assert_eq!(world.digest(), host_world.digest(), "converged over TCP");

    let step = step;
    // A wrong nonce: refused, no welcome, connection dropped by the host.
    let mut stranger_link = ClientLink::connect(address).expect("connect");
    let mut stranger = EditClient::new(Guid::from_u128(0xbad), None);
    let mut stranger_world = MapWorld::default();
    for s in 0..20 {
        if stranger.closed().is_some() {
            break;
        }
        stranger_link.pump(&mut stranger, step + 1 + s, &mut stranger_world);
        host_link.wait_readable(WAIT);
        host_link.pump(&mut host, step + 1 + s, &admissions, &mut host_world);
        stranger_link.wait_readable(WAIT);
        stranger_link.pump(&mut stranger, step + 1 + s, &mut stranger_world);
    }
    assert_eq!(stranger.closed(), Some(UNKNOWN_PARTICIPANT));
    assert_eq!(stranger.participant(), None);
    assert_eq!(host_link.connections(), 1, "the refused connection was dropped");

    // Host end: the participant sees the connection end.
    host_link.end(&mut host);
    for s in 0..20 {
        if client.closed().is_some() {
            break;
        }
        link.wait_readable(WAIT);
        link.pump(&mut client, step + 21 + s, &mut world);
    }
    assert_eq!(client.closed(), Some(HOST_LEFT));
    assert_eq!(world.digest(), host_world.digest(), "committed work stays");
}

/// A guest that submits edits (a property edit on an entity the host has already touched and a
/// multi-request structural package) while `syncing` before the initial snapshot has them rebased
/// onto the post-snapshot revisions (preserving intra-package bumps) and committed by the host
/// once the snapshot lands.
#[test]
fn client_queued_edits_during_syncing_rebase_after_snapshot_and_commit() {
    let mut lp = Loop::new(MapWorld::default());
    let cube = guid(1);
    assert_eq!(
        lp.host_edit(1, "editor.spawn", spawn_params(cube, "cube"), vec![])
            .code,
        None
    );
    assert_eq!(
        lp.host_edit(
            2,
            "editor.set_property",
            set_params(cube, json!([1.0, 0.0, 0.0])),
            vec![cube],
        )
        .code,
        None
    );
    assert_eq!(lp.host.level_revision(), 1);
    assert_eq!(lp.host.revisions().get(&cube), Some(&2));
    // Release the host's lease so the joining peer's rebased edit tests revision rebasing.
    lp.host.holds.release_all(HOST_ID);

    let g = lp.join(2, MapWorld::default());
    assert!(lp.peers[g].client.syncing());

    // Queue a property edit on `cube` and a multi-request structural package before the snapshot.
    lp.peers[g].client.submit_with_id(
        rid(10),
        "editor.set_property",
        set_params(cube, json!([9.0, 8.0, 7.0])),
        vec![cube],
    );
    let lamp = guid(2);
    lp.peers[g].client.submit_package(vec![
        (
            "editor.spawn",
            spawn_params(lamp, "lamp"),
            EditCommand::Spawn {
                guid: lamp,
                name: "lamp".into(),
                parent: None,
                translation: [0.0, 0.0, 0.0],
            },
        ),
        (
            "editor.set_property",
            set_params(lamp, json!([2.0, 3.0, 4.0])),
            EditCommand::SetProperty {
                guid: lamp,
                component: "Transform".into(),
                path: "translation".into(),
                value: json!([2.0, 3.0, 4.0]),
            },
        ),
        (
            "editor.add_component",
            json!({ "guid": lamp, "component": "MapLayer", "value": 3 }),
            EditCommand::AddComponent {
                guid: lamp,
                component: "MapLayer".into(),
                value: Some(json!(3)),
            },
        ),
    ]);

    lp.steps(5);
    assert!(
        lp.host.counters.refusals.is_empty(),
        "no queued request should be refused stale: {:?}",
        lp.host.counters.refusals
    );
    assert_eq!(
        result(&lp, 10).code,
        None,
        "property edit on touched entity committed"
    );
    assert_eq!(lp.host.sequence(), 6);
    assert_eq!(
        lp.host_world.entities[&cube]["Transform.translation"],
        json!([9.0, 8.0, 7.0])
    );
    assert_eq!(
        lp.host_world.entities[&lamp]["Transform.translation"],
        json!([2.0, 3.0, 4.0])
    );
    assert_eq!(lp.host_world.entities[&lamp]["MapLayer"], json!(3));
    assert!(lp.converged());
}

/// A queued request built against a different document that a snapshot replaces is dropped rather
/// than rebased onto the new document (both when joining with a different local level open and
/// when the host switches levels while the client is syncing).
#[test]
fn client_queued_edit_from_replaced_document_is_dropped_on_snapshot() {
    // Case 1: Guest has another level open locally and queues an edit before the initial snapshot.
    let mut lp = Loop::new(MapWorld::default());
    let g = lp.join(2, MapWorld::default());
    lp.peers[g].client.set_local_document(Document {
        project: "proj-a".into(),
        level: "level-other".into(),
    });
    let stray_join = guid(50);
    lp.peers[g]
        .client
        .submit_with_id(rid(50), "editor.spawn", spawn_params(stray_join, "stray"), vec![]);
    lp.steps(5);
    assert!(
        !lp.host_world.entities.contains_key(&stray_join),
        "request built against level-other must not commit onto level-main"
    );
    assert_eq!(lp.host.counters.requests, 0);
    assert_eq!(lp.peers[g].client.document(), &document());
    assert_eq!(lp.peers[g].world.document.as_ref(), Some(&document()));
    assert!(lp.converged());

    // Case 2: Already joined on level-main; guest enters syncing and queues an edit on level-main,
    // then the host switches to level-b and pushes a snapshot.
    lp.peers[g].client.revert_local_edits();
    assert!(lp.peers[g].client.syncing());
    let stray_switch = guid(51);
    lp.peers[g].client.submit_with_id(
        rid(51),
        "editor.spawn",
        spawn_params(stray_switch, "stray-switch"),
        vec![],
    );
    let doc_b = Document {
        project: "proj-a".into(),
        level: "level-b".into(),
    };
    lp.host.set_document(doc_b.clone());
    lp.host.push_snapshot(&mut lp.host_world);
    lp.steps(5);
    assert!(
        !lp.host_world.entities.contains_key(&stray_switch),
        "request built against level-main must not commit onto level-b after snapshot"
    );
    assert_eq!(lp.host.counters.requests, 0);
    assert_eq!(lp.peers[g].client.document(), &doc_b);
    assert_eq!(lp.peers[g].world.document.as_ref(), Some(&doc_b));
    assert!(lp.converged());
}

#[test]
fn reconcile_observe_is_the_default_on_admission() {
    let mut lp = Loop::new(MapWorld::default());
    lp.join_observer(2, MapWorld::default());
    lp.steps(3);
    assert_eq!(lp.peers[0].client.scope(), &[Capability::Observe]);
    lp.peers[0]
        .client
        .submit_with_id(rid(1), "editor.spawn", spawn_params(guid(1), "observer"), vec![]);
    lp.steps(2);
    assert_eq!(result(&lp, 1).code.as_deref(), Some(SCOPE));
    assert_eq!(lp.host.sequence(), 0);
}

#[test]
fn reconcile_oversized_commit_leaves_the_world_and_history_untouched() {
    let mut lp = Loop::new(MapWorld::default());
    let cube = guid(1);
    assert_eq!(
        lp.host_edit(1, "editor.spawn", spawn_params(cube, "cube"), vec![])
            .code,
        None
    );
    let before = lp.host_world.digest();
    let answer = lp.host_edit(
        2,
        "editor.set_property",
        set_params(cube, json!("a".repeat(frame::MAX_FRAME))),
        vec![cube],
    );
    assert_eq!(answer.code.as_deref(), Some(frame::FRAME_TOO_LARGE));
    assert_eq!(lp.host.sequence(), 1);
    assert_eq!(lp.host_world.digest(), before);
}

#[test]
fn reconcile_session_methods_share_the_presence_registry() {
    let methods = crate::collab::methods();
    for name in [
        "editor.collab_edit_scope",
        "editor.collab_lock",
        "editor.collab_locks",
        "editor.collab_log",
        "editor.collab_resync",
        "editor.collab_export_log",
        "editor.collab_assets",
        "editor.collab_archive",
    ] {
        assert_eq!(
            methods.iter().filter(|(schema, _)| schema.name == name).count(),
            1,
            "{name}"
        );
    }
}

#[test]
fn reconcile_noise_nx_pins_host_key_and_refuses_changed_key_and_plaintext() {
    use super::link::{ClientLink, HostLink};
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(5);
    let dir = regia_test_utils::unique_temp_dir("coedit-noise-pin");
    let host_dir = dir.join("host");
    let client_dir = dir.join("client");
    std::fs::create_dir_all(&host_dir).expect("host dir");
    std::fs::create_dir_all(&client_dir).expect("client dir");

    let listener = TcpListener::bind(addr(1, 0)).expect("bind");
    let address = listener.local_addr().expect("addr");
    let id1 = super::noise::identity(Some(&host_dir)).expect("id1");
    let fp1 = super::noise::fingerprint(id1.public());
    let mut host_link = HostLink::with_identity(listener, id1).expect("host link");
    let accepted = Guid::from_u128(0x51a7_0001);
    let admissions = AdmissionList(vec![(
        accepted,
        AdmissionRow {
            endpoint: addr(1, 41_000),
            state: AdmissionState::Accepted,
            participant: 2,
        },
    )]);
    let mut host = EditHost::new(EPOCH, HOST_ID, document());
    let mut host_world = MapWorld::default();

    // First connect pins the host's static Noise NX key under `.regia/collab/known_hosts.ron`.
    let mut client_link = ClientLink::connect_project(address, Some(client_dir.clone())).expect("connect");
    let mut client = EditClient::new(accepted, None);
    let mut client_world = MapWorld::default();
    for step in 1..=12 {
        client_link.pump(&mut client, step, &mut client_world);
        host_link.wait_readable(WAIT);
        host_link.pump(&mut host, step, &admissions, &mut host_world);
        client_link.wait_readable(WAIT);
        client_link.pump(&mut client, step, &mut client_world);
        if client.participant().is_some() && !client.syncing() {
            break;
        }
    }
    assert_eq!(client.participant(), Some(2));
    assert!(client_link.pinned(), "TOFU pin saved on first handshake");
    assert_eq!(client_link.fingerprint().as_deref(), Some(fp1.as_str()));
    assert!(client_dir.join(".regia/collab/known_hosts.ron").exists());

    // Raw plaintext frame sent without a Noise NX handshake is rejected and dropped.
    let mut raw = TcpStream::connect(address).expect("raw tcp");
    let bogus = frame::encode_frame(&Frame::Keepalive {}).expect("frame");
    raw.write_all(&bogus).expect("write bogus");
    drop(raw);
    for step in 13..=16 {
        host_link.pump(&mut host, step, &admissions, &mut host_world);
    }
    assert_eq!(host_link.connections(), 1, "plaintext peer was dropped");

    // Rebind the same address with a DIFFERENT static key: the pinned client refuses it.
    host_link.end(&mut host);
    drop(host_link);
    let listener2 = TcpListener::bind(address).expect("rebind same address");
    let id2 = regia_net::ServerIdentity::generate().expect("id2");
    assert_ne!(super::noise::fingerprint(id2.public()), fp1);
    let mut host_link2 = HostLink::with_identity(listener2, id2).expect("host link 2");
    let mut host2 = EditHost::new(EPOCH + 1, HOST_ID, document());
    let mut bad_link = ClientLink::connect_project(address, Some(client_dir)).expect("connect 2");
    let mut bad_client = EditClient::new(accepted, None);
    let mut bad_world = MapWorld::default();
    for step in 1..=10 {
        bad_link.pump(&mut bad_client, step, &mut bad_world);
        host_link2.wait_readable(WAIT);
        host_link2.pump(&mut host2, step, &admissions, &mut host_world);
        bad_link.wait_readable(WAIT);
        bad_link.pump(&mut bad_client, step, &mut bad_world);
        if bad_client.closed().is_some() {
            break;
        }
    }
    assert_eq!(bad_client.closed(), Some("collab_host_key_changed"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reconcile_leases_acquire_upgrade_ttl_grace_and_conflict() {
    use super::leases::{DISCONNECT_GRACE_STEPS, GESTURE_IDLE_STEPS, LEASE_TTL_STEPS, LeaseKey};
    let mut lp = Loop::new(MapWorld::default());
    let a = lp.join(2, MapWorld::default());
    let b = lp.join(3, MapWorld::default());
    lp.steps(3);
    let cube = guid(77);
    assert_eq!(
        lp.host_edit(1, "editor.spawn", spawn_params(cube, "cube"), vec![])
            .code,
        None
    );
    lp.steps(2);

    // Host holds the spawn lease, so peer A is refused `collab_locked`.
    lp.peers[a].client.submit_with_id(
        rid(2),
        "editor.set_property",
        set_params(cube, json!([1, 0, 0])),
        vec![cube],
    );
    lp.steps(2);
    let conflict = lp.peers[a].client.result(&rid(2)).expect("result").clone();
    assert_eq!(conflict.code.as_deref(), Some("collab_locked"));
    assert_eq!(conflict.data["holder"], json!(HOST_ID));

    // Releasing an unheld lease returns `collab_not_held`.
    let err = lp
        .host
        .lock(2, "release", &[cube], &mut lp.host_world)
        .expect_err("not held");
    assert_eq!(err.code, "collab_not_held");

    // Host releases its lease; peer A takes a gesture lease, then upgrades it to a plain lease.
    lp.host
        .lock(HOST_ID, "release_all", &[], &mut lp.host_world)
        .expect("release");
    lp.host
        .lock(2, "gesture", &[cube], &mut lp.host_world)
        .expect("gesture");
    assert!(lp.host.holds.get(&LeaseKey::Entity(cube)).expect("lease").gesture);
    lp.host
        .lock(2, "acquire", &[cube], &mut lp.host_world)
        .expect("upgrade");
    assert!(!lp.host.holds.get(&LeaseKey::Entity(cube)).expect("lease").gesture);
    // Keepalives keep the upgraded plain lease alive past GESTURE_IDLE_STEPS.
    lp.steps((GESTURE_IDLE_STEPS + 5) as usize);
    assert_eq!(lp.host.holds.holder(&LeaseKey::Entity(cube)), Some(2));

    // Closing peer A's channel starts disconnect grace, and the lease expires after DISCONNECT_GRACE_STEPS.
    let ch_a = lp.peers[a].channel;
    lp.host.close_channel(ch_a, "collab_gone");
    lp.host.drop_channel(ch_a);
    lp.steps((DISCONNECT_GRACE_STEPS + 2) as usize);
    assert_eq!(lp.host.holds.holder(&LeaseKey::Entity(cube)), None);

    // Peer B acquires a gesture lease directly and lets it expire after GESTURE_IDLE_STEPS.
    lp.host
        .lock(3, "gesture", &[cube], &mut lp.host_world)
        .expect("gesture b");
    lp.steps((GESTURE_IDLE_STEPS + 2) as usize);
    assert_eq!(lp.host.holds.holder(&LeaseKey::Entity(cube)), None);
    let _ = (b, LEASE_TTL_STEPS);
}

#[test]
fn reconcile_scopes_staged_at_admission_live_downgrade_and_asset_scope_required() {
    let mut lp = Loop::new(MapWorld::default());
    // Stage [Observe, Edit] before peer 2 connects.
    lp.host.set_scope(2, vec![Capability::Edit]).expect("stage");
    let g = lp.join_observer(2, MapWorld::default());
    lp.steps(3);
    assert_eq!(
        lp.peers[g].client.scope(),
        &[Capability::Observe, Capability::Edit]
    );

    // Downgrade peer 2 back to Observe: edit is refused `collab_scope`.
    lp.host
        .set_scope(2, vec![Capability::Observe])
        .expect("downgrade");
    lp.steps(2);
    assert_eq!(lp.peers[g].client.scope(), &[Capability::Observe]);
    lp.peers[g]
        .client
        .submit_with_id(rid(10), "editor.spawn", spawn_params(guid(10), "x"), vec![]);
    lp.steps(2);
    assert_eq!(
        lp.peers[g]
            .client
            .result(&rid(10))
            .expect("result")
            .code
            .as_deref(),
        Some(SCOPE)
    );

    // Sending an AssetChunk without `assets_write` returns `collab_scope` with `data.required`.
    let ch = lp.peers[g].channel;
    let chunk = frame::encode_frame(&Frame::AssetChunk {
        path: "assets/tex.png".into(),
        offset: 0,
        total: 4,
        hash: "0".repeat(64),
        bytes_b64: "AAAA".into(),
    })
    .expect("chunk");
    lp.host.receive(ch, &chunk);
    lp.host.pump(lp.step + 1, &lp.admissions, &mut lp.host_world);
    let out = frames(&lp.host.take_output(ch));
    assert!(
        out.iter().any(|f| matches!(
            f,
            Frame::Result(r) if r.code.as_deref() == Some(SCOPE) && r.data["required"] == json!("assets_write")
        )),
        "expected collab_scope with required=assets_write, got {out:?}"
    );

    // Request for editor.collab_assets without `assets_read` / `assets_write` carries `data.required`.
    lp.peers[g].client.submit_with_id(
        rid(11),
        "editor.collab_assets",
        json!({"action": "pull", "path": "assets/tex.png"}),
        vec![],
    );
    lp.steps(2);
    let res = lp.peers[g].client.result(&rid(11)).expect("pull result");
    assert_eq!(res.code.as_deref(), Some(SCOPE));
    assert_eq!(res.data["required"], json!("assets_read"));
}

#[test]
fn reconcile_per_author_undo_supersession_and_not_held() {
    let mut apps: Vec<regia_app::App> = (0..3).map(|_| editor_world()).collect();
    let mut worlds = apps.iter_mut();
    let mut lp = Loop::new(EcsEditWorld(worlds.next().unwrap().world_mut()));
    let a = lp.join(2, EcsEditWorld(worlds.next().unwrap().world_mut()));
    let b = lp.join(3, EcsEditWorld(worlds.next().unwrap().world_mut()));
    lp.steps(3);

    let cube = guid(55);
    assert_eq!(
        lp.host_edit(1, "editor.spawn", spawn_params(cube, "Cube"), vec![])
            .code,
        None
    );
    lp.host.holds.release_all(HOST_ID);
    lp.steps(3);
    let initial_digest = lp.host_world.digest();

    // Peer A moves cube to [5, 0, 0].
    lp.peers[a].client.submit_with_id(
        rid(2),
        "editor.set_property",
        set_params(cube, json!([5.0, 0.0, 0.0])),
        vec![cube],
    );
    lp.steps(3);
    assert_eq!(lp.peers[a].client.result(&rid(2)).expect("res").code, None);
    assert!(lp.converged());

    // Peer B cannot undo Peer A's commit (`collab_not_held`).
    lp.peers[b]
        .client
        .submit_with_id(rid(3), "editor.undo", json!({"request_id": rid(2)}), vec![]);
    lp.steps(3);
    assert_eq!(
        lp.peers[b].client.result(&rid(3)).expect("res").code.as_deref(),
        Some("collab_not_held")
    );

    // Peer A undoes its own commit: world returns to initial state and log records `undo_of`.
    lp.peers[a]
        .client
        .submit_with_id(rid(4), "editor.undo", json!({"request_id": rid(2)}), vec![]);
    lp.steps(3);
    assert_eq!(lp.peers[a].client.result(&rid(4)).expect("res").code, None);
    assert_eq!(lp.host_world.digest(), initial_digest);
    assert!(lp.converged());
    assert!(
        lp.host
            .log()
            .any(|r| r.undo_of.as_deref() == Some(rid(2).as_str()))
    );

    // Peer A edits again, releases lease, Peer B edits the same entity: Peer A's commit is superseded.
    lp.peers[a].client.submit_with_id(
        rid(5),
        "editor.set_property",
        set_params(cube, json!([8.0, 0.0, 0.0])),
        vec![cube],
    );
    lp.steps(3);
    assert_eq!(lp.peers[a].client.result(&rid(5)).expect("res").code, None);
    lp.host.holds.release_all(2);
    lp.peers[b].client.submit_with_id(
        rid(6),
        "editor.set_property",
        set_params(cube, json!([9.0, 0.0, 0.0])),
        vec![cube],
    );
    lp.steps(3);
    assert_eq!(lp.peers[b].client.result(&rid(6)).expect("res").code, None);
    lp.host.holds.release_all(3);
    lp.peers[a]
        .client
        .submit_with_id(rid(7), "editor.undo", json!({"request_id": rid(5)}), vec![]);
    lp.steps(3);
    let superseded = lp.peers[a].client.result(&rid(7)).expect("superseded");
    assert_eq!(superseded.code.as_deref(), Some("collab_undo_conflict"));
    assert!(
        superseded.data["entities"].is_object(),
        "carries revision data: {superseded:?}"
    );
    assert!(
        superseded.data["level"].is_u64(),
        "carries level revision: {superseded:?}"
    );
}
