// SPDX-License-Identifier: MPL-2.0
//! The fixture guard of the hot reload suite (ADR-8787), on scratch files: the committed fixture is
//! checked before any build, a run killed mid-edit is restored by the next one, a journal left over a
//! replaced source is set aside, and a journal from before the identity check restores only an edited
//! source. These tests need no host and no build, so they run in their own target beside
//! `tests/hot_reload.rs` (ADR-11166): when the host binary's run is lost to a per-binary limit, their
//! result stands. The code under test is `hot_reload_support/mod.rs`.

#![allow(clippy::unwrap_used)]

#[path = "hot_reload_support/mod.rs"]
mod support;

use std::path::Path;
use std::sync::PoisonError;

use support::*;

/// ADR-8787: the committed fixture has every line the scripts replace, and an interrupted
/// edited state (the acceptance script's rename, `marker = 3`) is refused by name.
#[test]
fn an_edited_fixture_is_refused_before_the_build() {
    let source = {
        let _turn = FIXTURE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let workspace = workspace_root();
        let guard = FixtureGuard::acquire(
            &workspace.join("samples/hot_fixture/src/lib.rs"),
            &hot_reload_target_dir(&workspace),
        );
        guard.original.clone()
    };
    let path = Path::new("samples/hot_fixture/src/lib.rs");
    assert_committed_fixture(path, &source);
    let renamed = source
        .replacen("    score.marker = 1;\n", "    score.marker = 3;\n", 1)
        .replace("move_bodies", "move_bodies_renamed");
    let refused = std::panic::catch_unwind(|| assert_committed_fixture(path, &renamed));
    assert!(
        refused.is_err(),
        "the gate tree's renamed fixture must be refused"
    );
    let added = source.replacen(
        "    pub tag: u32,\n",
        "    pub tag: u32,\n    pub heading: f32,\n",
        1,
    );
    assert!(std::panic::catch_unwind(|| assert_committed_fixture(path, &added)).is_err());
}

/// ADR-8787: a run killed mid-edit (no `Drop`) leaves the journal and an edited source; the next
/// guard restores the original before it hands the file out, keeps the edited copy, and retires
/// the journal when it is done. Uses a scratch "fixture", never the workspace one.
#[test]
fn fixture_guard_restores_a_source_left_edited_by_a_killed_run() {
    let dir = regia_test_utils::TempDir::new("hot-fixture-guard");
    let target = dir.join("target");
    let source = dir.join("lib.rs");
    let pristine = "pub fn move_bodies() {\n    score.marker = 1;\n}\n";
    std::fs::write(&source, pristine).unwrap();

    // A run that ends normally leaves the source and no journal.
    {
        let _guard = FixtureGuard::acquire(&source, &target);
        assert!(target.join(JOURNAL).is_file());
        std::fs::write(&source, "edited\n").unwrap();
    }
    assert_eq!(std::fs::read_to_string(&source).unwrap(), pristine);
    assert!(!target.join(JOURNAL).exists());

    // A killed run: the guard is never dropped, the edit stays.
    let killed = FixtureGuard::acquire(&source, &target);
    let renamed = "pub fn move_bodies_renamed() {\n    score.marker = 3;\n}\n";
    std::fs::write(&source, renamed).unwrap();
    killed.abandon();

    {
        let _guard = FixtureGuard::acquire(&source, &target);
        assert_eq!(
            std::fs::read_to_string(&source).unwrap(),
            pristine,
            "the next run starts from the original source"
        );
        assert_eq!(
            std::fs::read_to_string(target.join("hot-fixture-lib.rs.interrupted")).unwrap(),
            renamed,
            "the edited copy is kept"
        );
        std::fs::write(&source, "edited again\n").unwrap();
    }
    assert_eq!(std::fs::read_to_string(&source).unwrap(), pristine);
    assert!(!target.join(JOURNAL).exists());
}

/// ADR-10281: a journal left by a killed run is stale once the source file is replaced (a new
/// checkout or archive extraction under a warm target): the guard keeps the
/// new source, sets the journal aside, and the run ends with the new source. Scratch files only.
#[test]
fn fixture_guard_never_restores_a_journal_over_a_replaced_source() {
    let dir = regia_test_utils::TempDir::new("hot-fixture-stale");
    let target = dir.join("target");
    let source = dir.join("lib.rs");
    let old = "pub fn move_bodies() {\n    score.marker = 1;\n}\n";
    std::fs::write(&source, old).unwrap();
    let killed = FixtureGuard::acquire(&source, &target);
    std::fs::write(&source, "edited\n").unwrap();
    killed.abandon();

    // The new tree's committed source replaces the file (written beside it, renamed over it).
    let new = "// SPDX-License-Identifier: MIT-0\npub fn move_bodies() {\n    score.marker = 1;\n}\n";
    let checkout = dir.join("lib.rs.checkout");
    std::fs::write(&checkout, new).unwrap();
    std::fs::rename(&checkout, &source).unwrap();
    {
        let guard = FixtureGuard::acquire(&source, &target);
        assert_eq!(
            std::fs::read_to_string(&source).unwrap(),
            new,
            "the replaced source is kept"
        );
        assert_eq!(guard.original, new, "and is what the run restores");
        let stale = std::fs::read_to_string(target.join(STALE_JOURNAL)).unwrap();
        assert!(
            stale.starts_with(JOURNAL_HEADER) && stale.ends_with(old),
            "{stale:?}"
        );
        assert!(
            target.join(JOURNAL).is_file(),
            "a fresh journal protects the new source"
        );
        std::fs::write(&source, "edited again\n").unwrap();
    }
    assert_eq!(std::fs::read_to_string(&source).unwrap(), new);
    assert!(!target.join(JOURNAL).exists());
}

/// ADR-10281: a journal from before the identity check (`hot-fixture-lib.rs.pristine`, no
/// identity) is restored only over a source that is visibly edited; a committed-looking source
/// (a pre-SPDX journal beside the SPDX fixture) is kept. Scratch files only.
#[test]
fn fixture_guard_restores_a_legacy_journal_only_over_an_edited_source() {
    let dir = regia_test_utils::TempDir::new("hot-fixture-legacy");
    let target = dir.join("target");
    let source = dir.join("lib.rs");
    std::fs::create_dir_all(&target).unwrap();
    let body = format!(
        "{}        self.stamp = 1;\n{}",
        FIXTURE_ANCHORS.concat(),
        "// spinner-begin\n// spinner-end\n".repeat(3)
    );
    let committed = format!("// SPDX-License-Identifier: MIT-0\n{body}");
    assert!(fixture_looks_committed(&committed) && fixture_looks_committed(&body));

    std::fs::write(&source, &committed).unwrap();
    std::fs::write(target.join(LEGACY_JOURNAL), &body).unwrap();
    {
        let guard = FixtureGuard::acquire(&source, &target);
        assert_eq!(std::fs::read_to_string(&source).unwrap(), committed);
        assert_eq!(guard.original, committed);
        assert_eq!(std::fs::read_to_string(target.join(STALE_JOURNAL)).unwrap(), body);
        assert!(!target.join(LEGACY_JOURNAL).exists());
    }
    assert_eq!(std::fs::read_to_string(&source).unwrap(), committed);

    // The old guard's killed acceptance run: renamed system, `marker = 3`.
    let edited = committed
        .replacen("    score.marker = 1;\n", "    score.marker = 3;\n", 1)
        .replace("move_bodies", "move_bodies_renamed");
    assert!(!fixture_looks_committed(&edited));
    std::fs::write(&source, &edited).unwrap();
    std::fs::write(target.join(LEGACY_JOURNAL), &committed).unwrap();
    {
        let guard = FixtureGuard::acquire(&source, &target);
        assert_eq!(std::fs::read_to_string(&source).unwrap(), committed);
        assert_eq!(guard.original, committed);
        assert_eq!(
            std::fs::read_to_string(target.join("hot-fixture-lib.rs.interrupted")).unwrap(),
            edited
        );
        assert!(!target.join(LEGACY_JOURNAL).exists());
    }
    assert_eq!(std::fs::read_to_string(&source).unwrap(), committed);
    assert!(!target.join(JOURNAL).exists());
}

/// ADR-15561: the hot-reload build target follows `CARGO_TARGET_DIR` when set so archive-based
/// source tree swaps keep the compiled hot-reload host and dependencies warm.
#[test]
fn hot_reload_target_dir_honors_cargo_target_dir() {
    #[cfg(windows)]
    let (ws_str, abs_str) = (r"C:\workspace\src", r"C:\ext\target");
    #[cfg(not(windows))]
    let (ws_str, abs_str) = ("/workspace/src", "/ext/target");

    let ws = Path::new(ws_str);
    assert_eq!(
        hot_reload_target_dir_from(ws, None),
        ws.join("target").join("hot-reload-m3")
    );
    assert_eq!(
        hot_reload_target_dir_from(ws, Some(std::ffi::OsStr::new(""))),
        ws.join("target").join("hot-reload-m3")
    );
    assert_eq!(
        hot_reload_target_dir_from(ws, Some(std::ffi::OsStr::new(abs_str))),
        Path::new(abs_str).join("hot-reload-m3")
    );
    assert_eq!(
        hot_reload_target_dir_from(ws, Some(std::ffi::OsStr::new("custom-target"))),
        ws.join("custom-target").join("hot-reload-m3")
    );
}
