// SPDX-License-Identifier: MPL-2.0
//! Tests for the host-supplied bundle parts: newest-file selection, the text tail, the content
//! list, the README, scrubbing, the size cap and the unchanged default bundle.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::Value;

use super::*;
use crate::feedback::bundle::{BundleInput, FeedbackCategory, build_bundle, build_bundle_parts};
use crate::feedback::zip::read_entries;

/// Writes `bytes` to `path` (parents created) and sets its modification time to `secs` after the
/// epoch, so the newest-first order never depends on the wall clock.
fn put(path: &Path, bytes: &[u8], secs: u64) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent folder");
    }
    std::fs::write(path, bytes).expect("fixture file");
    stamp(path, secs);
}

fn stamp(path: &Path, secs: u64) {
    let file = File::options().write(true).open(path).expect("open fixture");
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        .expect("set mtime");
}

/// A file of `len` bytes that takes no disk space (sparse), for the size caps.
fn sparse(path: &Path, len: u64, secs: u64) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent folder");
    }
    File::create(path)
        .and_then(|f| f.set_len(len))
        .expect("sparse fixture");
    stamp(path, secs);
}

struct Bundle {
    names: Vec<String>,
    entries: Vec<(String, Vec<u8>)>,
    bytes: Vec<u8>,
}

impl Bundle {
    fn of(input: &BundleInput) -> Self {
        let (bytes, names) = build_bundle(input);
        let entries = read_entries(&bytes)
            .expect("readable bundle")
            .into_iter()
            .map(|e| (e.name, e.data))
            .collect();
        Self {
            names,
            entries,
            bytes,
        }
    }

    fn get(&self, name: &str) -> Option<&[u8]> {
        self.entries
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, d)| d.as_slice())
    }

    fn text(&self, name: &str) -> String {
        String::from_utf8_lossy(self.get(name).unwrap_or_else(|| panic!("{name} in bundle"))).into_owned()
    }

    fn meta(&self) -> Value {
        serde_json::from_slice(self.get("feedback.json").expect("feedback.json")).expect("json")
    }
}

/// The entries a bundle without host parts has always held, in order.
const BASE_ENTRIES: [&str; 10] = [
    "feedback.json",
    "note.txt",
    "frame_times.csv",
    "hitch_report.txt",
    "system.txt",
    "settings.ron",
    "render_problems.txt",
    "log_tail.txt",
    "build_info.json",
    "host.json",
];

#[test]
fn a_game_without_bundle_files_gets_the_same_entries_and_an_empty_parts_object() {
    let input = BundleInput::new(FeedbackCategory::Bug, "nothing extra");
    assert!(input.files.is_empty());
    let bundle = Bundle::of(&input);
    assert_eq!(bundle.names, BASE_ENTRIES);
    let meta = bundle.meta();
    assert_eq!(
        meta["files"].as_array().map(Vec::len),
        Some(BASE_ENTRIES.len() - 1)
    );
    assert_eq!(
        meta["parts"],
        serde_json::json!({
            "logs": [],
            "crashes": [],
            "replay": null,
            "content_files": 0,
            "skipped": [],
        })
    );
}

/// The main acceptance case: three logs of different ages plus a 9 MiB one, two crash
/// files, two replays and a content folder with nested files and a symbolic link.
#[test]
fn bundle_holds_newest_logs_both_crashes_newest_replay_and_the_content_list() {
    let root = regia_test_utils::unique_temp_dir("feedback-parts-acceptance");
    let logs = root.join("logs");
    put(&logs.join("oldest.log"), b"oldest\n", 1_000);
    put(&logs.join("older.log"), b"older\n", 2_000);
    put(
        &logs.join("newer.log"),
        b"newer line one\nnewer line two\n",
        3_000,
    );
    put(&logs.join("notes.txt"), b"not a log\n", 9_000);
    let mut big = Vec::with_capacity(9 << 20);
    let mut n = 0u32;
    while big.len() < 9 << 20 {
        big.extend_from_slice(format!("line {n:08} of the big log with some padding text\n").as_bytes());
        n += 1;
    }
    big.extend_from_slice(b"last line of the big log\n");
    put(&logs.join("big.log"), &big, 4_000);

    let crashes = root.join("crashes");
    put(
        &crashes.join("crash-2026-12-01_10-00-00.txt"),
        b"panic: boom\n",
        1_000,
    );
    put(
        &crashes.join("game-4242.dmp"),
        &[0x4d, 0x44, 0x4d, 0x50, 0, 1, 2],
        2_000,
    );
    put(&crashes.join("readme.md"), b"not a crash\n", 3_000);

    let replays = root.join("replays");
    put(&replays.join("match-1.rpl"), b"older replay", 1_000);
    put(&replays.join("match-2.rpl"), b"newer replay", 2_000);
    put(&replays.join("match-3.sav"), b"not a replay", 3_000);

    let content = root.join("content");
    put(&content.join("top.txt"), b"hello\n", 1);
    put(&content.join("maps/partner-game-map.dat"), b"map bytes", 1);
    put(&content.join("a/b/c/deep.txt"), b"deep", 1);
    let outside = root.join("outside");
    put(&outside.join("hidden.dat"), b"must not be listed", 1);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, content.join("linked")).expect("symlink");

    let mut input = BundleInput::new(FeedbackCategory::Bug, "parts");
    input.files = BundleFiles {
        log_dirs: vec![
            (logs.clone(), LogPattern::ending(".log")),
            (root.join("no-such-logs"), LogPattern::any()),
        ],
        crash_dirs: vec![crashes],
        replay_dirs: vec![replays],
        replay_ext: vec!["rpl".into()],
        content: vec![ContentFolder::new("game", &content)],
        ..BundleFiles::default()
    };
    let bundle = Bundle::of(&input);

    // Logs: the three newest by modification time, newest first; the oldest is left behind.
    let logs_in: Vec<&str> = bundle
        .names
        .iter()
        .filter_map(|n| n.strip_prefix("logs/"))
        .collect();
    assert_eq!(logs_in, ["big.log", "newer.log", "older.log"]);
    let tail = bundle.get("logs/big.log").expect("big log");
    assert!(tail.len() as u64 <= MAX_TEXT_BYTES + 64, "{}", tail.len());
    assert!(tail.ends_with(b"last line of the big log\n"));
    let tail_text = String::from_utf8_lossy(tail);
    let mut lines = tail_text.lines();
    let first = lines.next().expect("marker line");
    assert!(first.contains("earlier lines left out"), "{first}");
    let second = lines.next().expect("first kept line");
    assert!(
        second.starts_with("line ") && second.ends_with("padding text"),
        "the kept tail starts on a whole line: {second}"
    );
    assert_eq!(bundle.text("logs/newer.log"), "newer line one\nnewer line two\n");

    // Crashes: both, the text report and the minidump bytes as they are.
    assert!(bundle.get("crashes/crash-2026-12-01_10-00-00.txt").is_some());
    assert_eq!(
        bundle.get("crashes/game-4242.dmp"),
        Some(&[0x4d, 0x44, 0x4d, 0x50, 0, 1, 2][..])
    );
    assert!(!bundle.names.iter().any(|n| n.ends_with("readme.md")));

    // Replay: only the newest matching one.
    assert_eq!(bundle.get("replay/match-2.rpl"), Some(&b"newer replay"[..]));
    assert!(
        !bundle
            .names
            .iter()
            .any(|n| n.contains("match-1") || n.contains("match-3"))
    );

    // Content: sorted SHA-256 lines, `/` separators, nothing through the link.
    let list = bundle.text("content.txt");
    assert!(list.contains("Content and mods"), "{list}");
    assert!(
        list.contains("5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03  6  top.txt"),
        "{list}"
    );
    let rels: Vec<&str> = list
        .lines()
        .filter(|l| {
            l.len() > 66 && l.as_bytes()[64] == b' ' && l.as_bytes()[..64].iter().all(u8::is_ascii_hexdigit)
        })
        .filter_map(|l| l.rsplit("  ").next())
        .collect();
    assert_eq!(rels, ["a/b/c/deep.txt", "maps/partner-game-map.dat", "top.txt"]);
    assert!(
        !list.contains("hidden.dat") && !list.contains("linked/"),
        "{list}"
    );

    // feedback.json `parts` and the README name every part and every skip.
    let meta = bundle.meta();
    let parts = &meta["parts"];
    assert_eq!(
        parts["logs"],
        serde_json::json!(["logs/big.log", "logs/newer.log", "logs/older.log"])
    );
    assert_eq!(
        parts["crashes"],
        serde_json::json!(["crashes/game-4242.dmp", "crashes/crash-2026-12-01_10-00-00.txt"])
    );
    assert_eq!(parts["replay"], "replay/match-2.rpl");
    assert_eq!(parts["content_files"], 3);
    let skipped = parts["skipped"].as_array().expect("skipped");
    let why = |part: &str, needle: &str| {
        skipped
            .iter()
            .any(|s| s["part"] == part && s["why"].as_str().is_some_and(|w| w.contains(needle)))
    };
    assert!(why("logs", "missing"), "{skipped:?}");
    #[cfg(unix)]
    assert!(why("content", "symbolic link"), "{skipped:?}");
    let readme = bundle.text("README.txt");
    for entry in [
        "logs/big.log",
        "crashes/game-4242.dmp",
        "replay/match-2.rpl",
        "content.txt",
    ] {
        assert!(readme.contains(entry), "README names {entry}:\n{readme}");
    }
    assert!(
        readme.contains("no-such-logs") && readme.contains("missing"),
        "{readme}"
    );
    #[cfg(unix)]
    assert!(readme.contains("symbolic link"), "{readme}");
    for name in ["README.txt", "content.txt"] {
        assert!(
            meta["files"]
                .as_array()
                .is_some_and(|f| f.iter().any(|v| v == name))
        );
    }
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn a_registered_secret_in_a_log_or_crash_file_never_reaches_the_zip() {
    const SECRET: &str = "partner-game-ticket-k7v2q9";
    regia_core::privacy::add_secret(SECRET);
    let root = regia_test_utils::unique_temp_dir("feedback-parts-secret");
    put(
        &root.join("logs/game.log"),
        format!("connected with ticket {SECRET}\nsecond line\n").as_bytes(),
        10,
    );
    put(
        &root.join("crashes/crash-2026-12-02_00-00-00.txt"),
        format!("panic: ticket {SECRET} refused\n").as_bytes(),
        10,
    );
    put(
        &root.join("extra/session.txt"),
        format!("{SECRET}\n").as_bytes(),
        10,
    );
    put(&root.join(format!("content/{SECRET}.cfg")), b"cfg", 10);
    let mut input = BundleInput::new(FeedbackCategory::Bug, "secret");
    input.files = BundleFiles {
        log_dirs: vec![(root.join("logs"), LogPattern::any())],
        extra_logs: vec![root.join("extra/session.txt")],
        crash_dirs: vec![root.join("crashes")],
        content: vec![ContentFolder::new("game", root.join("content"))],
        ..BundleFiles::default()
    };
    let bundle = Bundle::of(&input);
    assert!(bundle.get("logs/game.log").is_some());
    assert!(bundle.get("logs/session.txt").is_some());
    assert!(bundle.text("logs/game.log").contains("second line"));
    let needle = SECRET.as_bytes();
    assert!(
        !bundle.bytes.windows(needle.len()).any(|w| w == needle),
        "the registered secret leaked into the zip"
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn oversized_binary_files_are_skipped_and_named_and_huge_content_is_not_hashed() {
    let root = regia_test_utils::unique_temp_dir("feedback-parts-caps");
    sparse(&root.join("replays/huge.rpl"), MAX_BINARY_BYTES + 1, 20);
    sparse(&root.join("crashes/huge.dmp"), MAX_BINARY_BYTES + 1, 20);
    sparse(&root.join("content/huge.pak"), MAX_HASH_BYTES + 1, 20);
    put(&root.join("content/small.txt"), b"hello\n", 20);
    let mut input = BundleInput::new(FeedbackCategory::Bug, "caps");
    input.files = BundleFiles {
        crash_dirs: vec![root.join("crashes")],
        replay_dirs: vec![root.join("replays")],
        replay_ext: vec![".rpl".into()],
        content: vec![ContentFolder::new("game", root.join("content"))],
        ..BundleFiles::default()
    };
    let bundle = Bundle::of(&input);
    assert!(
        !bundle
            .names
            .iter()
            .any(|n| n.contains("huge.rpl") || n.contains("huge.dmp"))
    );
    let meta = bundle.meta();
    assert_eq!(meta["parts"]["replay"], Value::Null);
    let skipped = meta["parts"]["skipped"].to_string();
    assert!(
        skipped.contains("huge.rpl") && skipped.contains("huge.dmp"),
        "{skipped}"
    );
    assert!(skipped.contains("too large"), "{skipped}");
    let list = bundle.text("content.txt");
    assert!(
        list.contains("(too large to hash)") && list.contains("huge.pak"),
        "{list}"
    );
    assert_eq!(meta["parts"]["content_files"], 2);
    let readme = bundle.text("README.txt");
    assert!(
        readme.contains("huge.rpl") && readme.contains("too large"),
        "{readme}"
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn the_content_walk_stops_at_the_depth_and_file_caps() {
    let root = regia_test_utils::unique_temp_dir("feedback-parts-content-caps");
    let mut deep = root.join("deep");
    for level in 0..=MAX_CONTENT_DEPTH + 1 {
        deep.push(format!("d{level}"));
    }
    put(&deep.join("too-deep.txt"), b"x", 1);
    let mut shallow = root.join("deep");
    for level in 0..MAX_CONTENT_DEPTH {
        shallow.push(format!("d{level}"));
    }
    put(&shallow.join("deep-enough.txt"), b"x", 1);
    let many = root.join("many");
    std::fs::create_dir_all(&many).expect("many");
    for i in 0..=MAX_CONTENT_FILES {
        std::fs::write(many.join(format!("f{i:05}.txt")), b"").expect("small file");
    }
    let mut input = BundleInput::new(FeedbackCategory::Bug, "content caps");
    input.files = BundleFiles {
        content: vec![
            ContentFolder::new("deep", root.join("deep")),
            ContentFolder::new("many", &many),
        ],
        ..BundleFiles::default()
    };
    let bundle = Bundle::of(&input);
    let list = bundle.text("content.txt");
    assert!(
        list.contains("deep-enough.txt") && !list.contains("too-deep.txt"),
        "{list}"
    );
    let meta = bundle.meta();
    assert_eq!(meta["parts"]["content_files"], MAX_CONTENT_FILES);
    let skipped = meta["parts"]["skipped"].to_string();
    assert!(skipped.contains("cap"), "{skipped}");
    assert!(skipped.contains("deeper than"), "{skipped}");
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn no_content_folders_reads_as_such_and_an_empty_include_leaves_every_part_out() {
    let root = regia_test_utils::unique_temp_dir("feedback-parts-include");
    put(&root.join("logs/a.log"), b"a\n", 1);
    put(&root.join("content/a.txt"), b"a", 1);
    let files = BundleFiles {
        log_dirs: vec![(root.join("logs"), LogPattern::any())],
        content: vec![ContentFolder::new("game", root.join("content"))],
        ..BundleFiles::default()
    };
    assert_eq!(files.configured(), [FilePart::Logs, FilePart::Content]);
    let mut input = BundleInput::new(FeedbackCategory::Bug, "logs only");
    input.files = files.only(&[FilePart::Logs]);
    let bundle = Bundle::of(&input);
    assert!(bundle.get("logs/a.log").is_some());
    assert!(bundle.text("content.txt").contains("(no content folders given)"));
    assert_eq!(bundle.meta()["parts"]["content_files"], 0);

    input.files = files.only(&[]);
    assert!(input.files.is_empty());
    assert_eq!(Bundle::of(&input).names, BASE_ENTRIES);
    for part in FilePart::ALL {
        assert_eq!(FilePart::parse(part.as_str()), Some(part));
    }
    assert_eq!(FilePart::parse("mods"), None);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn over_the_bundle_cap_the_replay_goes_first_then_the_oldest_logs() {
    let root = regia_test_utils::unique_temp_dir("feedback-parts-size-cap");
    let line = |tag: &str| format!("{tag} {}\n", "x".repeat(1000)).repeat(200);
    put(&root.join("logs/1-oldest.log"), line("one").as_bytes(), 100);
    put(&root.join("logs/2-middle.log"), line("two").as_bytes(), 200);
    put(&root.join("logs/3-newest.log"), line("three").as_bytes(), 300);
    put(&root.join("replays/r.rpl"), &vec![9u8; 300 * 1024], 300);
    let mut input = BundleInput::new(FeedbackCategory::Bug, "size cap");
    input.files = BundleFiles {
        log_dirs: vec![(root.join("logs"), LogPattern::any())],
        replay_dirs: vec![root.join("replays")],
        ..BundleFiles::default()
    };
    let (full, _, parts) = build_bundle_parts(&input, u64::MAX);
    assert_eq!(parts.replay.as_deref(), Some("replay/r.rpl"));
    assert_eq!(parts.logs.len(), 3);
    let full = full.len() as u64;

    let (bytes, names, parts) = build_bundle_parts(&input, full - 100 * 1024);
    assert!(bytes.len() as u64 <= full - 100 * 1024);
    assert_eq!(parts.replay, None);
    assert_eq!(parts.logs.len(), 3);
    assert!(!names.iter().any(|n| n.starts_with("replay/")));
    assert!(
        parts
            .skipped
            .iter()
            .any(|s| s.part == FilePart::Replay && s.why.contains("size"))
    );

    let (bytes, names, parts) = build_bundle_parts(&input, full - 350 * 1024);
    assert!(bytes.len() as u64 <= full - 350 * 1024);
    assert_eq!(parts.replay, None);
    assert_eq!(parts.logs, ["logs/3-newest.log", "logs/2-middle.log"]);
    assert!(!names.iter().any(|n| n == "logs/1-oldest.log"));
    assert!(
        parts
            .skipped
            .iter()
            .any(|s| s.part == FilePart::Logs && s.why.contains("1-oldest.log") && s.why.contains("size"))
    );
    let readme = read_entries(&bytes)
        .expect("readable")
        .into_iter()
        .find(|e| e.name == "README.txt")
        .map(|e| String::from_utf8_lossy(&e.data).into_owned())
        .expect("README");
    assert!(readme.contains("1-oldest.log"), "{readme}");
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// Crash files alone can pass the cap (five minidumps of 48 MiB each): once the replay and the
/// logs are gone, the oldest crash files go too, so the bundle stays readable by `read_bundle`.
#[test]
fn over_the_bundle_cap_with_no_logs_left_the_oldest_crash_files_go() {
    let root = regia_test_utils::unique_temp_dir("feedback-parts-size-cap-crashes");
    put(&root.join("logs/only.log"), b"one small log line\n", 300);
    put(&root.join("crashes/1-oldest.dmp"), &vec![7u8; 300 * 1024], 100);
    put(&root.join("crashes/2-newest.dmp"), &vec![8u8; 300 * 1024], 200);
    let mut input = BundleInput::new(FeedbackCategory::Bug, "crash size cap");
    input.files = BundleFiles {
        log_dirs: vec![(root.join("logs"), LogPattern::any())],
        crash_dirs: vec![root.join("crashes")],
        ..BundleFiles::default()
    };
    let (full, _, parts) = build_bundle_parts(&input, u64::MAX);
    assert_eq!(parts.crashes.len(), 2);
    let limit = full.len() as u64 - 100 * 1024;

    let (bytes, names, parts) = build_bundle_parts(&input, limit);
    assert!(
        bytes.len() as u64 <= limit,
        "{} bytes over a {limit} byte cap",
        bytes.len()
    );
    assert!(parts.logs.is_empty(), "logs go before crash files");
    assert_eq!(parts.crashes, ["crashes/2-newest.dmp"]);
    assert!(!names.iter().any(|n| n == "crashes/1-oldest.dmp"));
    assert!(
        parts
            .skipped
            .iter()
            .any(|s| s.part == FilePart::Crashes && s.why.contains("1-oldest.dmp") && s.why.contains("size"))
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn newest_order_breaks_ties_by_name_and_extra_logs_do_not_count_against_keep() {
    let root = regia_test_utils::unique_temp_dir("feedback-parts-ties");
    for name in ["b.log", "a.log", "c.log", "d.log"] {
        put(&root.join("logs").join(name), name.as_bytes(), 50);
    }
    put(&root.join("other/extra.log"), b"extra", 1);
    let mut input = BundleInput::new(FeedbackCategory::Bug, "ties");
    input.files = BundleFiles {
        log_dirs: vec![(root.join("logs"), LogPattern::any())],
        keep_logs: 2,
        extra_logs: vec![root.join("other/extra.log"), PathBuf::from("/no/such/extra.log")],
        ..BundleFiles::default()
    };
    let bundle = Bundle::of(&input);
    let logs: Vec<&str> = bundle
        .names
        .iter()
        .filter_map(|n| n.strip_prefix("logs/"))
        .collect();
    assert_eq!(logs, ["a.log", "b.log", "extra.log"]);
    assert!(
        bundle.meta()["parts"]["skipped"]
            .to_string()
            .contains("extra.log")
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}
