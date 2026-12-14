// SPDX-License-Identifier: MPL-2.0
//! M3 acceptance: edit `hot_fixture`, reload, and check that reflected state survives (specs/20 § 3.9).
//!
//! The test builds `regia-hot-host` with `--features hot-dylib` and `-C prefer-dynamic` into
//! `target/hot-reload-m3`. The script edits the workspace fixture in place (a guard writes the
//! original source back, also after a killed run: [`FixtureGuard`], ADR-8787) so the game and the
//! host resolve the same `regia_dylib`. It adds a
//! field, changes a system body, retypes a field, then breaks the build. A second script covers the
//! rest of the specs/20 § 6 acceptance: a removed field, a renamed system and 20 reloads in one run.
//!
//! The script test (specs/20 § 3.5/3.6/3.9) reloads an unchanged library, changes a script body,
//! then removes a script type, and checks that the game's script slots run the new library's
//! code with their fields carried over.
//!
//! Two test targets (ADR-11166): this one runs the host, and `tests/hot_reload_guard.rs` holds the
//! fixture guard's own tests. The shared code is `hot_reload_support/mod.rs`.

#![allow(clippy::unwrap_used)]

#[path = "hot_reload_support/mod.rs"]
mod support;

use std::sync::PoisonError;

use support::*;

/// The wall-clock reload time (ms) is measured but never asserted by the
/// correctness test: the salted game rebuild runs as a `cargo rustc` subprocess,
/// so its duration is dominated by how loaded the machine is. A loaded 12-thread
/// gate machine pushed an incremental reload past the old 10 s wall-clock budget.
/// The budget lives in [`hot_fixture_reload_stays_fast`], which is `#[ignore]`d and
/// run in isolation.
#[test]
fn hot_fixture_edits_keep_reflected_state() {
    let (observations, stderr, hot) = run_hot_fixture("state", &script());
    let baseline = obs(&observations, "baseline");
    let add_field = obs(&observations, "add_field");
    let system = obs(&observations, "system");
    let retype = obs(&observations, "retype");
    let failed = obs(&observations, "build_failed");

    assert_eq!(baseline.value("accepted"), "true", "{baseline:?}\n{stderr}");
    assert_eq!(baseline.value("speed"), "4.5");
    assert_eq!(baseline.value("tag"), "12");
    assert_eq!(baseline.value("heading"), "absent");
    assert_eq!(baseline.value("marker"), "1");
    assert_eq!(baseline.value("hits"), "3");
    assert_eq!(baseline.value("movers"), "1");
    assert_eq!(baseline.value("sim"), "7");
    assert_eq!(baseline.value("phase"), "running");

    assert_field_edit(add_field);
    assert!(
        add_field.int("ticks") > 0,
        "thread ticks did not survive: {add_field:?}"
    );
    assert!(add_field.value("detail").contains("Reloaded in"), "{add_field:?}");
    assert!(stderr.contains("Reloaded in"), "{stderr}");

    assert_eq!(system.value("marker"), "2", "{system:?}");
    assert_eq!(system.value("speed"), "4.5");
    assert_eq!(system.value("tag"), "18");
    assert_eq!(system.value("hits"), "9");
    assert_eq!(system.value("heading"), "0");
    assert_eq!(system.value("sim"), "7");
    assert_eq!(system.value("accepted"), "true");
    assert!(
        system.int("ticks") >= add_field.int("ticks"),
        "{system:?} vs {add_field:?}"
    );

    assert_eq!(
        retype.value("speed"),
        "0",
        "retyped field must take Default: {retype:?}"
    );
    assert_eq!(retype.value("tag"), "21");
    assert_eq!(retype.value("hits"), "12");
    assert_eq!(retype.value("heading"), "0");
    assert_eq!(retype.value("marker"), "2");
    assert_eq!(retype.value("movers"), "1");
    assert_eq!(retype.value("sim"), "7");
    assert_eq!(retype.value("accepted"), "true");
    assert!(retype.int("ticks") >= system.int("ticks"));

    assert_eq!(failed.value("accepted"), "false", "{failed:?}\n{stderr}");
    assert_eq!(failed.value("old_running"), "true");
    assert_eq!(failed.value("phase"), "build_failed");
    assert_eq!(failed.value("generation"), retype.value("generation"));
    assert_eq!(failed.value("tag"), "24", "old system must still run: {failed:?}");
    assert_eq!(failed.value("marker"), "2");
    assert_eq!(failed.value("speed"), "0");
    assert_eq!(failed.value("hits"), "15");
    assert_eq!(failed.value("heading"), "0");
    assert_eq!(failed.value("sim"), "7");

    let ext = if cfg!(windows) {
        "dll"
    } else if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    };
    // `game-<N>-<pid>-<serial>.<ext>` (ADR-2396): unique across processes sharing the hot dir.
    // The host is a child process, so only the generation part is known here.
    let salted = "game-4-";
    assert!(
        std::fs::read_dir(&hot)
            .expect("hot dir")
            .filter_map(Result::ok)
            .any(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.starts_with(salted) && name.ends_with(&format!(".{ext}"))
            }),
        "salted copy missing"
    );
    assert!(hot.join("last_snapshot.bin").is_file(), "snapshot missing");
    assert!(hot.join("status.json").is_file(), "status missing");

    eprintln!(
        "hot reload save→running ms: add_field={} system={} retype={} build_failed={}",
        add_field.ms(),
        system.ms(),
        retype.ms(),
        failed.ms()
    );
}

/// Specs/20 § 6 (ADR-5627): the M11 acceptance edits the first test does not make. A field is
/// added and then **removed** (the removed field is dropped, the others keep their values), the
/// system is **renamed** with a new body (only the new system runs: `hits` grows by exactly one per
/// frame, so the old one was removed), and the run goes on to **20 reloads** in one host process,
/// each accepted, with the reflected state, the thread state and the engine-owned resource intact.
#[test]
fn hot_fixture_removes_a_field_renames_a_system_and_survives_twenty_reloads() {
    let (observations, stderr, hot) = run_hot_fixture("acceptance", &acceptance_script());
    let baseline = obs(&observations, "baseline");
    assert_eq!(baseline.value("accepted"), "true", "{baseline:?}\n{stderr}");
    assert_eq!(baseline.value("hits"), "3");
    assert_eq!(baseline.value("tag"), "12");

    let added = obs(&observations, "added");
    assert_eq!(added.value("accepted"), "true", "{added:?}\n{stderr}");
    assert_eq!(added.value("heading"), "0", "new field takes Default: {added:?}");

    let removed = obs(&observations, "removed");
    assert_eq!(removed.value("accepted"), "true", "{removed:?}\n{stderr}");
    assert_eq!(
        removed.value("heading"),
        "absent",
        "removed field is dropped: {removed:?}"
    );
    assert_eq!(removed.value("speed"), "4.5", "{removed:?}");
    assert_eq!(removed.value("tag"), "18", "{removed:?}");
    assert_eq!(removed.value("hits"), "9", "{removed:?}");
    assert_eq!(removed.value("marker"), "1", "{removed:?}");

    let renamed = obs(&observations, "renamed");
    assert_eq!(renamed.value("accepted"), "true", "{renamed:?}\n{stderr}");
    assert_eq!(
        renamed.value("marker"),
        "3",
        "the renamed system runs: {renamed:?}"
    );
    assert_eq!(
        renamed.value("hits"),
        "12",
        "exactly one system counts per frame (the old one is gone): {renamed:?}"
    );
    assert_eq!(renamed.value("tag"), "21", "{renamed:?}");
    assert_eq!(renamed.value("speed"), "4.5", "{renamed:?}");

    let last = obs(&observations, "twenty");
    assert_eq!(last.value("accepted"), "true", "{last:?}\n{stderr}");
    assert_eq!(last.value("generation"), "20", "{last:?}");
    assert_eq!(last.value("phase"), "running", "{last:?}");
    assert_eq!(last.value("hits"), "28", "{last:?}");
    assert_eq!(last.value("tag"), "37", "{last:?}");
    assert_eq!(last.value("marker"), "3", "{last:?}");
    assert_eq!(last.value("speed"), "4.5", "{last:?}");
    assert_eq!(
        last.value("movers"),
        "1",
        "no entity duplicated or lost: {last:?}"
    );
    assert_eq!(
        last.value("sim"),
        "7",
        "the engine-owned resource is untouched: {last:?}"
    );
    assert!(
        last.int("ticks") >= renamed.int("ticks"),
        "thread ticks survive every reload: {last:?} vs {renamed:?}"
    );
    let ext = if cfg!(windows) {
        "dll"
    } else if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    };
    let copies = std::fs::read_dir(&hot)
        .expect("hot dir")
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with("game-") && name.ends_with(&format!(".{ext}"))
        })
        .count();
    assert_eq!(copies, 20, "one uniquely named copy per reload, none replaced");
}

/// Spec 20 § 3.5/3.6/3.9: game script slots are snapshotted, torn down with the old library and
/// rebuilt from the new one.
///
/// - an unchanged library: the scripts keep ticking from their carried-over fields, nothing drops;
/// - a changed script body: the next tick runs the new body (`stamp` 3), `count` carries over;
/// - a removed script type: its slot is dropped with a warning and its registry entry is gone
///   (2 entries before, 1 after), while the remaining script keeps running.
#[test]
fn hot_fixture_reload_rebuilds_game_scripts() {
    let fixture = workspace_root().join("samples/hot_fixture/src/lib.rs");
    // Another test's run edits the fixture in place and its guard truncates and rewrites it on drop,
    // both under the lock: reading outside it can see a half-written file.
    let source = {
        let _turn = FIXTURE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        std::fs::read_to_string(&fixture).expect("read fixture")
    };
    let blocks = marked_blocks(&source, "// spinner-begin", "// spinner-end");
    assert_eq!(blocks.len(), 3, "the fixture marks Spinner in three places");
    let mut script = String::new();
    script.push_str("reload\nframes 3\nobserve baseline\n");
    script.push_str("reload\nframes 1\nobserve unchanged\n");
    push_replace(
        &mut script,
        "        self.stamp = 1;\n",
        "        self.stamp = 3;\n",
    );
    script.push_str("reload\nframes 1\nobserve body\n");
    for block in &blocks {
        push_replace(&mut script, block, "");
    }
    script.push_str("reload\nframes 1\nobserve removed\n");

    let (observations, stderr, _hot) = run_hot_fixture("scripts", &script);
    let baseline = obs(&observations, "baseline");
    let unchanged = obs(&observations, "unchanged");
    let body = obs(&observations, "body");
    let removed = obs(&observations, "removed");
    let row = |o: &Obs| {
        [
            "accepted", "blink", "stamp", "spin", "blinkers", "spinners", "registry",
        ]
        .map(|key| o.value(key).to_string())
    };
    let expect = |values: [&str; 7]| values.map(str::to_string);
    let keys = "(accepted, blink, stamp, spin, blinkers, spinners, registry)";
    assert_eq!(
        row(baseline),
        expect(["true", "3", "1", "3", "1", "1", "2"]),
        "baseline {keys}: {baseline:?}\n{stderr}"
    );
    assert_eq!(
        row(unchanged),
        expect(["true", "4", "1", "4", "1", "1", "2"]),
        "unchanged library {keys}: {unchanged:?}\n{stderr}"
    );
    assert_eq!(
        row(body),
        expect(["true", "5", "3", "5", "1", "1", "2"]),
        "changed script body {keys}: {body:?}\n{stderr}"
    );
    assert_eq!(
        row(removed),
        expect(["true", "6", "3", "5", "1", "0", "1"]),
        "removed script type {keys}: {removed:?}\n{stderr}"
    );
    // The reload report's counts (`scripts_rebuilt` / `scripts_dropped`, the agent surface).
    let counts = |o: &Obs| (o.int("rebuilt"), o.int("dropped"));
    assert_eq!(
        counts(baseline),
        (0, 0),
        "the first load restores no scripts: {baseline:?}"
    );
    assert_eq!(counts(unchanged), (2, 0), "{unchanged:?}");
    assert_eq!(counts(body), (2, 0), "{body:?}");
    assert_eq!(counts(removed), (1, 1), "{removed:?}");
    assert!(
        stderr.contains("dropped script slots whose type disappeared"),
        "the dropped slot is warned about\n{stderr}"
    );
    assert!(stderr.contains("hot_fixture::Spinner"), "{stderr}");
}

/// Every `begin`..`end` marked block of `source`, from the start of the `begin` line through the
/// end of the `end` line.
fn marked_blocks(source: &str, begin: &str, end: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut offset = 0;
    while let Some(found) = source[offset..].find(begin) {
        let at = offset + found;
        let line_start = source[..at].rfind('\n').map_or(0, |index| index + 1);
        let Some(close) = source[at..].find(end) else {
            break;
        };
        let mut stop = at + close + end.len();
        if source[stop..].starts_with('\n') {
            stop += 1;
        }
        blocks.push(source[line_start..stop].to_string());
        offset = stop;
    }
    blocks
}

/// Perf budget for the incremental reloads, split from the correctness test.
///
/// The `ms` values are wall-clock time of the salted game rebuild, which tracks
/// machine load. This budget is run in isolation (the bench), where wall time is
/// a load-independent signal: `cargo test -p regia_editor --test hot_reload
/// -- --ignored`.
#[test]
#[ignore = "perf budget: incremental hot-reload rebuilds under 10 s (run with -- --ignored)"]
fn hot_fixture_reload_stays_fast() {
    let (observations, stderr, _hot) = run_hot_fixture("fast", &script());
    let add_field = obs(&observations, "add_field");
    let system = obs(&observations, "system");
    let retype = obs(&observations, "retype");
    assert!(
        add_field.ms() < 10_000,
        "add_field took {} ms\n{stderr}",
        add_field.ms()
    );
    assert!(system.ms() < 10_000, "system took {} ms\n{stderr}", system.ms());
    assert!(retype.ms() < 10_000, "retype took {} ms\n{stderr}", retype.ms());
}
