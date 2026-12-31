// SPDX-License-Identifier: MPL-2.0
//! Replacement tests on both host rules: the swap, rollback, a bad copy refused before any swap, the Windows
//! running-binary case (never written over, scheduled when the move aside is refused, applied later), and crash
//! recovery from the journal.

use std::sync::atomic::{AtomicU32, Ordering};

use super::*;

/// A temporary folder removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("regia-update-replace-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("{err}"));
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const WORK: &str = ".regia-update";

/// An install with `regia` and `regia-editor` at version 1, and a release folder with version 2 of both.
fn setup(label: &str) -> (Scratch, PathBuf, Vec<ReplaceFile>) {
    let scratch = Scratch::new(label);
    let install = scratch.0.join("install");
    let release = scratch.0.join("release");
    fs::create_dir_all(&install).unwrap_or_else(|err| panic!("{err}"));
    fs::create_dir_all(&release).unwrap_or_else(|err| panic!("{err}"));
    let mut files = Vec::new();
    for name in ["regia", "regia-editor"] {
        fs::write(install.join(name), format!("{name} v1")).unwrap_or_else(|err| panic!("{err}"));
        let new = format!("{name} v2");
        fs::write(release.join(name), &new).unwrap_or_else(|err| panic!("{err}"));
        files.push(ReplaceFile {
            name: name.to_owned(),
            source: release.join(name),
            sha256: digest::sha256(new.as_bytes()),
            exec: true,
        });
    }
    (scratch, install, files)
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

#[test]
fn the_plan_never_writes_over_a_file_on_windows() {
    assert_eq!(plan(Host::Unix, true), &[Step::LinkAside, Step::MoveIn]);
    assert_eq!(plan(Host::Windows, true), &[Step::MoveAside, Step::MoveIn]);
    assert_eq!(plan(Host::Unix, false), &[Step::MoveIn]);
    assert_eq!(plan(Host::Windows, false), &[Step::MoveIn]);
}

#[test]
fn a_file_in_use_is_scheduled_only_on_windows() {
    let sharing = io::Error::from_raw_os_error(32);
    let denied = io::Error::from(io::ErrorKind::PermissionDenied);
    let missing = io::Error::from(io::ErrorKind::NotFound);
    assert_eq!(when_refused(Host::Windows, &sharing), Refused::Schedule);
    assert_eq!(when_refused(Host::Windows, &denied), Refused::Schedule);
    assert_eq!(when_refused(Host::Windows, &missing), Refused::Fail);
    assert_eq!(when_refused(Host::Unix, &denied), Refused::Fail);
    assert_eq!(when_refused(Host::Unix, &missing), Refused::Fail);
}

#[test]
fn both_hosts_swap_and_keep_the_previous_version() {
    for host in [Host::Unix, Host::Windows] {
        let (_scratch, install, files) = setup("swap");
        let replacer = Replacer::new(&install, WORK).with_host(host);
        let outcome = replacer
            .replace(&files, "1.0.0", "2.0.0")
            .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(outcome.replaced, vec!["regia", "regia-editor"]);
        assert!(outcome.scheduled.is_empty());
        assert_eq!(read(&install.join("regia")), "regia v2");
        assert_eq!(read(&install.join(WORK).join("previous/regia")), "regia v1");
        assert!(!install.join(WORK).join("journal.json").exists());
        assert!(!install.join(WORK).join("incoming").exists());
        let record = replacer.previous().unwrap_or_else(|| panic!("no record"));
        assert_eq!((record.from.as_str(), record.to.as_str()), ("1.0.0", "2.0.0"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(install.join("regia"))
                .map(|m| m.permissions().mode())
                .unwrap_or(0);
            assert_eq!(mode & 0o111, 0o111, "{host:?}");
        }
    }
}

#[test]
fn rollback_puts_the_previous_version_back_once() {
    for host in [Host::Unix, Host::Windows] {
        let (_scratch, install, files) = setup("rollback");
        let replacer = Replacer::new(&install, WORK).with_host(host);
        replacer
            .replace(&files, "1.0.0", "2.0.0")
            .unwrap_or_else(|err| panic!("{err}"));
        let record = replacer.roll_back().unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(record.to, "2.0.0");
        assert_eq!(read(&install.join("regia")), "regia v1");
        assert_eq!(read(&install.join("regia-editor")), "regia-editor v1");
        assert_eq!(
            replacer.roll_back().map_err(|err| err.code()).err(),
            Some("no_previous")
        );
    }
}

#[test]
fn a_new_file_rolls_back_to_absent() {
    let (_scratch, install, mut files) = setup("new-file");
    let extra = install.parent().unwrap_or(&install).join("release/regia-helper");
    fs::write(&extra, "helper v2").unwrap_or_else(|err| panic!("{err}"));
    files.push(ReplaceFile {
        name: "regia-helper".to_owned(),
        source: extra,
        sha256: digest::sha256(b"helper v2"),
        exec: false,
    });
    let replacer = Replacer::new(&install, WORK);
    replacer
        .replace(&files, "1", "2")
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(read(&install.join("regia-helper")), "helper v2");
    replacer.roll_back().unwrap_or_else(|err| panic!("{err}"));
    assert!(!install.join("regia-helper").exists());
}

#[test]
fn a_copy_with_the_wrong_hash_changes_nothing() {
    for host in [Host::Unix, Host::Windows] {
        let (_scratch, install, mut files) = setup("bad-copy");
        // The second file's bytes are not the ones the signed sums name, as with a tampered or cut-short unpack.
        files[1].sha256 = digest::sha256(b"something else");
        let replacer = Replacer::new(&install, WORK).with_host(host);
        let err = replacer
            .replace(&files, "1", "2")
            .err()
            .unwrap_or_else(|| panic!("a copy with the wrong hash went in"));
        assert_eq!(err.code(), "hash_mismatch");
        assert_eq!(read(&install.join("regia")), "regia v1");
        assert_eq!(read(&install.join("regia-editor")), "regia-editor v1");
        assert!(replacer.operations().is_empty(), "{:?}", replacer.operations());
        assert!(replacer.previous().is_none());
    }
}

#[test]
fn bad_names_are_refused() {
    let (_scratch, install, files) = setup("names");
    let replacer = Replacer::new(&install, WORK);
    for name in ["", "..", "bin/regia", "a\\b"] {
        let mut bad = files.clone();
        bad[0].name = name.to_owned();
        assert_eq!(
            replacer.replace(&bad, "1", "2").map_err(|err| err.code()).err(),
            Some("bad_name"),
            "{name:?}"
        );
    }
    let twice = vec![files[0].clone(), files[0].clone()];
    assert_eq!(
        replacer.replace(&twice, "1", "2").map_err(|err| err.code()).err(),
        Some("bad_name")
    );
    assert_eq!(
        replacer.replace(&[], "1", "2").map_err(|err| err.code()).err(),
        Some("bad_name")
    );
}

#[test]
fn windows_moves_a_running_binary_aside_and_never_writes_over_it() {
    let (_scratch, install, files) = setup("win-running");
    let replacer = Replacer::new(&install, WORK).with_host(Host::Windows);
    replacer
        .replace(&files, "1", "2")
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        replacer.operations(),
        vec![
            "move_aside regia",
            "move_in regia",
            "move_aside regia-editor",
            "move_in regia-editor"
        ]
    );
}

#[test]
fn unix_links_the_old_file_aside_and_renames_over_it() {
    let (_scratch, install, files) = setup("unix-ops");
    let replacer = Replacer::new(&install, WORK).with_host(Host::Unix);
    replacer
        .replace(&files, "1", "2")
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        replacer.operations(),
        vec![
            "link_aside regia",
            "move_in regia",
            "link_aside regia-editor",
            "move_in regia-editor"
        ]
    );
}

#[test]
fn windows_never_renames_onto_a_file_still_in_place() {
    let (_scratch, install, _) = setup("win-onto");
    let replacer = Replacer::new(&install, WORK).with_host(Host::Windows);
    let staged = install.join("staged");
    fs::write(&staged, "new").unwrap_or_else(|err| panic!("{err}"));
    let err = replacer.move_in(&staged, &install.join("regia")).err();
    assert_eq!(err.map(|err| err.kind()), Some(io::ErrorKind::AlreadyExists));
    assert_eq!(read(&install.join("regia")), "regia v1");
}

#[test]
fn windows_schedules_a_file_it_cannot_move_and_applies_it_later() {
    let (_scratch, install, files) = setup("win-schedule");
    let replacer = Replacer::new(&install, WORK).with_host(Host::Windows);
    // The editor is open: Windows refuses to move its executable.
    replacer.refuse_move_aside("regia-editor");
    let outcome = replacer
        .replace(&files, "1", "2")
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(outcome.replaced, vec!["regia"]);
    assert_eq!(outcome.scheduled, vec!["regia-editor"]);
    assert_eq!(read(&install.join("regia")), "regia v2");
    assert_eq!(
        read(&install.join("regia-editor")),
        "regia-editor v1",
        "the file in use was touched"
    );
    assert_eq!(
        read(&install.join(WORK).join("pending/regia-editor")),
        "regia-editor v2"
    );
    assert_eq!(replacer.pending(), vec!["regia-editor"]);
    assert!(
        !replacer
            .operations()
            .iter()
            .any(|op| op == "move_in regia-editor")
    );

    // Still open at the next start: it stays scheduled.
    let again = replacer
        .apply_pending()
        .unwrap_or_else(|| panic!("nothing pending"))
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(again.scheduled, vec!["regia-editor"]);
    assert_eq!(read(&install.join("regia-editor")), "regia-editor v1");

    // Closed: the next start puts it in place and keeps the old one for rollback.
    replacer.allow_move_aside("regia-editor");
    let applied = replacer
        .apply_pending()
        .unwrap_or_else(|| panic!("nothing pending"))
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(applied.replaced, vec!["regia-editor"]);
    assert_eq!(read(&install.join("regia-editor")), "regia-editor v2");
    assert!(replacer.pending().is_empty());
    assert!(replacer.apply_pending().is_none());
    replacer.roll_back().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(read(&install.join("regia")), "regia v1");
    assert_eq!(read(&install.join("regia-editor")), "regia-editor v1");
}

#[test]
fn rollback_drops_a_copy_that_is_still_scheduled() {
    let (_scratch, install, files) = setup("win-drop");
    let replacer = Replacer::new(&install, WORK).with_host(Host::Windows);
    replacer.refuse_move_aside("regia-editor");
    replacer
        .replace(&files, "1", "2")
        .unwrap_or_else(|err| panic!("{err}"));
    replacer.roll_back().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(read(&install.join("regia")), "regia v1");
    assert_eq!(read(&install.join("regia-editor")), "regia-editor v1");
    assert!(replacer.pending().is_empty());
    assert!(!install.join(WORK).join("pending/regia-editor").exists());
}

#[test]
fn a_pending_copy_changed_on_disk_is_dropped() {
    let (_scratch, install, files) = setup("win-pending-tamper");
    let replacer = Replacer::new(&install, WORK).with_host(Host::Windows);
    replacer.refuse_move_aside("regia-editor");
    replacer
        .replace(&files, "1", "2")
        .unwrap_or_else(|err| panic!("{err}"));
    fs::write(install.join(WORK).join("pending/regia-editor"), "planted")
        .unwrap_or_else(|err| panic!("{err}"));
    replacer.allow_move_aside("regia-editor");
    let result = replacer
        .apply_pending()
        .unwrap_or_else(|| panic!("nothing pending"));
    assert_eq!(result.map_err(|err| err.code()).err(), Some("hash_mismatch"));
    assert_eq!(read(&install.join("regia-editor")), "regia-editor v1");
    assert!(replacer.pending().is_empty());
}

#[test]
fn a_failure_part_way_puts_the_old_files_back() {
    for host in [Host::Unix, Host::Windows] {
        let (_scratch, install, files) = setup("part-way");
        let replacer = Replacer::new(&install, WORK).with_host(host);
        // The second file's move in fails with an error that is not a file in use.
        replacer.break_move_in("regia-editor");
        let err = replacer
            .replace(&files, "1", "2")
            .err()
            .unwrap_or_else(|| panic!("the swap went through"));
        assert_eq!(err.code(), "swap_failed", "{host:?}: {err}");
        assert_eq!(read(&install.join("regia")), "regia v1", "{host:?}");
        assert_eq!(read(&install.join("regia-editor")), "regia-editor v1", "{host:?}");
        assert!(!install.join(WORK).join("journal.json").exists());
        assert!(replacer.previous().is_none());
    }
}

#[test]
fn a_swap_cut_off_mid_way_is_undone_at_the_next_start() {
    for host in [Host::Unix, Host::Windows] {
        let (_scratch, install, files) = setup("crash");
        let replacer = Replacer::new(&install, WORK).with_host(host);
        replacer
            .replace(&files, "1", "2")
            .unwrap_or_else(|err| panic!("{err}"));
        // Rebuild the state a crash after the first file leaves: journal on disk, `regia` swapped, `regia-editor`
        // still staged with its old copy live.
        replacer.roll_back().unwrap_or_else(|err| panic!("{err}"));
        let work = install.join(WORK);
        fs::create_dir_all(work.join("incoming")).unwrap_or_else(|err| panic!("{err}"));
        fs::create_dir_all(work.join("previous")).unwrap_or_else(|err| panic!("{err}"));
        fs::rename(install.join("regia"), work.join("previous/regia")).unwrap_or_else(|err| panic!("{err}"));
        fs::write(install.join("regia"), "regia v2").unwrap_or_else(|err| panic!("{err}"));
        fs::write(work.join("incoming/regia-editor"), "regia-editor v2")
            .unwrap_or_else(|err| panic!("{err}"));
        let entries = vec![
            Entry {
                name: "regia".to_owned(),
                had_old: true,
                scheduled: false,
            },
            Entry {
                name: "regia-editor".to_owned(),
                had_old: true,
                scheduled: false,
            },
        ];
        replacer
            .write_journal(Source::Incoming, &entries, "1", "2")
            .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(replacer.recover(), Some(Ok(())));
        assert_eq!(read(&install.join("regia")), "regia v1");
        assert_eq!(read(&install.join("regia-editor")), "regia-editor v1");
        assert!(!work.join("journal.json").exists());
        assert_eq!(replacer.recover(), None);
    }
}

/// The old files are only in `previous/` once an undo failed, so the journal that says so stays, and recovering
/// again after a part of the undo was done leaves the restored files alone.
#[test]
fn a_failed_undo_keeps_the_journal_until_a_later_start_repairs_it() {
    for host in [Host::Unix, Host::Windows] {
        let (_scratch, install, files) = setup("undo-fails");
        let work = install.join(WORK);
        let replacer = Replacer::new(&install, WORK).with_host(host);
        replacer.break_move_in("regia-editor");
        replacer.fail_undo(true);
        let err = replacer.replace(&files, "1", "2").map_err(|err| err.code());
        assert_eq!(err, Err("swap_failed_unrecovered"), "{host:?}");
        assert!(work.join("journal.json").exists(), "{host:?}");
        assert_eq!(
            replacer.replace(&files, "1", "2").map_err(|err| err.code()),
            Err("swap_failed_unrecovered"),
            "{host:?}: no new swap before the old one is undone"
        );
        replacer.fail_undo(false);
        let journal = read(&work.join("journal.json"));
        assert_eq!(replacer.recover(), Some(Ok(())), "{host:?}");
        for again in [false, true] {
            assert_eq!(read(&install.join("regia")), "regia v1", "{host:?} {again}");
            assert_eq!(
                read(&install.join("regia-editor")),
                "regia-editor v1",
                "{host:?} {again}"
            );
            if !again {
                fs::write(work.join("journal.json"), &journal).unwrap_or_else(|err| panic!("{err}"));
                assert_eq!(replacer.recover(), Some(Ok(())), "{host:?}");
            }
        }
    }
}

#[test]
fn a_damaged_journal_is_set_aside_and_reported() {
    let (_scratch, install, _) = setup("bad-journal");
    let work = install.join(WORK);
    fs::create_dir_all(&work).unwrap_or_else(|err| panic!("{err}"));
    fs::write(work.join("journal.json"), "{not json").unwrap_or_else(|err| panic!("{err}"));
    let replacer = Replacer::new(&install, WORK);
    assert_eq!(
        replacer.recover().and_then(Result::err).map(|err| err.code()),
        Some("swap_failed_unrecovered")
    );
    assert!(work.join("journal.json.bad").exists());
    assert_eq!(replacer.recover(), None);
}

#[test]
fn a_second_update_replaces_the_kept_version() {
    let (_scratch, install, files) = setup("second");
    let replacer = Replacer::new(&install, WORK);
    replacer
        .replace(&files, "1", "2")
        .unwrap_or_else(|err| panic!("{err}"));
    let release = install.parent().unwrap_or(&install).join("release");
    let mut third = files.clone();
    for file in &mut third {
        let text = format!("{} v3", file.name);
        fs::write(release.join(&file.name), &text).unwrap_or_else(|err| panic!("{err}"));
        file.sha256 = digest::sha256(text.as_bytes());
    }
    replacer
        .replace(&third, "2", "3")
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(read(&install.join(WORK).join("previous/regia")), "regia v2");
    replacer.roll_back().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(read(&install.join("regia")), "regia v2");
}

/// The state a crash after a finished swap leaves: both files new, both old copies in `previous/`, the journal
/// on disk.
fn swapped_not_recorded(label: &str) -> (Scratch, PathBuf, Replacer) {
    let (scratch, install, files) = setup(label);
    let replacer = Replacer::new(&install, WORK).with_host(Host::Windows);
    replacer
        .replace(&files, "1", "2")
        .unwrap_or_else(|err| panic!("{err}"));
    let entries: Vec<Entry> = ["regia", "regia-editor"]
        .into_iter()
        .map(|name| Entry {
            name: name.to_owned(),
            had_old: true,
            scheduled: false,
        })
        .collect();
    replacer
        .write_journal(Source::Incoming, &entries, "1", "2")
        .unwrap_or_else(|err| panic!("{err}"));
    (scratch, install, replacer)
}

/// A recovery that stops part way (one program still runs) goes on where it stopped at the next try, and does
/// not take the files it already put back for new ones.
#[test]
fn a_recovery_that_failed_part_way_finishes_on_the_next_try() {
    let (_scratch, install, replacer) = swapped_not_recorded("recover-again");
    let work = install.join(WORK);
    // A folder with a file in it cannot be renamed over: `regia` stays where it is.
    let blocker = work.join("failed/regia");
    fs::create_dir_all(blocker.join("held")).unwrap_or_else(|err| panic!("{err}"));
    assert!(replacer.recover().is_some_and(|done| done.is_err()));
    assert_eq!(read(&install.join("regia-editor")), "regia-editor v1");
    assert!(work.join("journal.json").exists(), "kept for the next try");
    fs::remove_dir_all(&blocker).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(replacer.recover(), Some(Ok(())));
    assert_eq!(read(&install.join("regia")), "regia v1");
    assert_eq!(read(&install.join("regia-editor")), "regia-editor v1");
    assert!(!work.join("journal.json").exists());
}

/// A swap whose own undo fails keeps the journal, so the next start can finish the undo.
#[test]
fn a_failed_undo_keeps_the_journal_for_the_next_start() {
    let (_scratch, install, files) = setup("undo-fails");
    let work = install.join(WORK);
    let replacer = Replacer::new(&install, WORK);
    replacer.break_move_in("regia-editor");
    replacer.fail_undo(true);
    let err = replacer
        .replace(&files, "1", "2")
        .err()
        .unwrap_or_else(|| panic!("the swap went through"));
    assert_eq!(err.code(), "swap_failed_unrecovered", "{err}");
    assert!(work.join("journal.json").exists());
    replacer.fail_undo(false);
    assert_eq!(replacer.recover(), Some(Ok(())));
    assert_eq!(read(&install.join("regia")), "regia v1");
    assert_eq!(read(&install.join("regia-editor")), "regia-editor v1");
}

/// A rollback that stops part way (one program still runs) finishes at the next try.
#[test]
fn a_rollback_that_failed_part_way_finishes_on_the_next_try() {
    let (_scratch, install, files) = setup("rollback-again");
    let replacer = Replacer::new(&install, WORK).with_host(Host::Windows);
    replacer
        .replace(&files, "1", "2")
        .unwrap_or_else(|err| panic!("{err}"));
    replacer.refuse_move_aside("regia");
    let code = |done: Result<Previous, ReplaceError>| done.map_err(|err| err.code()).err();
    assert_eq!(code(replacer.roll_back()), Some("rollback_failed"));
    assert_eq!(read(&install.join("regia-editor")), "regia-editor v1");
    assert_eq!(read(&install.join("regia")), "regia v2");
    replacer.allow_move_aside("regia");
    let record = replacer.roll_back().unwrap_or_else(|err| panic!("{err}"));
    assert_eq!((record.from.as_str(), record.to.as_str()), ("1", "2"));
    assert_eq!(read(&install.join("regia")), "regia v1");
    assert_eq!(read(&install.join("regia-editor")), "regia-editor v1");
    assert_eq!(code(replacer.roll_back()), Some("no_previous"));
}

/// An old copy that is really gone from `previous/` is still reported, at every try.
#[test]
fn a_rollback_without_the_old_copy_keeps_reporting_it() {
    let (_scratch, install, files) = setup("rollback-gone");
    let replacer = Replacer::new(&install, WORK);
    replacer
        .replace(&files, "1", "2")
        .unwrap_or_else(|err| panic!("{err}"));
    fs::remove_file(install.join(WORK).join("previous/regia")).unwrap_or_else(|err| panic!("{err}"));
    for _ in 0..2 {
        let code = replacer.roll_back().map_err(|err| err.code()).err();
        assert_eq!(code, Some("rollback_failed"));
        assert_eq!(read(&install.join("regia")), "regia v2");
        assert_eq!(read(&install.join("regia-editor")), "regia-editor v1");
    }
}

#[test]
fn the_install_folder_has_one_spelling() {
    let (_scratch, install, _) = setup("spelling");
    let replacer = Replacer::new(&install, WORK);
    let root = replacer.root().to_path_buf();
    assert_eq!(root, regia_core::project_path::verbatim(&install));
    assert_eq!(cfg!(windows), root.to_string_lossy().starts_with(r"\\?\"));
    // Giving the converted folder again changes nothing.
    assert_eq!(Replacer::new(&root, WORK).root(), root);
}
