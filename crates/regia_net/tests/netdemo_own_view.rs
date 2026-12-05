// SPDX-License-Identifier: MPL-2.0
//! `.netdemo` view kind 2, `own` (spec 103 § 15.1, ADR-10868): the on-disk shape of a client's own-stream
//! recording, frozen in format batch 3 inside the unreleased version 2 step (ADR-10748). The client recorder that
//! writes it is not implemented yet; these tests hold the reader and the server recorder to the frozen rules.

use std::io::Cursor;

use regia_ecs::prelude::*;
use regia_net::model::{NetMode, PeerId};
use regia_net::recorder::format::{
    NETDEMO_FORMAT_VERSION, NetDemoHeader, fixture_netdemo, fixture_netdemo_own, read_whole, resealed,
};
use regia_net::recorder::{NetDemoReader, RecorderConfig, RecorderView, start_recording};
use regia_net::testing::LoopbackHub;

/// File offset of the header's `view_kind` byte: the 20-byte preamble, then `net_protocol` (4), `protocol_hash` (8),
/// `tick_hz` (8), `send_every_ticks` (4), `keyframe_every_ticks` (4) and `first_tick` (4).
const VIEW_KIND_AT: usize = 20 + 4 + 8 + 8 + 4 + 4 + 4;

fn header_of(bytes: &[u8]) -> Result<NetDemoHeader, String> {
    NetDemoReader::open(Cursor::new(bytes.to_vec()))
        .map(|r| r.header().clone())
        .map_err(|e| format!("{}: {e}", e.code()))
}

#[test]
fn an_own_view_recording_round_trips_byte_identical_at_version_2() {
    let file = fixture_netdemo_own();
    assert_eq!(
        read_whole(&file).expect("reads"),
        file,
        "the re-encoding is the file"
    );
    let header = header_of(&file).expect("opens");
    assert_eq!(header.view, RecorderView::Own(PeerId(3)));
    assert_eq!(header.view.label(), "own:3");
    assert_eq!(header.encode(), file[..header.encode().len()].to_vec());
    assert_eq!(file[VIEW_KIND_AT], 2, "view kind 2 on disk");
    assert_eq!(
        u32::from_le_bytes(file[8..12].try_into().expect("word")),
        NETDEMO_FORMAT_VERSION
    );
}

#[test]
fn an_own_view_chunk_may_hold_a_frame_delivered_after_its_tick() {
    // The fixture's tick chunk 12 holds a frame of tick 11 that the client was delivered late. That is the own
    // view's rule: a frame's tick is at most its chunk's.
    let file = fixture_netdemo_own();
    let reader = NetDemoReader::open(Cursor::new(file.clone())).expect("opens");
    assert_eq!(reader.last_tick().0, 12);
    // The same bytes as a player view break the "equals" rule of kinds 0 and 1.
    let mut player = file;
    player[VIEW_KIND_AT] = 1;
    let err = header_of(&resealed(&player)).expect_err("a player view needs equal ticks");
    assert!(err.starts_with("netdemo_corrupt"), "{err}");
    assert!(err.contains("a frame's tick is not its chunk's tick"), "{err}");
}

#[test]
fn view_kind_2_is_refused_in_a_version_1_file() {
    // The version word is outside both checksums; the own fixture stores no compressed chunk, so only the view is new.
    let mut v1 = fixture_netdemo_own();
    v1[8..12].copy_from_slice(&1u32.to_le_bytes());
    let err = header_of(&v1).expect_err("kind 2 is a version 2 field");
    assert!(err.starts_with("netdemo_corrupt"), "{err}");
    assert!(err.contains("header: view"), "{err}");
    // A version 1 file with kinds 0 and 1 still opens (the number-only migrator stays valid).
    let mut everything = fixture_netdemo();
    everything[8..12].copy_from_slice(&1u32.to_le_bytes());
    everything[VIEW_KIND_AT] = 1;
    let err = header_of(&resealed(&everything)).err();
    assert!(
        err.as_deref().is_none_or(|e| !e.contains("header: view")),
        "a player view reads in version 1: {err:?}"
    );
}

#[test]
fn an_unknown_view_kind_is_refused() {
    let mut file = fixture_netdemo_own();
    file[VIEW_KIND_AT] = 3;
    let err = header_of(&resealed(&file)).expect_err("kind 3");
    assert!(err.starts_with("netdemo_corrupt"), "{err}");
    assert!(err.contains("header: view"), "{err}");
}

#[test]
fn a_version_above_2_is_refused_by_name() {
    let mut file = fixture_netdemo_own();
    file[8..12].copy_from_slice(&3u32.to_le_bytes());
    let err = header_of(&file).expect_err("newer");
    assert!(err.starts_with("netdemo_version"), "{err}");
}

#[test]
fn the_server_recorder_refuses_an_own_view() {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 1, |_: &mut World| {});
    let dir = regia_test_utils::unique_temp_dir("netdemo-own-view");
    let path = dir.join("own.netdemo");
    let err = start_recording(
        &mut hub.server.world,
        &path,
        RecorderConfig {
            view: RecorderView::Own(PeerId(1)),
            ..RecorderConfig::default()
        },
    )
    .expect_err("an own view is a client's recording");
    assert_eq!(err.code(), "recorder_view_invalid");
    assert!(err.to_string().contains("own view"), "{err}");
    assert!(!path.exists(), "a refused start left nothing");
}

#[test]
fn the_version_2_corpus_files_are_the_fixtures() {
    // `netdemo/v2.bin` (compressed chunks, ADR-10748) and `netdemo/v2-own.bin` (view kind 2, ADR-10868) are frozen
    // copies of the registry fixtures. On a mismatch the fixture's bytes are written to a temp dir for review.
    let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../regia_agent/tests/fixtures/format-corpus/netdemo");
    let mut differ = Vec::new();
    for (name, bytes) in [
        ("v2.bin", fixture_netdemo()),
        ("v2-own.bin", fixture_netdemo_own()),
    ] {
        let on_disk = std::fs::read(corpus.join(name)).unwrap_or_default();
        if on_disk == bytes {
            assert_eq!(read_whole(&on_disk).expect("the corpus file reads"), on_disk);
        } else {
            let out = regia_test_utils::unique_temp_dir("netdemo-corpus").join(name);
            std::fs::write(&out, &bytes).expect("temp write");
            differ.push(format!(
                "netdemo/{name} (the fixture's bytes are at {})",
                out.display()
            ));
        }
    }
    assert!(
        differ.is_empty(),
        "corpus files that are not the fixture: {differ:?}"
    );
}
