// SPDX-License-Identifier: MPL-2.0
//! End-to-end checks for source asset transfers and persisted session metadata.
use super::{CoeditSession, Refusal, agent, files, host::EditHost, leases::LeaseTable};
use regia_agent::extension::AgentExtension;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

fn hosting_project(tag: &str) -> (World, std::path::PathBuf) {
    let project = regia_test_utils::unique_temp_dir(tag);
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(project.clone()),
    });
    world.insert_resource(CoeditSession::Host {
        host: EditHost::new(41, 1, super::tests::document()),
        address: "127.0.0.1:1".parse().expect("loopback address"),
    });
    (world, project)
}

fn error_code(error: &regia_agent::protocol::RpcError) -> Value {
    error
        .data
        .as_ref()
        .map(|d| d["code"].clone())
        .unwrap_or(Value::Null)
}

fn archive(world: &mut World, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (schema, handler) = crate::collab::methods()
        .into_iter()
        .find(|(s, _)| s.name == "editor.collab_archive")
        .expect("registered");
    assert!(!schema.mutating);
    handler(world, &params)
}

fn two_commits(world: &mut World) {
    let mut doc = super::tests::MapWorld::default();
    let mut session = world.resource_mut::<CoeditSession>();
    let CoeditSession::Host { host, .. } = &mut *session else {
        panic!("host")
    };
    let guid = regia_core::id::Guid::from_u128(123);
    for (method, params, affected) in [
        ("editor.spawn", json!({"guid":guid, "name":"Crate"}), vec![]),
        (
            "editor.set_property",
            json!({"guid":guid, "component":"Tag", "path":"v","value":7}),
            vec![guid],
        ),
    ] {
        let req = host.local_request(super::frame::RequestId::new_random(), method, params, affected);
        assert_eq!(host.submit_local(req, &mut doc).code, None);
    }
}

#[test]
fn coedit_asset_replication_claims_chunked_push_pull_verify_bounds_and_atomic_rename() {
    use super::assets::{
        ASSET_CHUNK_BYTES, AssetPullAssembler, MAX_ASSET_BYTES, PullStep, asset_codes, base64_decode,
        base64_encode, hash_bytes,
    };

    let (mut world, project) = hosting_project("coedit-assets");
    std::fs::create_dir_all(project.join("assets/textures")).expect("assets dir");
    std::fs::create_dir_all(project.join("config")).expect("config dir");

    // Method is registered on AgentExtension.
    let mut ext_world = World::new();
    crate::agent_ext::install(&mut ext_world);
    assert!(
        ext_world
            .resource::<AgentExtension>()
            .method("editor.collab_assets")
            .is_some()
    );

    // Path containment: traversal / absolute / outside roots refused.
    for bad in ["../escape.txt", "/etc/passwd", "src/main.rs", "assets/"] {
        let err =
            agent::assets(&mut world, &json!({"action": "claim", "path": bad})).expect_err("out of root");
        assert_eq!(error_code(&err), json!(asset_codes::OUT_OF_ROOT), "{bad}");
    }

    // Push without claim -> collab_asset_not_claimed.
    let payload = vec![0xABu8; ASSET_CHUNK_BYTES + 128];
    let digest = hash_bytes(&payload);
    let no_claim = agent::assets(
        &mut world,
        &json!({
            "action": "push",
            "path": "assets/textures/wall.bin",
            "bytes_b64": base64_encode(&payload[..16]),
            "offset": 0,
            "total_size": 16,
            "blake3": hash_bytes(&payload[..16]),
            "done": true,
        }),
    )
    .expect_err("not claimed");
    assert_eq!(error_code(&no_claim), json!(asset_codes::NOT_CLAIMED));

    // Another participant's claim blocks host with collab_asset_locked.
    {
        let mut session = world.resource_mut::<CoeditSession>();
        let CoeditSession::Host { host, .. } = &mut *session else {
            panic!("host")
        };
        let step = host.step_count();
        let assets = &mut host.assets;
        assets
            .claim(&mut host.holds, 2, "assets/textures/wall.bin", step)
            .expect("guest claim");
    }
    let locked = agent::assets(
        &mut world,
        &json!({"action": "claim", "path": "assets/textures/wall.bin"}),
    )
    .expect_err("locked by guest");
    assert_eq!(error_code(&locked), json!(asset_codes::LOCKED));
    {
        let mut session = world.resource_mut::<CoeditSession>();
        let CoeditSession::Host { host, .. } = &mut *session else {
            panic!("host")
        };
        let assets = &mut host.assets;
        assets
            .release(&mut host.holds, 2, "assets/textures/wall.bin")
            .expect("guest release");
    }

    // Host claims the asset.
    let claimed = agent::assets(
        &mut world,
        &json!({"action": "claim", "path": "assets/textures/wall.bin"}),
    )
    .expect("host claim");
    assert_eq!(claimed["path"], json!("assets/textures/wall.bin"));

    // Oversize file refused with collab_asset_too_large.
    let too_big = agent::assets(
        &mut world,
        &json!({
            "action": "push",
            "path": "assets/textures/wall.bin",
            "bytes_b64": base64_encode(b"x"),
            "offset": 0,
            "total_size": MAX_ASSET_BYTES + 1,
            "blake3": digest,
            "done": false,
        }),
    )
    .expect_err("too large");
    assert_eq!(error_code(&too_big), json!(asset_codes::TOO_LARGE));

    // Stale manifest counter refused with collab_asset_stale.
    let stale = agent::assets(
        &mut world,
        &json!({
            "action": "push",
            "path": "assets/textures/wall.bin",
            "bytes_b64": base64_encode(b"x"),
            "offset": 0,
            "total_size": 1,
            "blake3": hash_bytes(b"x"),
            "base_counter": 99,
            "done": true,
        }),
    )
    .expect_err("stale");
    assert_eq!(error_code(&stale), json!(asset_codes::STALE));

    // Corrupted push refused with collab_asset_corrupt and never writes to assets/.
    let bad_hash = "0".repeat(64);
    let corrupt = agent::assets(
        &mut world,
        &json!({
            "action": "push",
            "path": "assets/textures/wall.bin",
            "bytes_b64": base64_encode(b"corrupt-data"),
            "offset": 0,
            "total_size": 12,
            "blake3": bad_hash,
            "done": true,
        }),
    )
    .expect_err("corrupt");
    assert_eq!(error_code(&corrupt), json!(asset_codes::CORRUPT));
    assert!(!project.join("assets/textures/wall.bin").exists());

    // Multi-chunk push (> 512 KiB): target is NOT visible until final chunk renames atomically.
    let part1 = agent::assets(
        &mut world,
        &json!({
            "action": "push",
            "path": "assets/textures/wall.bin",
            "bytes_b64": base64_encode(&payload[..ASSET_CHUNK_BYTES]),
            "offset": 0,
            "total_size": payload.len(),
            "blake3": digest,
            "base_counter": 0,
            "done": false,
        }),
    )
    .expect("chunk 1");
    assert_eq!(part1["committed"], json!(false));
    assert!(
        !project.join("assets/textures/wall.bin").exists(),
        "live cooker never observes a partial file before atomic rename"
    );

    let part2 = agent::assets(
        &mut world,
        &json!({
            "action": "push",
            "path": "assets/textures/wall.bin",
            "bytes_b64": base64_encode(&payload[ASSET_CHUNK_BYTES..]),
            "offset": ASSET_CHUNK_BYTES,
            "total_size": payload.len(),
            "blake3": digest,
            "base_counter": 0,
            "done": true,
        }),
    )
    .expect("chunk 2");
    assert_eq!(part2["committed"], json!(true));
    assert_eq!(part2["manifest_counter"], json!(1));
    assert_eq!(part2["blake3"], json!(digest));
    assert_eq!(
        std::fs::read(project.join("assets/textures/wall.bin")).expect("written"),
        payload
    );

    // Sidecar .meta push updates manifest row's meta_blake3.
    let meta_bytes = b"(format_version: 1, kind: \"texture\")\n";
    let meta_hash = hash_bytes(meta_bytes);
    let meta_push = agent::assets(
        &mut world,
        &json!({
            "action": "push",
            "path": "assets/textures/wall.bin",
            "is_meta": true,
            "bytes_b64": base64_encode(meta_bytes),
            "offset": 0,
            "total_size": meta_bytes.len(),
            "blake3": meta_hash,
            "done": true,
        }),
    )
    .expect("meta push");
    assert_eq!(meta_push["committed"], json!(true));
    let manifest = agent::assets(&mut world, &json!({"action": "manifest"})).expect("manifest");
    assert_eq!(manifest["manifest_counter"], json!(2));
    assert_eq!(manifest["rows"][0]["meta_blake3"], json!(meta_hash));

    // Session log recorded the asset commit with hash, never raw bytes.
    let log = agent::log(&mut world, &json!({"from": 1, "count": 10})).expect("log");
    assert!(
        log["rows"][0]["outcome"]
            .as_str()
            .is_some_and(|s| s.contains(&digest)),
        "log records asset hash: {log:?}"
    );

    // Pull chunks back and verify AssetPullAssembler retry-once + corrupt + verified flow.
    let guest_project = regia_test_utils::unique_temp_dir("coedit-assets-guest");
    let mut assembler = AssetPullAssembler::new(
        "assets/textures/wall.bin".into(),
        digest.clone(),
        payload.len() as u64,
    );
    // First attempt: corrupt byte -> discard and RetryFromStart.
    let mut corrupted = payload.clone();
    corrupted[0] ^= 0xFF;
    assert_eq!(
        assembler
            .push(&guest_project, 0, &corrupted, true)
            .expect("retry once"),
        PullStep::RetryFromStart
    );
    assert!(!guest_project.join("assets/textures/wall.bin").exists());
    // Pull real chunks from host and verify byte-identical write.
    let c1 = agent::assets(
        &mut world,
        &json!({"action": "pull", "path": "assets/textures/wall.bin", "offset": 0}),
    )
    .expect("pull 1");
    assert_eq!(c1["done"], json!(false));
    let b1 = base64_decode(c1["bytes_b64"].as_str().expect("b64")).expect("decode 1");
    assert_eq!(
        assembler.push(&guest_project, 0, &b1, false).expect("need more"),
        PullStep::NeedMore(b1.len() as u64)
    );
    let c2 = agent::assets(
        &mut world,
        &json!({"action": "pull", "path": "assets/textures/wall.bin", "offset": b1.len()}),
    )
    .expect("pull 2");
    assert_eq!(c2["done"], json!(true));
    let b2 = base64_decode(c2["bytes_b64"].as_str().expect("b64")).expect("decode 2");
    let verified = assembler
        .push(&guest_project, b1.len() as u64, &b2, true)
        .expect("verified");
    assert!(matches!(verified, PullStep::Verified(_)));
    assert_eq!(
        std::fs::read(guest_project.join("assets/textures/wall.bin")).expect("pulled"),
        payload
    );

    // Second mismatch after retry fails with collab_asset_corrupt.
    let mut bad_assembler =
        AssetPullAssembler::new("assets/textures/bad.bin".into(), digest, payload.len() as u64);
    assert_eq!(
        bad_assembler
            .push(&guest_project, 0, &corrupted, true)
            .expect("first retry"),
        PullStep::RetryFromStart
    );
    let err = bad_assembler
        .push(&guest_project, 0, &corrupted, true)
        .expect_err("second corrupt fails");
    assert_eq!(err.code, asset_codes::CORRUPT);

    // Release claim cleanly.
    agent::assets(
        &mut world,
        &json!({"action": "release", "path": "assets/textures/wall.bin"}),
    )
    .expect("release");
}

/// Pushes one chunk of `bytes` at `offset` for `participant` straight into the replicator;
/// `done` completes the transfer.
fn push_raw(
    replicator: &mut super::assets::AssetReplicator,
    (project, leases): (&std::path::Path, &LeaseTable),
    participant: u64,
    path: &str,
    (offset, total_size, blake3): (u64, u64, &str),
    bytes: &[u8],
    done: bool,
) -> Result<Option<super::assets::AssetCommit>, Refusal> {
    replicator.push_chunk(
        project,
        leases,
        participant,
        &super::assets::PushChunk {
            path: path.into(),
            is_meta: false,
            offset,
            total_size,
            blake3: blake3.into(),
            base_counter: None,
            bytes_b64: super::assets::base64_encode(bytes),
            done,
        },
    )
}

#[test]
fn coedit_asset_push_budget_counts_staged_bytes_once_and_lets_one_file_pass_64_mib() {
    use super::assets::{ASSET_CHUNK_BYTES, AssetReplicator, MAX_IN_FLIGHT_BYTES, asset_codes, hash_bytes};

    let project = regia_test_utils::unique_temp_dir("coedit-asset-budget");
    let mut leases = LeaseTable::default();
    let mut replicator = AssetReplicator::default();
    replicator
        .claim(&mut leases, 2, "assets/a.bin", 0)
        .expect("claim a");
    replicator
        .claim(&mut leases, 2, "assets/b.bin", 0)
        .expect("claim b");

    // A resent chunk covers the same bytes: resending it more than 128 times must not use up the
    // 64 MiB budget, and the push then completes.
    let chunk = vec![7u8; ASSET_CHUNK_BYTES];
    let digest = hash_bytes(&chunk);
    let resends = MAX_IN_FLIGHT_BYTES / ASSET_CHUNK_BYTES + 2;
    for _ in 0..resends {
        let staged = push_raw(
            &mut replicator,
            (&project, &leases),
            2,
            "assets/a.bin",
            (0, chunk.len() as u64, &digest),
            &chunk,
            false,
        )
        .expect("a resent chunk stays within the budget");
        assert!(staged.is_none());
    }
    let commit = push_raw(
        &mut replicator,
        (&project, &leases),
        2,
        "assets/a.bin",
        (0, chunk.len() as u64, &digest),
        &chunk,
        true,
    )
    .expect("commit after resends")
    .expect("committed");
    assert_eq!(commit.blake3, digest);
    assert!(replicator.transfers().is_empty());

    // One transfer may stage past 64 MiB (the 2 GiB per-file cap bounds it): a chunk written at
    // 64 MiB extends the transfer to 64.5 MiB without a refusal.
    let big_total = (MAX_IN_FLIGHT_BYTES + 2 * ASSET_CHUNK_BYTES) as u64;
    let far = MAX_IN_FLIGHT_BYTES as u64;
    let big_digest = "0".repeat(64);
    push_raw(
        &mut replicator,
        (&project, &leases),
        2,
        "assets/a.bin",
        (far, big_total, &big_digest),
        &chunk,
        false,
    )
    .expect("one transfer may pass 64 MiB");
    // A second partial transfer is refused while the first holds 64 MiB.
    let refused = push_raw(
        &mut replicator,
        (&project, &leases),
        2,
        "assets/b.bin",
        (0, 4, &hash_bytes(b"bbbb")),
        b"bbbb",
        true,
    )
    .expect_err("the other transfer already holds 64 MiB");
    assert_eq!(refused.code, asset_codes::TOO_LARGE);
    // Releasing the first claim discards its staging and frees the budget.
    replicator
        .release(&mut leases, 2, "assets/a.bin")
        .expect("release a");
    push_raw(
        &mut replicator,
        (&project, &leases),
        2,
        "assets/b.bin",
        (0, 4, &hash_bytes(b"bbbb")),
        b"bbbb",
        true,
    )
    .expect("budget freed")
    .expect("b committed");
}

#[test]
fn coedit_asset_sidecar_cannot_be_claimed_or_pushed_as_a_base_path() {
    use super::assets::{AssetReplicator, asset_codes, hash_bytes};

    let project = regia_test_utils::unique_temp_dir("coedit-asset-sidecar");
    let mut leases = LeaseTable::default();
    let mut replicator = AssetReplicator::default();
    replicator
        .claim(&mut leases, 2, "assets/a.png", 0)
        .expect("participant 2 claims a.png");

    // Participant 3 must not reach a.png.meta, which participant 2's claim covers.
    let claim = replicator
        .claim(&mut leases, 3, "assets/a.png.meta", 0)
        .expect_err("a sidecar is claimed through its base asset");
    assert_eq!(claim.code, asset_codes::BAD_PARAMS);
    let push = push_raw(
        &mut replicator,
        (&project, &leases),
        3,
        "assets/a.png.meta",
        (0, 1, &hash_bytes(b"x")),
        b"x",
        true,
    )
    .expect_err("a sidecar is pushed with is_meta under its base claim");
    assert_eq!(push.code, asset_codes::BAD_PARAMS);
    assert!(!project.join("assets/a.png.meta").exists());
}

#[test]
fn coedit_asset_pull_hashes_once_per_file_version() {
    use super::assets::{ASSET_CHUNK_BYTES, AssetReplicator, hash_bytes};

    let project = regia_test_utils::unique_temp_dir("coedit-asset-pull-digest");
    let path = project.join("assets/big.bin");
    std::fs::create_dir_all(project.join("assets")).expect("assets dir");
    let first = vec![1u8; 2 * ASSET_CHUNK_BYTES + 5];
    std::fs::write(&path, &first).expect("write");
    let mut replicator = AssetReplicator::default();
    let c0 = replicator
        .pull_chunk(&project, "assets/big.bin", false, 0)
        .expect("chunk 0");
    assert_eq!(c0["blake3"], json!(hash_bytes(&first)));

    // Same length and modification time: later chunks reuse the offset-0 digest instead of
    // hashing the whole file again (the bytes changed underneath only to make reuse visible).
    let modified = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .expect("mtime");
    let second = vec![2u8; first.len()];
    std::fs::write(&path, &second).expect("rewrite");
    std::fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|f| f.set_modified(modified))
        .expect("restore mtime");
    let c1 = replicator
        .pull_chunk(&project, "assets/big.bin", false, ASSET_CHUNK_BYTES as u64)
        .expect("chunk 1");
    assert_eq!(
        c1["blake3"],
        json!(hash_bytes(&first)),
        "digest reused between chunks"
    );

    // A new pull from offset 0 hashes the current file again.
    let again = replicator
        .pull_chunk(&project, "assets/big.bin", false, 0)
        .expect("restart");
    assert_eq!(again["blake3"], json!(hash_bytes(&second)));
}

/// COL-04 / VCS-11: a finished session's export is listed, opened again with the same header and
/// rows the live log had, re-formats to the file's exact bytes, and pages like the live log.
#[test]
fn coedit_archive_export_and_restore_round_trip() {
    let (mut world, project) = hosting_project("coedit-archive-round-trip");
    agent::export_log(&mut world, &json!({"enabled": true})).expect("export on");
    two_commits(&mut world);
    let epoch = 41;
    let live = agent::log(&mut world, &json!({})).expect("live log");
    super::session::teardown(&mut world);
    assert!(world.get_resource::<CoeditSession>().is_none());
    let bytes = std::fs::read_to_string(files::export_path(&project, epoch)).expect("archive file");
    let undo_before = world
        .get_resource::<crate::command::UndoStack>()
        .map(|stack| stack.revision());

    let listed = archive(&mut world, json!({"action": "list"})).expect("list");
    assert_eq!(listed["truncated"], json!(false), "{listed}");
    assert_eq!(
        listed["archives"],
        json!([{
            "epoch": epoch,
            "path": format!(".regia/collab/sessions/{epoch}.jsonl"),
            "bytes": bytes.len(),
        }])
    );

    let opened = archive(&mut world, json!({"action": "open", "epoch": epoch})).expect("open");
    assert!(
        world.get_resource::<CoeditSession>().is_none(),
        "opening an archive does not open a session"
    );
    assert_eq!(
        world
            .get_resource::<crate::command::UndoStack>()
            .map(|stack| stack.revision()),
        undo_before,
        "opening an archive does not touch undo"
    );
    assert_eq!(opened["epoch"], json!(epoch), "{opened}");
    assert_eq!(opened["rows"], json!(2), "{opened}");
    assert_eq!(opened["canonical"], json!(true), "re-export is byte-identical");
    assert_eq!(opened["header"]["kind"], json!(files::EXPORT_KIND));
    assert_eq!(opened["header"]["seq"], live["seq"]);
    let (header, rows) = files::parse_export(&bytes).expect("parse");
    assert_eq!(
        files::format_export(&header, &rows),
        bytes,
        "format ∘ parse is identity"
    );

    let page = archive(&mut world, json!({"action": "rows"})).expect("rows");
    assert_eq!(
        page["rows"], live["rows"],
        "restored rows equal the live session's rows"
    );
    assert_eq!(page["epoch"], json!(epoch));
    assert_eq!(page["first"], live["first"]);
    assert_eq!(page["seq"], live["seq"]);
    let second = archive(&mut world, json!({"action": "rows", "from": 2, "count": 1})).expect("page");
    assert_eq!(second["rows"].as_array().map(Vec::len), Some(1));
    assert_eq!(second["rows"][0]["method"], json!("editor.set_property"));
    let mine = archive(&mut world, json!({"action": "rows", "author": 1})).expect("author");
    assert_eq!(mine["rows"], live["rows"], "every row was the host's");
    let nobody = archive(&mut world, json!({"action": "rows", "author": 9})).expect("author");
    assert_eq!(nobody["rows"], json!([]));

    assert_eq!(
        archive(&mut world, json!({"action": "close"})).expect("close")["closed"],
        json!(true)
    );
    assert_eq!(
        archive(&mut world, json!({"action": "close"})).expect("close twice")["closed"],
        json!(false)
    );
    let closed = archive(&mut world, json!({"action": "rows"})).expect_err("nothing open");
    assert_eq!(error_code(&closed), json!("collab_archive_closed"));
    std::fs::remove_dir_all(project).ok();
}

/// COL-04 / VCS-11 bounds: only `<u64>.jsonl` names list, newest first; damaged, newer and
/// oversized archives are refused with a code; parameters are checked; no project, no archive.
#[test]
fn coedit_archive_refuses_damaged_files_and_bounds_its_parameters() {
    let mut bare = World::new();
    let none = archive(&mut bare, json!({"action": "list"})).expect_err("no project");
    assert_eq!(error_code(&none), json!(files::NO_PROJECT));

    let project = regia_test_utils::unique_temp_dir("coedit-archive-bounds");
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(project.clone()),
    });
    let empty = archive(&mut world, json!({"action": "list"})).expect("no directory yet");
    assert_eq!(empty["archives"], json!([]));

    let good = |epoch: u64| {
        let header = files::ExportHeader {
            format_version: files::COLLAB_SESSION_LOG_FORMAT_VERSION,
            kind: files::EXPORT_KIND.to_owned(),
            epoch,
            project: "p".into(),
            level: "levels/a.level.ron".into(),
            seq: 0,
            first: None,
            rows: 0,
        };
        files::format_export(&header, &[])
    };
    let sessions = files::collab_dir(&project).join("sessions");
    std::fs::create_dir_all(&sessions).expect("sessions dir");
    std::fs::write(sessions.join("5.jsonl"), good(5)).expect("write");
    std::fs::write(sessions.join("12.jsonl"), good(12)).expect("write");
    std::fs::write(sessions.join("10.jsonl"), good(11)).expect("write");
    std::fs::write(sessions.join("notes.jsonl"), "x").expect("write");
    std::fs::write(sessions.join("7.jsonl.tmp"), "x").expect("write");
    // A leading zero is not the canonical stem `6.jsonl`, so it is not epoch 6.
    std::fs::write(sessions.join("0006.jsonl"), good(6)).expect("write");
    std::fs::write(
        sessions.join("8.jsonl"),
        "{\"format_version\":99,\"kind\":\"regia.collab.session_log\"}\n",
    )
    .expect("write");
    std::fs::write(
        sessions.join("9.jsonl"),
        good(9).replace("\"rows\":0", "\"rows\":3"),
    )
    .expect("write");
    let listed = archive(&mut world, json!({"action": "list"})).expect("list");
    let epochs: Vec<u64> = listed["archives"]
        .as_array()
        .expect("archives")
        .iter()
        .filter_map(|entry| entry["epoch"].as_u64())
        .collect();
    assert_eq!(epochs, vec![12, 10, 9, 8, 5], "decimal stems only, newest first");

    for (epoch, code) in [
        (8, "collab_archive_invalid"),
        (9, "collab_archive_invalid"),
        (10, "collab_archive_invalid"),
        (404, "collab_archive_missing"),
    ] {
        let err = archive(&mut world, json!({"action": "open", "epoch": epoch})).expect_err("refused");
        assert_eq!(error_code(&err), json!(code), "epoch {epoch}: {err:?}");
    }
    let file = std::fs::File::create(sessions.join("13.jsonl")).expect("create");
    file.set_len(64 * 1024 * 1024 + 1)
        .expect("sparse oversized archive");
    let big = archive(&mut world, json!({"action": "open", "epoch": 13})).expect_err("too large");
    assert_eq!(error_code(&big), json!("collab_archive_too_large"));
    let padded = archive(&mut world, json!({"action": "open", "epoch": 6})).expect_err("padded stem");
    assert_eq!(error_code(&padded), json!("collab_archive_missing"), "{padded:?}");

    #[cfg(unix)]
    {
        let outside = project.join("secret.jsonl");
        std::fs::write(&outside, good(77)).expect("outside archive");
        std::os::unix::fs::symlink(&outside, sessions.join("77.jsonl")).expect("symlink");
        std::os::unix::fs::symlink(project.join("missing-archive.jsonl"), sessions.join("78.jsonl"))
            .expect("dangling symlink");
        let linked = archive(&mut world, json!({"action": "open", "epoch": 77})).expect_err("symlink");
        assert_eq!(error_code(&linked), json!("collab_archive_invalid"), "{linked:?}");
        let dangling =
            archive(&mut world, json!({"action": "open", "epoch": 78})).expect_err("dangling symlink");
        assert_eq!(
            error_code(&dangling),
            json!("collab_archive_invalid"),
            "{dangling:?}"
        );
        assert!(
            world
                .resource::<crate::collab::coedit::archive::ArchiveView>()
                .open
                .is_none(),
            "a refused symlink is not the open archive"
        );
        let again = archive(&mut world, json!({"action": "list"})).expect("list after links");
        let epochs: Vec<u64> = again["archives"]
            .as_array()
            .expect("archives")
            .iter()
            .filter_map(|entry| entry["epoch"].as_u64())
            .collect();
        assert_eq!(
            epochs,
            vec![13, 12, 10, 9, 8, 5],
            "the oversized regular file stays listed; links and padded stems do not"
        );
    }

    for params in [
        json!({}),
        json!({"action": "replay"}),
        json!({"action": "open"}),
        json!({"action": "open", "epoch": -1}),
        json!({"action": "open", "path": "../../etc/passwd"}),
        json!({"action": "rows", "count": 0}),
        json!({"action": "rows", "count": 257}),
        json!({"action": "rows", "author": "host"}),
        json!("list"),
    ] {
        let err = archive(&mut world, params.clone()).expect_err("bad params");
        assert_eq!(error_code(&err), json!("collab_bad_params"), "{params}: {err:?}");
    }

    let opened = archive(&mut world, json!({"action": "open", "epoch": 5})).expect("open 5");
    assert_eq!(opened["rows"], json!(0));
    let reopened = archive(&mut world, json!({"action": "open", "epoch": 12})).expect("open 12");
    assert_eq!(reopened["epoch"], json!(12));
    let page = archive(&mut world, json!({"action": "rows"})).expect("rows");
    assert_eq!(page["epoch"], json!(12), "opening replaces the open archive");
    let wide = archive(&mut world, json!({"action": "rows", "count": 256})).expect("count 256");
    assert_eq!(wide["rows"], json!([]));
    let one = archive(&mut world, json!({"action": "rows", "count": 1})).expect("count 1");
    assert_eq!(one["rows"], json!([]));
    std::fs::remove_dir_all(project).ok();
}
