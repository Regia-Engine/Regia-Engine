// SPDX-License-Identifier: MPL-2.0
//! Web content acceptance (spec 141 § 5, plan W04, ADR-11329): `web_assets_playable_closure`,
//! `web_assets_verify_before_decode`, `web_cache_update_is_transactional` and
//! `web_texture_formats_preserve_semantics`. Pure logic over the injected [`MemoryWebIo`]: fixed
//! step sequences, no clock, no sleep. Browser-hosted runs of the same rows use the browser
//! package harness.

use regia_asset::bcn_decode::BcnKind;
use regia_asset::etc2_decode::Etc2Format;
use regia_asset::web::testing::{MemoryServerMode, MemoryWebIo, cache_key};
use regia_asset::web::{
    WebAssetEntry, WebAssetError, WebAssetLoader, WebAssetRole, WebAssetState, WebAssetStatus, WebCellEntry,
    WebChunkIndex, WebContentPlan, WebGpuTextureCaps, WebIo, WebIoEvent, WebIoId, WebIoOp, WebLoaderPhase,
    WebPakIndex, WebPointer, WebRangeMode, WebResidency, WebTextureDecode, WebTextureEncoding,
    WebTextureInfo, WebTextureTarget, WebTextureUsage, decode_level_to_rgba8, decode_verified_ktx2_level,
    decode_verified_pak_entry, inspect_ktx2, pack_rgba8_to_rg8, plan_web_texture,
};

const CHUNK: u32 = 4096;
const GAME: &str = "arena";
const ORIGIN: &str = "https://play.example";

/// The pointer-store key of the test game.
fn slot() -> (String, String) {
    (GAME.to_owned(), ORIGIN.to_owned())
}

fn pack_bytes(seed: u8) -> Vec<u8> {
    (0..40_960u32)
        .map(|i| (i.wrapping_mul(31) as u8) ^ seed)
        .collect()
}

fn asset(id: &str, range: std::ops::Range<u64>, role: WebAssetRole, deps: &[&str]) -> WebAssetEntry {
    WebAssetEntry {
        id: id.to_owned(),
        pack: "base.fpak".to_owned(),
        offset: range.start,
        len: range.end - range.start,
        role,
        deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        low_variant: None,
    }
}

/// A 40 KiB pack in ten 4 KiB chunks. Startup closure: scene -> ui, collision_a, tex_low, sfx
/// (chunks 0..=2). Cell b: terrain_b -> collision_b (chunks 4, 5). Streamed later: tex_high
/// (chunks 6, 7; low variant tex_low), lod_far (chunk 8), music (chunk 9).
fn plan(generation: u64, build: &str, mode: WebRangeMode, pack: &[u8]) -> WebContentPlan {
    use WebAssetRole::{Audio, Collision, Gameplay, Ui, Visual};
    let mut tex_high = asset("tex_high", 24_576..32_768, Visual, &[]);
    tex_high.low_variant = Some("tex_low".to_owned());
    WebContentPlan {
        game_id: GAME.to_owned(),
        origin: ORIGIN.to_owned(),
        build: build.to_owned(),
        generation,
        base_url: format!("/{build}/packs"),
        range_mode: mode,
        max_in_flight: 4,
        packs: vec![WebChunkIndex::build("base.fpak", pack, CHUNK).expect("the test step succeeds")],
        assets: vec![
            asset(
                "scene",
                0..6000,
                Gameplay,
                &["ui", "collision_a", "tex_low", "sfx"],
            ),
            asset("ui", 6000..7000, Ui, &[]),
            asset("collision_a", 7000..9000, Collision, &[]),
            asset("tex_low", 9000..10_000, Visual, &[]),
            asset("sfx", 10_000..12_000, Audio, &[]),
            asset("collision_b", 16_384..20_480, Collision, &[]),
            asset("terrain_b", 20_480..24_576, Gameplay, &["collision_b"]),
            tex_high,
            asset("lod_far", 32_768..36_864, Visual, &[]),
            asset("music", 36_864..40_960, Audio, &[]),
        ],
        startup: vec!["scene".to_owned()],
        cells: vec![
            WebCellEntry {
                name: "cell_a".to_owned(),
                assets: vec!["scene".to_owned()],
            },
            WebCellEntry {
                name: "cell_b".to_owned(),
                assets: vec!["terrain_b".to_owned()],
            },
        ],
    }
}

/// Serves the pack (range mode) and its chunk files, minus `omit` chunk numbers.
fn serve(io: &mut MemoryWebIo, build: &str, pack: &[u8], omit: &[u32]) {
    let idx = WebChunkIndex::build("base.fpak", pack, CHUNK).expect("the test step succeeds");
    io.serve(format!("/{build}/packs/base.fpak"), pack.to_vec());
    for (i, (name, bytes)) in idx
        .split_chunk_files(pack)
        .expect("the test step succeeds")
        .into_iter()
        .enumerate()
    {
        if !omit.contains(&(i as u32)) {
            io.serve(format!("/{build}/packs/{name}"), bytes.to_vec());
        }
    }
}

fn run(loader: &mut WebAssetLoader, io: &mut MemoryWebIo, steps: usize) {
    for _ in 0..steps {
        loader.step(io);
    }
}

fn slice(pack: &[u8], r: std::ops::Range<usize>) -> Vec<u8> {
    pack[r].to_vec()
}

fn code(phase: &WebLoaderPhase) -> Option<&'static str> {
    match phase {
        WebLoaderPhase::Failed(e) => Some(e.code()),
        _ => None,
    }
}

fn install(
    io: &mut MemoryWebIo,
    generation: u64,
    build: &str,
    pack: &[u8],
    mode: WebRangeMode,
) -> WebAssetLoader {
    let mut l = WebAssetLoader::new(plan(generation, build, mode, pack), io).expect("the test step succeeds");
    run(&mut l, io, 8);
    assert!(l.is_playable(), "{:?}", l.status());
    l
}

// ---- web_assets_playable_closure ----

#[test]
fn web_assets_playable_closure_waits_for_every_closure_chunk() {
    let pack = pack_bytes(1);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[]);
    io.hold_fetches = true;
    let mut l = WebAssetLoader::new(plan(1, "b1", WebRangeMode::Range, &pack), &mut io)
        .expect("the test step succeeds");
    run(&mut l, &mut io, 6);
    assert!(!l.is_playable());
    assert_eq!(l.status().startup_chunks_pending, 3);
    assert_eq!(l.asset_state("scene"), WebAssetState::Pending(2));
    assert!(l.take_verified("scene").is_err());
    io.release();
    run(&mut l, &mut io, 4);
    assert!(l.is_playable());
    for id in ["scene", "ui", "collision_a", "tex_low", "sfx"] {
        assert_eq!(l.asset_state(id), WebAssetState::Ready, "{id}");
    }
    // Nothing outside the closure was fetched.
    assert_eq!(l.asset_state("terrain_b"), WebAssetState::Idle);
    assert_eq!(l.counters().fetches_started, 3);
    assert_eq!(l.counters().verified_bytes, 3 * u64::from(CHUNK));
    assert_eq!(
        l.take_verified("collision_a")
            .expect("the test step succeeds")
            .bytes(),
        slice(&pack, 7000..9000)
    );
    assert_eq!(io.pointers.get(&slot()).map(|p| p.generation), Some(1));
}

#[test]
fn web_assets_playable_closure_missing_dependency_never_becomes_playable() {
    let pack = pack_bytes(2);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    // collision_a's second chunk is missing on the host.
    serve(&mut io, "b1", &pack, &[2]);
    let mut l = WebAssetLoader::new(plan(1, "b1", WebRangeMode::ChunkFiles, &pack), &mut io)
        .expect("the test step succeeds");
    run(&mut l, &mut io, 12);
    assert!(!l.is_playable());
    assert_eq!(code(l.phase()), Some("web_fetch_status"));
    assert!(
        io.pointers.is_empty(),
        "a failed install must not move the pointer"
    );
    assert!(matches!(l.asset_state("collision_a"), WebAssetState::Failed(_)));
}

#[test]
fn web_assets_playable_closure_missing_collision_blocks_cell_entry() {
    let pack = pack_bytes(3);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[4]);
    let mut l = install(&mut io, 1, "b1", &pack, WebRangeMode::ChunkFiles);
    assert_eq!(l.cell_entry("cell_a"), Ok(()));
    let blocked = l.cell_entry("cell_b").expect_err("the case is refused");
    assert_eq!(blocked.code(), "web_cell_blocked");
    l.request(&["terrain_b"], 50).expect("the test step succeeds");
    run(&mut l, &mut io, 8);
    assert_eq!(l.asset_state("terrain_b"), WebAssetState::Ready);
    match l.cell_entry("cell_b") {
        Err(WebAssetError::CellBlocked { missing, .. }) => {
            assert_eq!(missing, vec!["collision_b".to_owned()])
        }
        other => panic!("terrain without collision must not be entered: {other:?}"),
    }
}

/// One scripted streaming session; returns the counters and the IO log after `playable`.
fn streaming_session() -> (regia_asset::web::WebLoadCounters, Vec<String>, Option<String>) {
    let pack = pack_bytes(4);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[]);
    let mut p = plan(1, "b1", WebRangeMode::Range, &pack);
    p.max_in_flight = 2;
    let mut l = WebAssetLoader::new(p, &mut io).expect("the test step succeeds");
    run(&mut l, &mut io, 10);
    assert!(l.is_playable());
    let mark = io.log.len();
    io.hold_fetches = true;
    let lod = l.request(&["lod_far"], 10).expect("the test step succeeds");
    let music = l.request(&["music"], 5).expect("the test step succeeds");
    let high = l.request(&["tex_high"], 200).expect("the test step succeeds");
    l.step(&mut io); // cache reads of tex_high's two chunks
    l.step(&mut io); // misses: the two fetches start and are held
    // Highest priority first: both tex_high chunks occupy the two slots.
    assert_eq!(l.asset_state("tex_high"), WebAssetState::Pending(2));
    l.cancel(music, &mut io); // queued
    l.cancel(high, &mut io); // in flight: aborted
    assert_eq!(io.aborted, 2);
    io.hold_fetches = false;
    io.release();
    run(&mut l, &mut io, 6);
    assert_eq!(l.asset_state("lod_far"), WebAssetState::Ready);
    assert_eq!(l.asset_state("music"), WebAssetState::Idle);
    assert_eq!(l.asset_state("tex_high"), WebAssetState::Idle);
    l.cancel(lod, &mut io);
    assert_eq!(
        l.asset_state("lod_far"),
        WebAssetState::Idle,
        "released chunks leave memory"
    );
    let resolved = l.resolve_visual("tex_high");
    (l.counters().clone(), io.log[mark..].to_vec(), resolved)
}

#[test]
fn web_assets_playable_closure_streams_by_priority_with_deterministic_cancel_counters() {
    let (a, log_a, resolved) = streaming_session();
    let (b, log_b, _) = streaming_session();
    assert_eq!(a, b);
    assert_eq!(log_a, log_b);
    assert_eq!(a.cancelled_queued, 1);
    assert_eq!(a.cancelled_in_flight, 2);
    assert_eq!(a.peak_in_flight, 2);
    // tex_high chunk 6 then 7 were requested first, then lod_far's chunk 8; music never.
    let fetches: Vec<&String> = log_a.iter().filter(|l| l.starts_with("fetch")).collect();
    assert_eq!(fetches[0], "fetch /b1/packs/base.fpak 24576-28672");
    assert_eq!(fetches[1], "fetch /b1/packs/base.fpak 28672-32768");
    assert_eq!(fetches[2], "fetch /b1/packs/base.fpak 32768-36864");
    assert_eq!(fetches.len(), 3);
    assert_eq!(resolved, None, "a cancelled high-detail asset is not shown");
    assert_eq!(
        a.resident_bytes,
        3 * u64::from(CHUNK),
        "only the startup closure stays resident"
    );
}

#[test]
fn web_assets_playable_closure_missing_high_detail_uses_low_variant_and_keeps_visible() {
    let pack = pack_bytes(5);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[7]);
    let mut l = install(&mut io, 1, "b1", &pack, WebRangeMode::ChunkFiles);
    let mut residency = WebResidency::default();
    residency.propose("rock", "tex_low");
    assert!(residency.confirm_upload(
        "rock",
        &l.take_verified("tex_low").expect("the test step succeeds")
    ));
    residency.propose("rock", "tex_high");
    l.request(&["tex_high"], 100).expect("the test step succeeds");
    run(&mut l, &mut io, 8);
    assert!(matches!(l.asset_state("tex_high"), WebAssetState::Failed(_)));
    assert_eq!(l.resolve_visual("tex_high").as_deref(), Some("tex_low"));
    residency.abandon("rock");
    assert_eq!(residency.visible("rock"), Some("tex_low"));
    // A stale verified asset can never replace the pending one.
    residency.propose("rock", "lod_far");
    assert!(!residency.confirm_upload(
        "rock",
        &l.take_verified("tex_low").expect("the test step succeeds")
    ));
    assert_eq!(residency.visible("rock"), Some("tex_low"));
}

#[test]
fn web_assets_playable_closure_status_is_the_agent_payload() {
    // The JSON a browser host answers for `web.content_status` (proposed bridge method): field
    // names, snake_case phase and range mode, stable error codes, and a lossless round trip.
    let pack = pack_bytes(16);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[2]);
    let mut l = WebAssetLoader::new(plan(1, "b1", WebRangeMode::ChunkFiles, &pack), &mut io)
        .expect("the test step succeeds");
    run(&mut l, &mut io, 12);
    let v = serde_json::to_value(l.status()).expect("the status serializes");
    assert_eq!(v["phase"], "failed");
    assert_eq!(v["error"], "web_fetch_status");
    assert_eq!(v["build"], "b1");
    assert_eq!(v["generation"], 1);
    assert_eq!(v["range_mode"], "chunk_files");
    assert!(v["previous"].is_null());
    assert_eq!(
        v["failed"],
        serde_json::json!([["base.fpak", 2, "web_fetch_status"]])
    );
    assert_eq!(v["counters"]["commits"], 0);
    let back: WebAssetStatus = serde_json::from_value(v).expect("the status deserializes");
    assert_eq!(back, l.status());

    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[]);
    let l = install(&mut io, 1, "b1", &pack, WebRangeMode::Range);
    let v = serde_json::to_value(l.status()).expect("the status serializes");
    assert_eq!(v["phase"], "playable");
    assert!(v["error"].is_null());
    assert_eq!(v["range_mode"], "range");
    assert_eq!(v["startup_chunks_pending"], 0);
    assert_eq!(v["startup_bytes"], 3 * u64::from(CHUNK));
    assert_eq!(v["counters"]["commits"], 1);
    assert_eq!(v["failed"], serde_json::json!([]));
}

// ---- web_assets_verify_before_decode ----

#[test]
fn web_assets_verify_before_decode_corrupt_body_is_refetched_once_then_refused() {
    let pack = pack_bytes(6);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[]);
    io.corrupt_fetches.insert("/b1/packs/base.fpak.c00001".into(), 1);
    let mut l = install(&mut io, 1, "b1", &pack, WebRangeMode::ChunkFiles);
    assert_eq!(l.counters().hash_mismatches, 1);
    assert_eq!(l.counters().fetch_retries, 1);
    assert_eq!(
        l.take_verified("ui").expect("the test step succeeds").bytes(),
        slice(&pack, 6000..7000)
    );

    io.corrupt_fetches.insert("/b1/packs/base.fpak.c00009".into(), 2);
    l.request(&["music"], 1).expect("the test step succeeds");
    run(&mut l, &mut io, 8);
    let err = l.take_verified("music").expect_err("the case is refused");
    assert_eq!(err.code(), "web_chunk_hash_mismatch");
    assert_eq!(l.counters().hash_mismatches, 3);
    assert_eq!(
        l.status().failed,
        vec![("base.fpak".to_owned(), 9, "web_chunk_hash_mismatch".to_owned())]
    );
}

#[test]
fn web_assets_verify_before_decode_size_caps_hold_for_range_and_chunked_servers() {
    // Range server, chunked (no Content-Length) bodies with unannounced trailing bytes.
    let pack = pack_bytes(7);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[]);
    io.piece = 1024;
    io.no_content_length = true;
    io.trailing_garbage.insert("/b1/packs/base.fpak".into(), 1 << 20);
    let mut l = WebAssetLoader::new(plan(1, "b1", WebRangeMode::Range, &pack), &mut io)
        .expect("the test step succeeds");
    run(&mut l, &mut io, 8);
    assert_eq!(code(l.phase()), Some("web_response_too_large"));
    assert_eq!(l.counters().oversize_aborts, 3);
    // Each transfer stopped within one piece of its chunk cap.
    assert!(
        io.bytes_served <= 3 * u64::from(CHUNK + 1024),
        "{}",
        io.bytes_served
    );

    // No-range host serving an oversized chunk file that announces its length.
    let mut io = MemoryWebIo::new(MemoryServerMode::IgnoresRange);
    serve(&mut io, "b1", &pack, &[]);
    io.serve("/b1/packs/base.fpak.c00000", vec![0u8; 2 * CHUNK as usize]);
    let mut l = WebAssetLoader::new(plan(1, "b1", WebRangeMode::ChunkFiles, &pack), &mut io)
        .expect("the test step succeeds");
    run(&mut l, &mut io, 8);
    assert_eq!(code(l.phase()), Some("web_response_too_large"));
    assert!(
        io.log
            .iter()
            .all(|e| !e.starts_with("put") || !e.ends_with("c00000"))
    );
}

#[test]
fn web_assets_verify_before_decode_server_ignoring_range_never_downloads_the_pack() {
    let pack = pack_bytes(8);
    let mut io = MemoryWebIo::new(MemoryServerMode::IgnoresRange);
    serve(&mut io, "b1", &pack, &[]);
    io.piece = 1024;
    let mut l = WebAssetLoader::new(plan(1, "b1", WebRangeMode::Range, &pack), &mut io)
        .expect("the test step succeeds");
    run(&mut l, &mut io, 10);
    assert!(l.is_playable(), "{:?}", l.status());
    assert_eq!(l.range_mode(), WebRangeMode::ChunkFiles);
    assert_eq!(l.counters().range_ignored, 1);
    // The 200 response was aborted at its head; only the three chunk files were transferred.
    assert_eq!(io.bytes_served, 3 * u64::from(CHUNK));
}

#[test]
fn web_assets_verify_before_decode_damaged_cache_entry_never_reaches_the_decoder() {
    let pack = pack_bytes(9);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[]);
    drop(install(&mut io, 1, "b1", &pack, WebRangeMode::Range));
    let key = cache_key(GAME, ORIGIN, 1, "b1", "base.fpak.c00000").request_path();
    assert!(io.damage_cache_entry(&key));

    // Online: the damaged entry is evicted and fetched once more.
    let mut l = WebAssetLoader::new(plan(1, "b1", WebRangeMode::Range, &pack), &mut io)
        .expect("the test step succeeds");
    run(&mut l, &mut io, 8);
    assert!(l.is_playable());
    assert_eq!(l.counters().cache_evictions, 1);
    assert_eq!(l.counters().bytes_fetched, u64::from(CHUNK));
    assert_eq!(l.counters().bytes_from_cache, 2 * u64::from(CHUNK));
    assert_eq!(
        l.take_verified("scene").expect("the test step succeeds").bytes(),
        slice(&pack, 0..6000)
    );
    assert_eq!(
        io.cache.get(&key).map(Vec::as_slice),
        Some(&pack[..CHUNK as usize])
    );

    // Offline: the damaged entry is an explicit offline miss, never the damaged bytes.
    assert!(io.damage_cache_entry(&key));
    io.offline = true;
    let mut l = WebAssetLoader::new(plan(1, "b1", WebRangeMode::Range, &pack), &mut io)
        .expect("the test step succeeds");
    run(&mut l, &mut io, 8);
    assert_eq!(code(l.phase()), Some("web_offline_miss"));
    assert!(l.take_verified("scene").is_err());
    assert_eq!(l.counters().cache_evictions, 1);
}

#[test]
fn web_assets_verify_before_decode_cache_heads_and_read_errors_are_not_damage() {
    let pack = pack_bytes(14);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[]);
    drop(install(&mut io, 1, "b1", &pack, WebRangeMode::Range));

    // A host that forwards the cached Response's 2xx head first: still a cache hit.
    io.cache_heads = true;
    let mut l = WebAssetLoader::new(plan(1, "b1", WebRangeMode::Range, &pack), &mut io)
        .expect("the test step succeeds");
    run(&mut l, &mut io, 8);
    assert!(l.is_playable(), "{:?}", l.status());
    assert_eq!(l.counters().cache_misses, 0);
    assert_eq!(l.counters().bytes_fetched, 0);
    assert_eq!(l.counters().bytes_from_cache, 3 * u64::from(CHUNK));
    assert_eq!(io.open_ops(), 0);

    // A storage read error is a miss, not damage: fetched once from the network, nothing evicted.
    io.cache_heads = false;
    io.cache_read_errors
        .insert(cache_key(GAME, ORIGIN, 1, "b1", "base.fpak.c00001").request_path());
    let mut l = WebAssetLoader::new(plan(1, "b1", WebRangeMode::Range, &pack), &mut io)
        .expect("the test step succeeds");
    run(&mut l, &mut io, 8);
    assert!(l.is_playable(), "{:?}", l.status());
    assert_eq!(l.counters().cache_misses, 1);
    assert_eq!(l.counters().cache_evictions, 0);
    assert_eq!(l.counters().bytes_fetched, u64::from(CHUNK));
    assert_eq!(
        l.take_verified("scene").expect("the test step succeeds").bytes(),
        slice(&pack, 0..6000)
    );
    assert_eq!(io.open_ops(), 0);
}

#[test]
fn web_assets_verify_before_decode_every_operation_ends_or_is_aborted() {
    let pack = pack_bytes(15);
    // Oversized chunked bodies (aborted mid-body), a server ignoring Range (aborted at the head),
    // a missing chunk file (404, aborted at the head) and offline: the loader leaves no browser
    // operation open, so no fetch keeps downloading in the background.
    let mut scenarios: Vec<(&str, MemoryWebIo, WebRangeMode)> = Vec::new();
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[]);
    io.piece = 1024;
    io.no_content_length = true;
    io.trailing_garbage.insert("/b1/packs/base.fpak".into(), 1 << 16);
    scenarios.push(("oversize", io, WebRangeMode::Range));
    let mut io = MemoryWebIo::new(MemoryServerMode::IgnoresRange);
    serve(&mut io, "b1", &pack, &[]);
    io.piece = 1024;
    scenarios.push(("range ignored", io, WebRangeMode::Range));
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[1]);
    scenarios.push(("missing chunk", io, WebRangeMode::ChunkFiles));
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[]);
    io.offline = true;
    scenarios.push(("offline", io, WebRangeMode::Range));
    for (name, mut io, mode) in scenarios {
        let mut l = WebAssetLoader::new(plan(1, "b1", mode, &pack), &mut io).expect("the test step succeeds");
        run(&mut l, &mut io, 12);
        assert_eq!(io.open_ops(), 0, "{name}: {:?}", l.status());
    }

    // In-flight cancellation aborts the held fetches; the rest completes.
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[]);
    let mut l = install(&mut io, 1, "b1", &pack, WebRangeMode::Range);
    io.hold_fetches = true;
    let high = l.request(&["tex_high"], 200).expect("the test step succeeds");
    run(&mut l, &mut io, 2);
    assert_eq!(io.open_ops(), 2, "both tex_high fetches are held");
    l.cancel(high, &mut io);
    assert_eq!(io.open_ops(), 0);
}

#[test]
fn web_assets_verify_before_decode_stale_generations_cannot_install() {
    let pack = pack_bytes(10);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b2", &pack, &[]);
    serve(&mut io, "b1", &pack, &[]);
    drop(install(&mut io, 2, "b2", &pack, WebRangeMode::Range));
    let mut old = WebAssetLoader::new(plan(1, "b1", WebRangeMode::Range, &pack), &mut io)
        .expect("the test step succeeds");
    run(&mut old, &mut io, 4);
    assert_eq!(code(old.phase()), Some("web_generation_stale"));
    assert_eq!(old.counters().fetches_started, 0);

    // Another tab installs generation 4 while generation 3 is still staging.
    serve(&mut io, "b3", &pack, &[]);
    io.hold_fetches = true;
    let mut g3 = WebAssetLoader::new(plan(3, "b3", WebRangeMode::Range, &pack), &mut io)
        .expect("the test step succeeds");
    run(&mut g3, &mut io, 3);
    let newer = WebPointer {
        generation: 4,
        build: "b4".to_owned(),
    };
    io.pointers.insert(slot(), newer.clone());
    io.release();
    run(&mut g3, &mut io, 6);
    assert_eq!(code(g3.phase()), Some("web_generation_stale"));
    assert_eq!(io.pointers.get(&slot()), Some(&newer));
}

// ---- web_cache_update_is_transactional ----

/// Two tabs of one page install at the same moment: both read the pointer, then the other tab moves
/// it while this one is still fetching.
#[test]
fn web_cache_update_is_transactional_tabs_racing_to_install_agree() {
    let pack = pack_bytes(11);
    let race = |other: WebPointer| {
        let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
        serve(&mut io, "b2", &pack, &[]);
        io.hold_fetches = true;
        let mut tab = WebAssetLoader::new(plan(2, "b2", WebRangeMode::Range, &pack), &mut io)
            .expect("the test step succeeds");
        run(&mut tab, &mut io, 3);
        io.pointers.insert(slot(), other);
        io.release();
        run(&mut tab, &mut io, 12);
        (tab, io)
    };
    let pointer = |generation, build: &str| WebPointer {
        generation,
        build: build.to_owned(),
    };
    // The other tab installed this very generation: it is installed for this tab too.
    let (tab, io) = race(pointer(2, "b2"));
    assert!(tab.is_playable(), "{:?}", tab.status());
    assert_eq!(tab.counters().commits, 0);
    assert_eq!(io.pointers.get(&slot()), Some(&pointer(2, "b2")));
    // An older generation got in between: the newer one still replaces it.
    let (tab, io) = race(pointer(1, "b1"));
    assert!(tab.is_playable(), "{:?}", tab.status());
    assert_eq!(tab.previous_generation(), Some(&pointer(1, "b1")));
    assert_eq!(io.pointers.get(&slot()), Some(&pointer(2, "b2")));
    // A newer one, or another build of the same generation, stays.
    for other in [pointer(3, "b3"), pointer(2, "other")] {
        let (tab, io) = race(other.clone());
        assert_eq!(code(tab.phase()), Some("web_generation_stale"));
        assert_eq!(io.pointers.get(&slot()), Some(&other));
    }
}

#[test]
fn web_cache_update_is_transactional_failed_generation_keeps_the_old_one_playable() {
    let old_pack = pack_bytes(11);
    let new_pack = pack_bytes(12);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &old_pack, &[]);
    serve(&mut io, "b2", &new_pack, &[]);
    drop(install(&mut io, 1, "b1", &old_pack, WebRangeMode::ChunkFiles));
    io.corrupt_fetches.insert("/b2/packs/base.fpak.c00001".into(), 2);
    let mut update = WebAssetLoader::new(plan(2, "b2", WebRangeMode::ChunkFiles, &new_pack), &mut io)
        .expect("the test step succeeds");
    run(&mut update, &mut io, 10);
    assert_eq!(code(update.phase()), Some("web_chunk_hash_mismatch"));
    let installed = WebPointer {
        generation: 1,
        build: "b1".to_owned(),
    };
    assert_eq!(update.previous_generation(), Some(&installed));
    assert_eq!(io.pointers.get(&slot()), Some(&installed));

    // The old generation boots offline entirely from its untouched cache entries.
    io.offline = true;
    let mut again = WebAssetLoader::new(plan(1, "b1", WebRangeMode::ChunkFiles, &old_pack), &mut io)
        .expect("the test step succeeds");
    run(&mut again, &mut io, 8);
    assert!(again.is_playable());
    assert_eq!(again.counters().bytes_fetched, 0);
    assert_eq!(again.counters().bytes_from_cache, 3 * u64::from(CHUNK));
    assert_eq!(
        again.counters().commits,
        0,
        "an installed generation is not re-committed"
    );
    assert_eq!(
        again
            .take_verified("scene")
            .expect("the test step succeeds")
            .bytes(),
        slice(&old_pack, 0..6000)
    );
}

#[test]
fn web_cache_update_is_transactional_quota_failure_does_not_install() {
    let pack = pack_bytes(13);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[]);
    io.fail_puts = true;
    let mut l = WebAssetLoader::new(plan(1, "b1", WebRangeMode::Range, &pack), &mut io)
        .expect("the test step succeeds");
    run(&mut l, &mut io, 8);
    assert_eq!(code(l.phase()), Some("web_storage_failed"));
    assert_eq!(l.counters().cache_put_failures, 3);
    assert!(io.pointers.is_empty());
}

#[test]
fn web_cache_update_is_transactional_offline_miss_is_explicit() {
    let pack = pack_bytes(14);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[]);
    io.offline = true;
    let mut l = WebAssetLoader::new(plan(1, "b1", WebRangeMode::Range, &pack), &mut io)
        .expect("the test step succeeds");
    run(&mut l, &mut io, 8);
    assert_eq!(code(l.phase()), Some("web_offline_miss"));
    assert_eq!(l.counters().offline_misses, 3);
    assert_eq!(l.counters().fetch_retries, 0, "offline is not retried");
    assert_eq!(l.status().error.as_deref(), Some("web_offline_miss"));
}

#[test]
fn web_cache_update_is_transactional_streaming_offline_miss_recovers_when_requested_again() {
    let pack = pack_bytes(16);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[]);
    let mut l = install(&mut io, 1, "b1", &pack, WebRangeMode::Range);
    io.offline = true;
    let first = l.request(&["music"], 1).expect("the test step succeeds");
    run(&mut l, &mut io, 4);
    match l.asset_state("music") {
        WebAssetState::Failed(e) => assert_eq!(e.code(), "web_offline_miss"),
        other => panic!("{other:?}"),
    }
    assert!(
        l.is_playable(),
        "a streaming miss does not undo the installed generation"
    );
    io.offline = false;
    l.cancel(first, &mut io);
    let again = l.request(&["music"], 1).expect("the test step succeeds");
    run(&mut l, &mut io, 4);
    assert_eq!(l.asset_state("music"), WebAssetState::Ready);
    assert_eq!(
        l.take_verified("music").expect("the test step succeeds").bytes(),
        slice(&pack, 36_864..40_960)
    );
    l.cancel(again, &mut io);
    assert_eq!(l.counters().resident_bytes, 3 * u64::from(CHUNK));
}

#[test]
fn web_cache_update_is_transactional_rejects_traversal_in_the_plan() {
    let pack = pack_bytes(15);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    let mut p = plan(1, "b1", WebRangeMode::Range, &pack);
    p.base_url = "/b1/../../secret".to_owned();
    assert_eq!(
        WebAssetLoader::new(p, &mut io)
            .expect_err("the case is refused")
            .code(),
        "web_plan_invalid"
    );
    let mut p = plan(1, "b1", WebRangeMode::Range, &pack);
    p.base_url = "https://other.example/packs".to_owned();
    assert_eq!(
        WebAssetLoader::new(p, &mut io)
            .expect_err("the case is refused")
            .code(),
        "web_plan_invalid"
    );
    let mut p = plan(1, "b1", WebRangeMode::Range, &pack);
    p.assets[0].len = 1 << 20;
    assert_eq!(
        WebAssetLoader::new(p, &mut io)
            .expect_err("the case is refused")
            .code(),
        "web_plan_invalid"
    );
    assert!(io.log.is_empty(), "an invalid plan starts no browser operation");
}

/// A newer generation that reuses the installed build string must not write, read or delete
/// the installed generation's cache entries.
#[test]
fn web_cache_update_is_transactional_same_build_newer_generation_keeps_the_installed_entries() {
    let old_pack = pack_bytes(21);
    let new_pack = pack_bytes(22);
    assert_ne!(
        cache_key(GAME, ORIGIN, 1, "abc", "base.fpak.c00000").request_path(),
        cache_key(GAME, ORIGIN, 2, "abc", "base.fpak.c00000").request_path(),
        "the generation is part of the cache key"
    );
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "abc", &old_pack, &[]);
    drop(install(&mut io, 1, "abc", &old_pack, WebRangeMode::ChunkFiles));

    // Generation 2 keeps the build string "abc" but ships other bytes from another directory;
    // its chunk 1 arrives corrupt twice, so the install fails after chunks 0 and 2 verified.
    let mut update_plan = plan(2, "abc", WebRangeMode::ChunkFiles, &new_pack);
    update_plan.base_url = "/abc-g2/packs".to_owned();
    let idx = WebChunkIndex::build("base.fpak", &new_pack, CHUNK).expect("the test step succeeds");
    for (name, bytes) in idx.split_chunk_files(&new_pack).expect("the test step succeeds") {
        io.serve(format!("/abc-g2/packs/{name}"), bytes.to_vec());
    }
    io.corrupt_fetches
        .insert("/abc-g2/packs/base.fpak.c00001".into(), 2);
    let mut update = WebAssetLoader::new(update_plan, &mut io).expect("the test step succeeds");
    run(&mut update, &mut io, 10);
    assert_eq!(code(update.phase()), Some("web_chunk_hash_mismatch"));
    let installed = WebPointer {
        generation: 1,
        build: "abc".to_owned(),
    };
    assert_eq!(io.pointers.get(&slot()), Some(&installed));

    // Generation 1 still boots offline from its own, untouched entries.
    io.offline = true;
    let mut again = WebAssetLoader::new(plan(1, "abc", WebRangeMode::ChunkFiles, &old_pack), &mut io)
        .expect("the test step succeeds");
    run(&mut again, &mut io, 8);
    assert!(again.is_playable(), "{:?}", again.status());
    assert_eq!(again.counters().bytes_fetched, 0);
    assert_eq!(again.counters().cache_evictions, 0);
    assert_eq!(again.counters().bytes_from_cache, 3 * u64::from(CHUNK));
    assert_eq!(
        again
            .take_verified("scene")
            .expect("the test step succeeds")
            .bytes(),
        slice(&old_pack, 0..6000)
    );
}

/// A startup closure that covers no chunk would commit the pointer with nothing cached and
/// retire the offline fallback, so it is an invalid plan.
#[test]
fn web_cache_update_is_transactional_refuses_a_startup_closure_without_chunks() {
    let pack = pack_bytes(23);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut io, "b1", &pack, &[]);
    drop(install(&mut io, 1, "b1", &pack, WebRangeMode::Range));
    let ops_before = io.log.len();

    let mut empty = plan(2, "b2", WebRangeMode::Range, &pack);
    empty.startup.clear();
    assert_eq!(
        WebAssetLoader::new(empty, &mut io)
            .expect_err("an empty startup closure is refused")
            .code(),
        "web_plan_invalid"
    );

    let mut zero_len = plan(2, "b2", WebRangeMode::Range, &pack);
    zero_len
        .assets
        .push(asset("empty_a", 0..0, WebAssetRole::Ui, &["empty_b"]));
    zero_len
        .assets
        .push(asset("empty_b", 4096..4096, WebAssetRole::Ui, &[]));
    zero_len.startup = vec!["empty_a".to_owned()];
    assert_eq!(
        WebAssetLoader::new(zero_len, &mut io)
            .expect_err("a closure of zero-length assets is refused")
            .code(),
        "web_plan_invalid"
    );

    assert_eq!(
        io.log.len(),
        ops_before,
        "a refused plan starts no browser operation"
    );
    assert_eq!(
        io.pointers.get(&slot()),
        Some(&WebPointer {
            generation: 1,
            build: "b1".to_owned(),
        })
    );
}

// ---- web_texture_formats_preserve_semantics ----

/// A minimal KTX2: `format` (None = VK_FORMAT_UNDEFINED with the DFD color model of a Basis
/// payload), `levels` levels of the given byte lengths.
fn ktx2_blob(
    format: Option<ktx2::Format>,
    basis: Option<(ktx2::ColorModel, bool)>,
    w: u32,
    h: u32,
    levels: &[usize],
) -> Vec<u8> {
    let dfd_format = format.unwrap_or(ktx2::Format::R8G8B8A8_UNORM);
    let (mut basic, type_size) = ktx2::dfd::Basic::from_format(dfd_format).expect("the test step succeeds");
    let mut scheme = None;
    if let Some((model, srgb)) = basis {
        basic.color_model = Some(model);
        basic.transfer_function = Some(if srgb {
            ktx2::TransferFunction::SRGB
        } else {
            ktx2::TransferFunction::Linear
        });
        if model == ktx2::ColorModel::ETC1S {
            scheme = Some(ktx2::SupercompressionScheme::BasisLZ);
        }
    }
    let body = ktx2::dfd::Block::Basic(basic).to_vec();
    let dfd_len = 4 + body.len() as u32;
    let level_index = ktx2::Header::LENGTH + levels.len() * ktx2::LevelIndex::LENGTH;
    let data_start = (level_index + dfd_len as usize).next_multiple_of(16);
    let mut offset = data_start as u64;
    let mut index = Vec::new();
    for &len in levels {
        index.push(ktx2::LevelIndex {
            byte_offset: offset,
            byte_length: len as u64,
            uncompressed_byte_length: if scheme.is_some() { 0 } else { len as u64 },
        });
        offset += len as u64;
    }
    let header = ktx2::Header {
        format,
        type_size: if format.is_none() { 1 } else { type_size },
        pixel_width: w,
        pixel_height: h,
        pixel_depth: 0,
        layer_count: 0,
        face_count: 1,
        level_count: levels.len() as u32,
        supercompression_scheme: scheme,
        index: ktx2::Index {
            dfd_byte_offset: level_index as u32,
            dfd_byte_length: dfd_len,
            kvd_byte_offset: (level_index + dfd_len as usize) as u32,
            kvd_byte_length: 0,
            sgd_byte_offset: 0,
            sgd_byte_length: 0,
        },
    };
    let mut out = header.as_bytes().to_vec();
    for l in &index {
        out.extend_from_slice(&l.as_bytes());
    }
    out.extend_from_slice(&dfd_len.to_le_bytes());
    out.extend_from_slice(&body);
    out.resize(data_start, 0);
    for &len in levels {
        out.extend(std::iter::repeat_n(0x11, len));
    }
    out
}

#[test]
fn web_texture_formats_preserve_semantics_inspects_basis_and_precooked_variants() {
    let etc1s = inspect_ktx2(&ktx2_blob(
        None,
        Some((ktx2::ColorModel::ETC1S, true)),
        256,
        128,
        &[300, 100, 40],
    ))
    .expect("the test step succeeds");
    assert_eq!(etc1s.encoding, WebTextureEncoding::Etc1s);
    assert!(etc1s.srgb);
    assert_eq!((etc1s.width, etc1s.height, etc1s.levels), (256, 128, 3));
    let uastc = inspect_ktx2(&ktx2_blob(
        None,
        Some((ktx2::ColorModel::UASTC, false)),
        64,
        64,
        &[4096],
    ))
    .expect("the test step succeeds");
    assert_eq!(uastc.encoding, WebTextureEncoding::Uastc);
    assert!(!uastc.srgb);
    let bc7 = inspect_ktx2(&ktx2_blob(
        Some(ktx2::Format::BC7_SRGB_BLOCK),
        None,
        8,
        8,
        &[64, 16, 16, 16],
    ))
    .expect("the test step succeeds");
    assert_eq!(
        (bc7.encoding, bc7.srgb, bc7.levels),
        (WebTextureEncoding::Bc(BcnKind::Bc7), true, 4)
    );
    let bc2 = inspect_ktx2(&ktx2_blob(
        Some(ktx2::Format::BC2_SRGB_BLOCK),
        None,
        8,
        8,
        &[64, 16],
    ))
    .expect("the test step succeeds");
    assert_eq!(
        (bc2.encoding, bc2.srgb, bc2.levels),
        (WebTextureEncoding::Bc(BcnKind::Bc2), true, 2)
    );
    let bc5 = inspect_ktx2(&ktx2_blob(Some(ktx2::Format::BC5_UNORM_BLOCK), None, 4, 4, &[16]))
        .expect("the test step succeeds");
    assert_eq!(
        (bc5.encoding, bc5.srgb),
        (WebTextureEncoding::Bc(BcnKind::Bc5), false)
    );
    let astc = inspect_ktx2(&ktx2_blob(
        Some(ktx2::Format::ASTC_6x6_SRGB_BLOCK),
        None,
        12,
        12,
        &[64],
    ))
    .expect("the test step succeeds");
    assert_eq!(
        astc.encoding,
        WebTextureEncoding::Astc {
            block_w: 6,
            block_h: 6
        }
    );
    assert!(astc.srgb);
    let eac = inspect_ktx2(&ktx2_blob(
        Some(ktx2::Format::EAC_R11G11_UNORM_BLOCK),
        None,
        4,
        4,
        &[16],
    ))
    .expect("the test step succeeds");
    assert_eq!(eac.encoding, WebTextureEncoding::Etc2(Etc2Format::Rg11));
    let bc6 = ktx2_blob(Some(ktx2::Format::BC6H_UFLOAT_BLOCK), None, 4, 4, &[16]);
    assert_eq!(
        inspect_ktx2(&bc6).expect_err("the case is refused").code(),
        "web_texture_unsupported"
    );
}

fn info(encoding: WebTextureEncoding, size: u32, levels: u32, srgb: bool) -> WebTextureInfo {
    WebTextureInfo {
        encoding,
        width: size,
        height: size,
        levels,
        srgb,
        layers: 1,
        faces: 1,
    }
}

#[test]
fn web_texture_formats_preserve_semantics_selects_from_advertised_formats() {
    let bc7 = info(WebTextureEncoding::Bc(BcnKind::Bc7), 256, 9, true);
    let etc2 = info(WebTextureEncoding::Etc2(Etc2Format::Rgba8), 256, 9, true);
    let basis = info(WebTextureEncoding::Etc1s, 256, 9, true);
    let variants = [basis, bc7, etc2];
    let big = 64 << 20;
    // Desktop WebGPU with BC: native BC7, sRGB kept, full chain.
    let caps = WebGpuTextureCaps {
        bc: true,
        ..Default::default()
    };
    let p = plan_web_texture(&variants, WebTextureUsage::Color, caps, big).expect("the test step succeeds");
    assert_eq!(
        (p.variant, p.decode, p.srgb, p.first_level, p.levels),
        (1, WebTextureDecode::Upload, true, 0, 9)
    );
    assert_eq!(
        p.target,
        WebTextureTarget::Native(WebTextureEncoding::Bc(BcnKind::Bc7))
    );
    // A device advertising ETC2 only gets the ETC2 variant natively.
    let caps = WebGpuTextureCaps {
        etc2: true,
        ..Default::default()
    };
    let p = plan_web_texture(&variants, WebTextureUsage::Color, caps, big).expect("the test step succeeds");
    assert_eq!((p.variant, p.decode), (2, WebTextureDecode::Upload));
    // WebGL2 without compressed formats: the Basis variant is skipped (no transcoder), BC7 is
    // CPU-decoded to sRGB RGBA8 with every mip, and the RGBA expansion is what is charged.
    let p = plan_web_texture(
        &variants,
        WebTextureUsage::Color,
        WebGpuTextureCaps::default(),
        big,
    )
    .expect("the test step succeeds");
    assert_eq!(p.variant, 1);
    assert_eq!(p.decode, WebTextureDecode::CpuDecode);
    assert_eq!(p.target, WebTextureTarget::Rgba8 { srgb: true });
    assert_eq!(p.levels, 9);
    let rgba_chain: u64 = (0..9).map(|l| u64::from((256u32 >> l).max(1)).pow(2) * 4).sum();
    assert_eq!(p.gpu_bytes, rgba_chain);
    assert_eq!(p.staging_bytes, 256 * 256 + 256 * 256 * 4);
    // Only Basis payloads: refused with the explicit gap code.
    let err = plan_web_texture(&[basis], WebTextureUsage::Color, caps, big).expect_err("the case is refused");
    assert_eq!(err.code(), "web_basis_unavailable");
}

#[test]
fn web_texture_formats_preserve_semantics_keeps_normal_maps_linear_and_two_channel() {
    let bc5 = info(WebTextureEncoding::Bc(BcnKind::Bc5), 128, 8, false);
    let rg = WebGpuTextureCaps {
        rg8: true,
        ..Default::default()
    };
    let p = plan_web_texture(&[bc5], WebTextureUsage::Normal, rg, 64 << 20).expect("the test step succeeds");
    assert_eq!((p.target, p.srgb, p.levels), (WebTextureTarget::Rg8, false, 8));
    let p = plan_web_texture(
        &[bc5],
        WebTextureUsage::Normal,
        WebGpuTextureCaps::default(),
        64 << 20,
    )
    .expect("the test step succeeds");
    assert_eq!(p.target, WebTextureTarget::Rgba8 { srgb: false });
    // An sRGB-encoded variant would change a normal map's meaning: refused, not converted.
    let srgb = info(WebTextureEncoding::Bc(BcnKind::Bc7), 128, 8, true);
    let err =
        plan_web_texture(&[srgb], WebTextureUsage::Normal, rg, 64 << 20).expect_err("the case is refused");
    assert_eq!(err.code(), "web_texture_unsupported");
    let err =
        plan_web_texture(&[srgb], WebTextureUsage::Data, rg, 64 << 20).expect_err("the case is refused");
    assert_eq!(err.code(), "web_texture_unsupported");
}

#[test]
fn web_texture_formats_preserve_semantics_drops_top_mips_or_refuses_before_allocation() {
    let bc7 = info(WebTextureEncoding::Bc(BcnKind::Bc7), 1024, 11, true);
    let p = plan_web_texture(
        &[bc7],
        WebTextureUsage::Color,
        WebGpuTextureCaps::default(),
        2 << 20,
    )
    .expect("the test step succeeds");
    assert_eq!(p.first_level, 2);
    assert_eq!(p.levels, 9, "the rest of the chain is kept");
    assert_eq!((p.width, p.height), (256, 256));
    assert!(p.gpu_bytes + p.staging_bytes <= 2 << 20);
    let err = plan_web_texture(&[bc7], WebTextureUsage::Color, WebGpuTextureCaps::default(), 16)
        .expect_err("the case is refused");
    assert_eq!(err.code(), "web_texture_over_budget");
    match err {
        WebAssetError::TextureOverBudget { need, budget } => assert!(need > budget),
        other => panic!("{other:?}"),
    }
}

#[test]
fn web_texture_formats_preserve_semantics_cpu_fallback_decodes_verified_bytes() {
    // One BC1 block: both endpoints pure red (RGB565 0xF800), all indices 0.
    let block = [0x00, 0xF8, 0x00, 0xF8, 0, 0, 0, 0];
    let rgba = decode_level_to_rgba8(WebTextureEncoding::Bc(BcnKind::Bc1), true, 4, 4, &block)
        .expect("the test step succeeds");
    assert_eq!(rgba.len(), 64);
    assert!(rgba.as_chunks::<4>().0.iter().all(|t| *t == [255, 0, 0, 255]));
    assert_eq!(
        decode_level_to_rgba8(WebTextureEncoding::Bc(BcnKind::Bc1), true, 8, 8, &block)
            .expect_err("the case is refused")
            .code(),
        "web_texture_unsupported"
    );
    assert!(decode_level_to_rgba8(WebTextureEncoding::Etc1s, true, 4, 4, &block).is_err());
}

#[test]
fn web_cache_update_is_transactional_rejects_origin_prefix_spoof_and_scheme_urls() {
    let pack = pack_bytes(17);
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    for bad_base in [
        "https://play.example.evil.com/packs",
        "https://play.example:8443/packs",
        "https://play.example@evil.example.com/packs",
        "javascript:alert(1)",
        "data:text/plain,abc",
        "/b1/packs?x=1",
        "/b1/packs#frag",
        "/b1\\packs",
        // Fetch decodes percent-encoded dot segments as `..`.
        "https://play.example/%2e%2e/admin",
        "/b1/.%2e/admin",
        "/%2E%2E/admin",
    ] {
        let mut p = plan(1, "b1", WebRangeMode::Range, &pack);
        p.base_url = bad_base.to_owned();
        assert_eq!(
            WebAssetLoader::new(p, &mut io)
                .expect_err("hostile base_url must be refused")
                .code(),
            "web_plan_invalid",
            "expected refusal for base_url {bad_base:?}"
        );
    }
    let mut self_low = plan(1, "b1", WebRangeMode::Range, &pack);
    self_low.assets[3].low_variant = Some("tex_low".to_owned());
    assert_eq!(
        WebAssetLoader::new(self_low, &mut io)
            .expect_err("self-referential low_variant must be refused")
            .code(),
        "web_plan_invalid"
    );
    // The origin itself must be a serialized origin (scheme://host[:port]): a path, userinfo or
    // escape in it would carry the same walk past the base_url check.
    for bad_origin in [
        "https://play.example/%2e%2e",
        "https://play.example/b1",
        "https://user@play.example",
        "play.example",
    ] {
        let mut p = plan(1, "b1", WebRangeMode::Range, &pack);
        p.origin = bad_origin.to_owned();
        p.base_url = format!("{bad_origin}/admin");
        assert_eq!(
            WebAssetLoader::new(p, &mut io)
                .expect_err("a non-origin must be refused")
                .code(),
            "web_plan_invalid",
            "expected refusal for origin {bad_origin:?}"
        );
    }
    assert!(io.log.is_empty(), "rejected plans start no IO");

    // Legitimate same-origin URLs remain accepted.
    for good_base in ["https://play.example/b1/packs", "https://play.example"] {
        let mut p = plan(1, "b1", WebRangeMode::Range, &pack);
        p.base_url = good_base.to_owned();
        p.validate().expect("same-origin base_url is valid");
    }
}

struct HeldUrlIo {
    inner: MemoryWebIo,
    hold_suffixes: Vec<String>,
    held_ids: std::collections::BTreeSet<WebIoId>,
}

impl WebIo for HeldUrlIo {
    fn start(&mut self, op: WebIoOp) -> WebIoId {
        let hold = match &op {
            WebIoOp::Fetch { url, .. } => self.hold_suffixes.iter().any(|s| url.ends_with(s)),
            _ => false,
        };
        let id = self.inner.start(op);
        if hold {
            self.held_ids.insert(id);
        }
        id
    }

    fn poll(&mut self, id: WebIoId) -> WebIoEvent {
        if self.held_ids.contains(&id) {
            return WebIoEvent::Pending;
        }
        self.inner.poll(id)
    }

    fn abort(&mut self, id: WebIoId) {
        self.held_ids.remove(&id);
        self.inner.abort(id);
    }
}

#[test]
fn web_assets_verify_before_decode_failed_startup_aborts_remaining_in_flight_ops() {
    let pack = pack_bytes(18);
    let mut inner = MemoryWebIo::new(MemoryServerMode::Ranges);
    // Chunk 2 is missing (404); chunks 0 and 1 stay held in flight.
    serve(&mut inner, "b1", &pack, &[2]);
    let mut io = HeldUrlIo {
        inner,
        hold_suffixes: vec![".c00000".to_owned(), ".c00001".to_owned()],
        held_ids: std::collections::BTreeSet::new(),
    };
    let mut l =
        WebAssetLoader::new(plan(1, "b1", WebRangeMode::ChunkFiles, &pack), &mut io).expect("valid plan");
    for _ in 0..4 {
        l.step(&mut io);
    }
    assert_eq!(code(l.phase()), Some("web_fetch_status"));
    assert_eq!(
        io.inner.open_ops(),
        0,
        "failing startup must abort all remaining in-flight operations immediately"
    );
    assert!(
        io.inner.aborted >= 3,
        "404 head plus two held sibling fetches aborted"
    );

    // Releasing the hold and stepping further must never cache anything for the failed generation.
    io.held_ids.clear();
    for _ in 0..4 {
        l.step(&mut io);
    }
    assert!(io.inner.cache.is_empty());
    assert!(io.inner.pointers.is_empty());
}

struct RewritingIo {
    inner: MemoryWebIo,
    override_range_total: Option<u64>,
    oversize_cache_path: Option<String>,
    oversize_cache_ids: std::collections::BTreeSet<WebIoId>,
    oversize_cache_data_bytes: u64,
}

impl WebIo for RewritingIo {
    fn start(&mut self, op: WebIoOp) -> WebIoId {
        let is_target_cache = match &op {
            WebIoOp::CacheGet { key } => self
                .oversize_cache_path
                .as_deref()
                .is_some_and(|p| key.request_path() == p),
            _ => false,
        };
        let id = self.inner.start(op);
        if is_target_cache {
            self.oversize_cache_ids.insert(id);
        }
        id
    }

    fn poll(&mut self, id: WebIoId) -> WebIoEvent {
        let ev = self.inner.poll(id);
        if let (
            Some(total),
            WebIoEvent::Head {
                status: 206,
                content_length,
                content_range: Some((s, e, _)),
            },
        ) = (self.override_range_total, &ev)
        {
            return WebIoEvent::Head {
                status: 206,
                content_length: *content_length,
                content_range: Some((*s, *e, total)),
            };
        }
        if self.oversize_cache_ids.contains(&id) {
            match &ev {
                WebIoEvent::Head { status, .. } if (200..300).contains(status) => {
                    return WebIoEvent::Head {
                        status: *status,
                        content_length: Some(u64::from(CHUNK) + 1),
                        content_range: None,
                    };
                }
                WebIoEvent::Data(d) => {
                    self.oversize_cache_data_bytes += d.len() as u64;
                }
                _ => {}
            }
        }
        ev
    }

    fn abort(&mut self, id: WebIoId) {
        self.oversize_cache_ids.remove(&id);
        self.inner.abort(id);
    }
}

#[test]
fn web_assets_verify_before_decode_rejects_mismatched_content_range_total_and_oversize_cache_head() {
    let pack = pack_bytes(19);
    // Part A: a 206 response whose Content-Range total disagrees with the indexed pack size is
    // rejected at the head before reading any body bytes.
    let mut inner = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut inner, "b1", &pack, &[]);
    let mut io = RewritingIo {
        inner,
        override_range_total: Some(pack.len() as u64 + 4096),
        oversize_cache_path: None,
        oversize_cache_ids: std::collections::BTreeSet::new(),
        oversize_cache_data_bytes: 0,
    };
    let mut l = WebAssetLoader::new(plan(1, "b1", WebRangeMode::Range, &pack), &mut io).expect("valid plan");
    for _ in 0..8 {
        l.step(&mut io);
    }
    assert_eq!(code(l.phase()), Some("web_fetch_status"));
    assert_eq!(io.inner.bytes_served, 0);
    assert_eq!(io.inner.open_ops(), 0);

    // Part B: a cached Response head claiming Content-Length > chunk cap is aborted at the head,
    // evicted as damaged cache without streaming its body, and refetched once online.
    let mut inner = MemoryWebIo::new(MemoryServerMode::Ranges);
    serve(&mut inner, "b1", &pack, &[]);
    drop(install(&mut inner, 1, "b1", &pack, WebRangeMode::Range));
    inner.cache_heads = true;
    inner.piece = 1024;
    let bad_key = cache_key(GAME, ORIGIN, 1, "b1", "base.fpak.c00000").request_path();
    let mut io = RewritingIo {
        inner,
        override_range_total: None,
        oversize_cache_path: Some(bad_key),
        oversize_cache_ids: std::collections::BTreeSet::new(),
        oversize_cache_data_bytes: 0,
    };
    let mut l = WebAssetLoader::new(plan(1, "b1", WebRangeMode::Range, &pack), &mut io).expect("valid plan");
    for _ in 0..10 {
        l.step(&mut io);
    }
    assert!(l.is_playable(), "{:?}", l.status());
    assert_eq!(
        io.oversize_cache_data_bytes, 0,
        "oversize cache head must abort before body"
    );
    assert_eq!(l.counters().cache_evictions, 1);
    assert_eq!(l.counters().bytes_fetched, u64::from(CHUNK));
    assert_eq!(l.counters().bytes_from_cache, 2 * u64::from(CHUNK));
    assert_eq!(io.inner.open_ops(), 0);
}

#[test]
fn web_texture_formats_preserve_semantics_rejects_supercompressed_and_extreme_ktx2() {
    // Non-Basis supercompression (Zstandard on a pre-cooked BC7 payload) cannot be uploaded or
    // CPU-decoded raw and must be refused cleanly.
    let mut zstd_bc7 = ktx2_blob(Some(ktx2::Format::BC7_SRGB_BLOCK), None, 4, 4, &[16]);
    // Header bytes 44..48 are supercompressionScheme (2 = Zstandard).
    zstd_bc7[44..48].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(
        inspect_ktx2(&zstd_bc7)
            .expect_err("Zstd-supercompressed KTX2 must be refused")
            .code(),
        "web_texture_unsupported"
    );

    // Invalid face_count (3; KTX2 allows 1 or 6) must be refused.
    let mut bad_faces = ktx2_blob(Some(ktx2::Format::BC7_SRGB_BLOCK), None, 4, 4, &[16]);
    // Header bytes 36..40 are faceCount.
    bad_faces[36..40].copy_from_slice(&3u32.to_le_bytes());
    assert_eq!(
        inspect_ktx2(&bad_faces)
            .expect_err("face_count=3 must be refused")
            .code(),
        "web_texture_unsupported"
    );

    // Manually constructed extreme mip count (> 31) must never panic with a shift overflow.
    let extreme = info(WebTextureEncoding::Bc(BcnKind::Bc7), 256, 40, true);
    assert_eq!(
        plan_web_texture(
            &[extreme],
            WebTextureUsage::Color,
            WebGpuTextureCaps::default(),
            16
        )
        .expect_err("budget too small")
        .code(),
        "web_texture_over_budget"
    );
}

/// RGBA8 65536x65536 with 2^30 layers is 2^64 bytes; the size must neither wrap to 0
/// (release: a free plan, then `chunks(0)`) nor panic (debug).
#[test]
fn web_texture_formats_preserve_semantics_refuses_ktx2_whose_size_overflows() {
    let mut huge = ktx2_blob(Some(ktx2::Format::R8G8B8A8_UNORM), None, 65_536, 65_536, &[16]);
    // A 16-byte level keeps every section inside the file, so `ktx2::Reader::new` accepts it.
    // Header bytes 32..36 are layerCount.
    huge[32..36].copy_from_slice(&(1u32 << 30).to_le_bytes());
    assert_eq!(
        inspect_ktx2(&huge)
            .expect_err("a KTX2 whose level size overflows u64 is refused")
            .code(),
        "web_texture_unsupported"
    );

    let overflowing = WebTextureInfo {
        encoding: WebTextureEncoding::Rgba8,
        width: 65_536,
        height: 65_536,
        levels: 1,
        srgb: false,
        layers: 1 << 30,
        faces: 1,
    };
    assert_eq!(overflowing.level_bytes(0), u64::MAX, "the size saturates");
    assert_eq!(
        plan_web_texture(
            &[overflowing],
            WebTextureUsage::Color,
            WebGpuTextureCaps::default(),
            1 << 40
        )
        .expect_err("a saturated size never fits a budget")
        .code(),
        "web_texture_over_budget"
    );
    let cube = WebTextureInfo {
        faces: 6,
        layers: 1 << 29,
        ..overflowing
    };
    assert_eq!(cube.level_bytes(0), u64::MAX);
}

/// Builds a valid KTX2 blob with explicit per-level payload slices.
fn ktx2_with_levels(format: ktx2::Format, w: u32, h: u32, levels: &[&[u8]]) -> Vec<u8> {
    let (basic, type_size) = ktx2::dfd::Basic::from_format(format).expect("valid format");
    let body = ktx2::dfd::Block::Basic(basic).to_vec();
    let dfd_len = 4 + body.len() as u32;
    let level_index = ktx2::Header::LENGTH + levels.len() * ktx2::LevelIndex::LENGTH;
    let data_start = (level_index + dfd_len as usize).next_multiple_of(16);
    let mut offset = data_start as u64;
    let mut index = Vec::new();
    for lvl in levels {
        index.push(ktx2::LevelIndex {
            byte_offset: offset,
            byte_length: lvl.len() as u64,
            uncompressed_byte_length: lvl.len() as u64,
        });
        offset += lvl.len() as u64;
    }
    let header = ktx2::Header {
        format: Some(format),
        type_size,
        pixel_width: w,
        pixel_height: h,
        pixel_depth: 0,
        layer_count: 0,
        face_count: 1,
        level_count: levels.len() as u32,
        supercompression_scheme: None,
        index: ktx2::Index {
            dfd_byte_offset: level_index as u32,
            dfd_byte_length: dfd_len,
            kvd_byte_offset: (level_index + dfd_len as usize) as u32,
            kvd_byte_length: 0,
            sgd_byte_offset: 0,
            sgd_byte_length: 0,
        },
    };
    let mut out = header.as_bytes().to_vec();
    for l in &index {
        out.extend_from_slice(&l.as_bytes());
    }
    out.extend_from_slice(&dfd_len.to_le_bytes());
    out.extend_from_slice(&body);
    out.resize(data_start, 0);
    for lvl in levels {
        out.extend_from_slice(lvl);
    }
    out
}

#[test]
fn web_texture_formats_preserve_semantics_decodes_verified_ktx2_levels_and_packs_rg8() {
    // Pure red BC1 block (RGB565 0xF800 endpoints, all indices 0).
    let bc1_red = [0x00u8, 0xF8, 0x00, 0xF8, 0, 0, 0, 0];
    let bc1_l0 = bc1_red.repeat(4); // 8x8 = 4 blocks
    let bc1_l1 = bc1_red.to_vec(); // 4x4 = 1 block
    let bc1_ktx2 = ktx2_with_levels(ktx2::Format::BC1_RGB_SRGB_BLOCK, 8, 8, &[&bc1_l0, &bc1_l1]);

    // Constant BC5 normal block: red channel ep0=ep1=180, green channel ep0=ep1=90, all indices 0.
    let bc5_norm = [180u8, 180, 0, 0, 0, 0, 0, 0, 90, 90, 0, 0, 0, 0, 0, 0];
    let bc5_l0 = bc5_norm.repeat(4);
    let bc5_l1 = bc5_norm.to_vec();
    let bc5_ktx2 = ktx2_with_levels(ktx2::Format::BC5_UNORM_BLOCK, 8, 8, &[&bc5_l0, &bc5_l1]);

    // Concatenate into a small pack and load through WebAssetLoader so we only ever pass
    // VerifiedAssets to the decoder.
    let mut pack = Vec::new();
    let bc1_off = 0u64;
    let bc1_len = bc1_ktx2.len() as u64;
    pack.extend_from_slice(&bc1_ktx2);
    let bc5_off = pack.len() as u64;
    let bc5_len = bc5_ktx2.len() as u64;
    pack.extend_from_slice(&bc5_ktx2);
    pack.resize(pack.len().max(CHUNK as usize), 0);

    let p = WebContentPlan {
        game_id: GAME.to_owned(),
        origin: ORIGIN.to_owned(),
        build: "btex".to_owned(),
        generation: 1,
        base_url: "/btex/packs".to_owned(),
        range_mode: WebRangeMode::Range,
        max_in_flight: 4,
        packs: vec![WebChunkIndex::build("tex.fpak", &pack, CHUNK).expect("valid index")],
        assets: vec![
            WebAssetEntry {
                id: "albedo".to_owned(),
                pack: "tex.fpak".to_owned(),
                offset: bc1_off,
                len: bc1_len,
                role: WebAssetRole::Visual,
                deps: Vec::new(),
                low_variant: None,
            },
            WebAssetEntry {
                id: "normal".to_owned(),
                pack: "tex.fpak".to_owned(),
                offset: bc5_off,
                len: bc5_len,
                role: WebAssetRole::Visual,
                deps: Vec::new(),
                low_variant: None,
            },
        ],
        startup: vec!["albedo".to_owned(), "normal".to_owned()],
        cells: Vec::new(),
    };
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    io.serve("/btex/packs/tex.fpak", pack);
    let mut loader = WebAssetLoader::new(p, &mut io).expect("valid plan");
    run(&mut loader, &mut io, 8);
    assert!(loader.is_playable());

    let albedo_v = loader.take_verified("albedo").expect("verified albedo");
    let normal_v = loader.take_verified("normal").expect("verified normal");
    let albedo_info = inspect_ktx2(albedo_v.bytes()).expect("valid bc1 ktx2");
    let normal_info = inspect_ktx2(normal_v.bytes()).expect("valid bc5 ktx2");

    // 1) Native BC upload passes raw blocks straight through.
    let bc_caps = WebGpuTextureCaps {
        bc: true,
        ..Default::default()
    };
    let native_plan =
        plan_web_texture(&[albedo_info], WebTextureUsage::Color, bc_caps, 64 << 20).expect("plan");
    let raw_l0 = decode_verified_ktx2_level(&albedo_v, &native_plan, 0).expect("native level 0");
    assert_eq!(raw_l0, bc1_l0);

    // 2) WebGL2 without compression CPU-decodes BC1 to sRGB RGBA8.
    let rgba_plan = plan_web_texture(
        &[albedo_info],
        WebTextureUsage::Color,
        WebGpuTextureCaps::default(),
        64 << 20,
    )
    .expect("plan");
    assert_eq!(rgba_plan.target, WebTextureTarget::Rgba8 { srgb: true });
    let dec_l0 = decode_verified_ktx2_level(&albedo_v, &rgba_plan, 0).expect("cpu decode l0");
    assert_eq!(dec_l0.len(), 8 * 8 * 4);
    assert!(dec_l0.as_chunks::<4>().0.iter().all(|px| *px == [255, 0, 0, 255]));

    // 3) Budget dropping level 0 refuses decoding the dropped mip, allows level 1.
    let tight_budget = 64 + (8 + 64); // fits 4x4 RGBA8 + staging (136 B), not 8x8
    let dropped_plan = plan_web_texture(
        &[albedo_info],
        WebTextureUsage::Color,
        WebGpuTextureCaps::default(),
        tight_budget,
    )
    .expect("plan with dropped top mip");
    assert_eq!((dropped_plan.first_level, dropped_plan.levels), (1, 1));
    assert_eq!(
        decode_verified_ktx2_level(&albedo_v, &dropped_plan, 0)
            .expect_err("dropped top mip must be refused")
            .code(),
        "web_texture_over_budget"
    );
    let dec_l1 = decode_verified_ktx2_level(&albedo_v, &dropped_plan, 1).expect("kept mip 1");
    assert_eq!(dec_l1.len(), 4 * 4 * 4);
    assert!(dec_l1.as_chunks::<4>().0.iter().all(|px| *px == [255, 0, 0, 255]));

    // 4) Two-channel BC5 normal map on WebGL2+RG8 packs tightly to RG8 while preserving X/Y.
    let rg_caps = WebGpuTextureCaps {
        rg8: true,
        ..Default::default()
    };
    let rg_plan = plan_web_texture(&[normal_info], WebTextureUsage::Normal, rg_caps, 64 << 20).expect("plan");
    assert_eq!(rg_plan.target, WebTextureTarget::Rg8);
    assert!(!rg_plan.srgb);
    let dec_rg = decode_verified_ktx2_level(&normal_v, &rg_plan, 0).expect("rg8 normal decode");
    assert_eq!(dec_rg.len(), 8 * 8 * 2);
    assert!(dec_rg.as_chunks::<2>().0.iter().all(|px| *px == [180, 90]));

    // Malformed RGBA length refused by pack_rgba8_to_rg8.
    assert_eq!(
        pack_rgba8_to_rg8(&[1, 2, 3])
            .expect_err("non-multiple-of-4 refused")
            .code(),
        "web_texture_unsupported"
    );
}

#[test]
fn web_assets_verify_before_decode_indexes_and_decompresses_real_fpak_entries() {
    use regia_asset::{
        AssetId, FPAK_BLOB_ALIGNMENT, FPAK_VERSION, ManifestEntry, PakEntry, PakToc, encode_pak_header,
        flags as pak_flags, pak_entry_hash,
    };
    use regia_core::id::TypePathHash;

    // Build a real v2 .fpak containing one uncompressed blob and one LZ4-block-compressed blob.
    let raw_payload: Vec<u8> = (0..5000u32).map(|i| (i.wrapping_mul(17) & 0xff) as u8).collect();
    // Pseudo-random bytes (64-bit LCG, top bits) so the LZ4 block stays under FPAK_MAX_BLOCK_RATIO;
    // a short repeating pattern would compress past the 64x cap and be refused as a bomb.
    let mut lcg = 0x9e37_79b9_7f4a_7c15u64;
    let comp_payload: Vec<u8> = (0..12_000)
        .map(|_| {
            lcg = lcg
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (lcg >> 56) as u8
        })
        .collect();

    let raw_id = AssetId::sub_asset(AssetId::NIL, "assets/raw.bin");
    let comp_id = AssetId::sub_asset(AssetId::NIL, "assets/comp.bin");
    let type_tag = TypePathHash::of("regia_test::Blob");

    let mut pak = vec![0u8; FPAK_BLOB_ALIGNMENT as usize];
    let raw_offset = pak.len() as u64;
    pak.extend_from_slice(&raw_payload);
    let raw_hash = pak_entry_hash(&raw_payload);

    let align = FPAK_BLOB_ALIGNMENT as usize;
    pak.resize(pak.len().next_multiple_of(align), 0);
    let comp_offset = pak.len() as u64;
    let block0 = lz4_flex::block::compress_prepend_size(&comp_payload);
    let mut stored_comp = Vec::with_capacity(4 + block0.len());
    stored_comp.extend_from_slice(&0u32.to_le_bytes()); // 1 block at offset 0 in compressed_area
    stored_comp.extend_from_slice(&block0);
    let comp_hash = pak_entry_hash(&stored_comp);
    pak.extend_from_slice(&stored_comp);

    let toc_offset = pak.len() as u64;
    let toc = PakToc {
        entries: vec![
            PakEntry {
                id: raw_id,
                type_tag,
                offset: raw_offset,
                size: raw_payload.len() as u64,
                compressed_size: raw_payload.len() as u64,
                block_table_offset: 0,
                hash: raw_hash,
            },
            PakEntry {
                id: comp_id,
                type_tag,
                offset: comp_offset,
                size: comp_payload.len() as u64,
                compressed_size: stored_comp.len() as u64,
                block_table_offset: comp_offset,
                hash: comp_hash,
            },
        ],
        manifest: vec![
            ManifestEntry {
                path: "assets/raw.bin".to_owned(),
                id: raw_id,
                type_path: "regia_test::Blob".to_owned(),
            },
            ManifestEntry {
                path: "assets/comp.bin".to_owned(),
                id: comp_id,
                type_path: "regia_test::Blob".to_owned(),
            },
        ],
        dependencies: Vec::new(),
    };
    let toc_bytes = postcard::to_stdvec(&toc).expect("toc encodes");
    // Content hash as the pak writer records it: everything before the TOC, header bytes zeroed.
    let content_hash = *blake3::hash(&pak).as_bytes();
    pak.extend_from_slice(&toc_bytes);
    let header = encode_pak_header(
        FPAK_VERSION,
        pak_flags::COMPRESSED,
        toc_offset,
        toc_bytes.len() as u64,
        &content_hash,
    );
    pak[..60].copy_from_slice(&header);

    // Index the unchanged .fpak without touching its bytes.
    let web_pak = WebPakIndex::from_pak_bytes("game.fpak", &pak, CHUNK).expect("indexes unchanged fpak");
    assert_eq!(web_pak.entries.len(), 2);
    let raw_entry = web_pak.entry_by_path("assets/raw.bin").expect("raw entry");
    let comp_entry = web_pak.entry_by_path("assets/comp.bin").expect("comp entry");
    assert!(!raw_entry.compressed);
    assert!(comp_entry.compressed);

    // Stream both entries via WebAssetLoader and decode them progressively without loading the TOC
    // or full pak into the loader.
    let p = WebContentPlan {
        game_id: GAME.to_owned(),
        origin: ORIGIN.to_owned(),
        build: "bpak".to_owned(),
        generation: 1,
        base_url: "/bpak/packs".to_owned(),
        range_mode: WebRangeMode::Range,
        max_in_flight: 4,
        packs: vec![web_pak.chunks.clone()],
        assets: vec![
            raw_entry.to_asset_entry("game.fpak", WebAssetRole::Gameplay, Vec::new(), None),
            comp_entry.to_asset_entry("game.fpak", WebAssetRole::Collision, Vec::new(), None),
        ],
        startup: vec!["assets/raw.bin".to_owned(), "assets/comp.bin".to_owned()],
        cells: Vec::new(),
    };
    let mut io = MemoryWebIo::new(MemoryServerMode::Ranges);
    io.serve("/bpak/packs/game.fpak", pak);
    let mut loader = WebAssetLoader::new(p, &mut io).expect("valid plan");
    run(&mut loader, &mut io, 10);
    assert!(loader.is_playable());

    let raw_v = loader.take_verified("assets/raw.bin").expect("verified raw");
    let comp_v = loader.take_verified("assets/comp.bin").expect("verified comp");
    assert_eq!(
        decode_verified_pak_entry(&raw_v, raw_entry, 64 << 20).expect("raw decodes"),
        raw_payload
    );
    assert_eq!(
        decode_verified_pak_entry(&comp_v, comp_entry, 64 << 20).expect("lz4 decodes"),
        comp_payload
    );

    // Cap enforcement before allocation and v2 entry hash defense-in-depth.
    assert_eq!(
        decode_verified_pak_entry(&comp_v, comp_entry, 1024)
            .expect_err("output over max_bytes refused")
            .code(),
        "web_response_too_large"
    );
    let mut tampered_meta = comp_entry.clone();
    tampered_meta.entry_hash ^= 1;
    assert_eq!(
        decode_verified_pak_entry(&comp_v, &tampered_meta, 64 << 20)
            .expect_err("entry hash mismatch refused")
            .code(),
        "web_chunk_hash_mismatch"
    );
}

/// A data format descriptor whose texel-block dimension is 0xFF overflows the KTX2 parser; a
/// downloaded variant with one is an error, not a panic.
#[test]
fn web_texture_formats_preserve_semantics_refuses_a_hostile_descriptor() {
    let mut bytes = ktx2_blob(Some(ktx2::Format::R8G8B8A8_UNORM), None, 4, 4, &[64]);
    let dfd = ktx2::Header::LENGTH + ktx2::LevelIndex::LENGTH;
    bytes[dfd + 4 + ktx2::dfd::BlockHeader::LENGTH + 4] = 0xFF;
    assert_eq!(
        inspect_ktx2(&bytes)
            .expect_err("a hostile descriptor is refused")
            .code(),
        "web_texture_unsupported"
    );
}
